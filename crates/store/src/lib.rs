//! Postgres-backed store for the payment core.
//!
//! Every public operation that changes money is **one database transaction**
//! that writes the state change, its journals (through [`ledger_core`]'s
//! builder and posting rules), an audit event and an outbox event together.
//! Nothing here holds state in memory: any process can die at any point and
//! another can pick up the work from the database.

pub mod chain;
pub mod counterparties;
pub mod idempotency;
pub mod inbound;
pub mod invariants;
pub mod ledger;
pub mod model;
pub mod outbox;
pub mod payments;

use ledger_core::{AccountId, JournalId, LedgerError, PaymentId, TransitionError};
use model::{Client, NewClient};
use rand::Rng;
use sha2::{Digest, Sha256};
use sqlx::postgres::{PgPool, PgPoolOptions};
use sqlx::{Postgres, Row, Transaction};

pub use sqlx;

pub type Tx<'c> = Transaction<'c, Postgres>;

pub static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("../../migrations");

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error(transparent)]
    Db(#[from] sqlx::Error),
    #[error(transparent)]
    Migrate(#[from] sqlx::migrate::MigrateError),
    #[error(transparent)]
    Ledger(#[from] LedgerError),
    #[error(transparent)]
    Transition(#[from] TransitionError),
    #[error("not found")]
    NotFound,
    #[error("corrupt row: {0}")]
    Corrupt(String),
    #[error("idempotency key reused with a different request")]
    IdempotencyMismatch,
    #[error("a request with this idempotency key is still being processed")]
    IdempotencyInProgress,
    #[error("{0}")]
    Invalid(String),
    #[error("the resource changed (now at version {current}); fetch it again")]
    PreconditionFailed { current: i64 },
    #[error("the counterparty is not active or is blocked")]
    CounterpartyNotPayable,
}

pub type Result<T, E = StoreError> = std::result::Result<T, E>;

#[derive(Clone)]
pub struct Store {
    pool: PgPool,
    /// Our ABA routing number, shown to clients for inbound wires.
    pub routing_number: String,
}

/// Lowercase ULID: unique, and sorts by creation time, which is what makes
/// `ORDER BY id` and cursor pagination work without a separate sequence.
pub fn new_suffix() -> String {
    ulid::Ulid::new().to_string().to_lowercase()
}

pub fn new_journal_id() -> JournalId {
    JournalId::from_suffix(new_suffix())
}

pub fn new_payment_id() -> PaymentId {
    PaymentId::from_suffix(new_suffix())
}

pub fn sha256_hex(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

fn random_token(len: usize) -> String {
    const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    let mut rng = rand::thread_rng();
    (0..len)
        .map(|_| ALPHABET[rng.gen_range(0..ALPHABET.len())] as char)
        .collect()
}

impl Store {
    pub async fn connect(url: &str, max_connections: u32) -> Result<Self> {
        let opts: sqlx::postgres::PgConnectOptions = url.parse()?;
        // No single statement may hold a connection for long.
        let opts = opts.options([("statement_timeout", "30s"), ("lock_timeout", "10s")]);
        let pool = PgPoolOptions::new()
            .max_connections(max_connections)
            .acquire_timeout(std::time::Duration::from_secs(10))
            .connect_with(opts)
            .await?;
        Ok(Self::from_pool(pool))
    }

    pub fn from_pool(pool: PgPool) -> Self {
        Self {
            pool,
            routing_number: "021000021".into(),
        }
    }

    pub async fn migrate(&self) -> Result<()> {
        MIGRATOR.run(&self.pool).await?;
        Ok(())
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    pub async fn begin(&self) -> Result<Tx<'static>> {
        Ok(self.pool.begin().await?)
    }

    /// Create a client: a liability account, zeroed balance rows, an API key
    /// (only its hash is stored) and a webhook signing secret.
    pub async fn create_client(
        &self,
        name: &str,
        webhook_url: Option<&str>,
        review_threshold: Option<i64>,
    ) -> Result<NewClient> {
        let mut tx = self.begin().await?;
        let c = self
            .create_client_in(&mut tx, name, webhook_url, review_threshold)
            .await?;
        tx.commit().await?;
        Ok(c)
    }

    /// [`Store::create_client`] inside the caller's transaction.
    pub async fn create_client_in(
        &self,
        tx: &mut Tx<'_>,
        name: &str,
        webhook_url: Option<&str>,
        review_threshold: Option<i64>,
    ) -> Result<NewClient> {
        if name.trim().is_empty() || name.len() > 140 || name.chars().any(|c| c.is_control()) {
            return Err(StoreError::Invalid(
                "name is required (max 140 characters, no control characters)".into(),
            ));
        }
        let id = AccountId::from_suffix(new_suffix());
        let api_key = format!("sk_test_{}", random_token(32));
        // Standard Webhooks secret: "whsec_" + base64 of 32 random bytes.
        let webhook_secret = {
            use base64::Engine;
            let bytes: [u8; 32] = rand::random();
            format!(
                "whsec_{}",
                base64::engine::general_purpose::STANDARD.encode(bytes)
            )
        };
        sqlx::query("INSERT INTO accounts (id, kind) VALUES ($1, 'client_liability')")
            .bind(id.as_str())
            .execute(&mut **tx)
            .await?;
        // Account numbers are what inbound wires are addressed to. Retry on the
        // (unlikely) collision rather than trusting randomness.
        let mut account_number = String::new();
        for _ in 0..5 {
            let candidate = format!(
                "{:010}",
                rand::thread_rng().gen_range(1_000_000_000u64..10_000_000_000)
            );
            let taken: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM clients WHERE account_number = $1)",
            )
            .bind(&candidate)
            .fetch_one(&mut **tx)
            .await?;
            if !taken {
                account_number = candidate;
                break;
            }
        }
        if account_number.is_empty() {
            return Err(StoreError::Invalid(
                "could not allocate account number".into(),
            ));
        }
        sqlx::query(
            "INSERT INTO clients (id, name, account_number, api_key_hash, webhook_url, webhook_secret, review_threshold)
             VALUES ($1, $2, $3, $4, $5, $6, COALESCE($7, 10000000))",
        )
        .bind(id.as_str())
        .bind(name)
        .bind(&account_number)
        .bind(sha256_hex(api_key.as_bytes()))
        .bind(webhook_url)
        .bind(&webhook_secret)
        .bind(review_threshold)
        .execute(&mut **tx)
        .await?;
        sqlx::query(
            "INSERT INTO balances (account_id, bucket, currency) VALUES ($1, 'available', 'USD'), ($1, 'held', 'USD')",
        )
        .bind(id.as_str())
        .execute(&mut **tx)
        .await?;
        Ok(NewClient {
            id: id.to_string(),
            object: "client",
            name: name.to_owned(),
            account_number,
            routing_number: self.routing_number.clone(),
            api_key,
            webhook_secret,
        })
    }

    pub async fn authenticate(&self, api_key: &str) -> Result<Option<Client>> {
        let row = sqlx::query(
            "SELECT id, name, account_number, webhook_url, webhook_secret, review_threshold, frozen
             FROM clients WHERE api_key_hash = $1",
        )
        .bind(sha256_hex(api_key.as_bytes()))
        .fetch_optional(&self.pool)
        .await?;
        row.map(|r| client_from_row(&r)).transpose()
    }

    pub async fn client(&self, id: &AccountId) -> Result<Client> {
        let row = sqlx::query(
            "SELECT id, name, account_number, webhook_url, webhook_secret, review_threshold, frozen
             FROM clients WHERE id = $1",
        )
        .bind(id.as_str())
        .fetch_optional(&self.pool)
        .await?
        .ok_or(StoreError::NotFound)?;
        client_from_row(&row)
    }

    /// Freeze or unfreeze a client (compliance). A frozen client's payments
    /// are not sent and its inbound funds are held for review.
    pub async fn set_frozen(
        &self,
        id: &AccountId,
        frozen: bool,
        reason: &str,
        reviewer: &str,
    ) -> Result<Client> {
        let mut tx = self.begin().await?;
        let current: Option<bool> =
            sqlx::query_scalar("SELECT frozen FROM clients WHERE id = $1 FOR UPDATE")
                .bind(id.as_str())
                .fetch_optional(&mut *tx)
                .await?;
        match current {
            None => return Err(StoreError::NotFound),
            // Already in that state: nothing to record or announce.
            Some(f) if f == frozen => {
                tx.commit().await?;
                return self.client(id).await;
            }
            Some(_) => {}
        }
        sqlx::query("INSERT INTO account_actions (client_id, action, actor, reason) VALUES ($1, $2, $3, $4)")
            .bind(id.as_str())
            .bind(if frozen { "freeze" } else { "unfreeze" })
            .bind(reviewer)
            .bind(reason)
            .execute(&mut *tx)
            .await
            .map_err(|e| match &e {
                sqlx::Error::Database(d) if d.is_foreign_key_violation() => StoreError::NotFound,
                _ => e.into(),
            })?;
        let n = sqlx::query("UPDATE clients SET frozen = $2, frozen_reason = $3 WHERE id = $1")
            .bind(id.as_str())
            .bind(frozen)
            .bind(frozen.then(|| format!("{reason} (by {reviewer})")))
            .execute(&mut *tx)
            .await?
            .rows_affected();
        if n == 0 {
            return Err(StoreError::NotFound);
        }
        let topic = if frozen {
            "account.frozen"
        } else {
            "account.unfrozen"
        };
        payments::insert_outbox(
            &mut tx,
            Some(id.as_str()),
            topic,
            &serde_json::json!({ "id": id, "object": "account", "frozen": frozen }),
        )
        .await?;
        tx.commit().await?;
        self.client(id).await
    }

    /// Replace a client's API key. The old key stops working at once. Returns
    /// the new key, which is shown only this once.
    pub async fn rotate_api_key(&self, id: &AccountId, actor: &str) -> Result<String> {
        let key = format!("sk_test_{}", random_token(32));
        let mut tx = self.begin().await?;
        let n = sqlx::query("UPDATE clients SET api_key_hash = $2 WHERE id = $1")
            .bind(id.as_str())
            .bind(sha256_hex(key.as_bytes()))
            .execute(&mut *tx)
            .await?
            .rows_affected();
        if n == 0 {
            return Err(StoreError::NotFound);
        }
        sqlx::query(
            "INSERT INTO account_actions (client_id, action, actor) VALUES ($1, 'rotate_key', $2)",
        )
        .bind(id.as_str())
        .bind(actor)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(key)
    }

    /// Drop idempotency records older than `hours`. They protect against
    /// retries, not history; the ledger and events are the history.
    pub async fn expire_idempotency_keys(&self, hours: i64) -> Result<u64> {
        Ok(sqlx::query(
            "DELETE FROM idempotency_keys WHERE created_at < now() - make_interval(hours => $1::int)",
        )
        .bind(hours)
        .execute(&self.pool)
        .await?
        .rows_affected())
    }
}

pub(crate) fn client_from_row(r: &sqlx::postgres::PgRow) -> Result<Client> {
    let id: String = r.try_get("id")?;
    Ok(Client {
        id: AccountId::parse(&id).ok_or_else(|| StoreError::Corrupt(format!("client id {id}")))?,
        name: r.try_get("name")?,
        account_number: r.try_get("account_number")?,
        webhook_url: r.try_get("webhook_url")?,
        webhook_secret: r.try_get("webhook_secret")?,
        review_threshold: r.try_get("review_threshold")?,
        frozen: r.try_get("frozen")?,
    })
}
