//! Postgres-backed store for the payment core.
//!
//! Every public operation that changes money is **one database transaction**
//! that writes the state change, its journals (through [`ledger_core`]'s
//! builder and posting rules), an audit event and an outbox event together.
//! Nothing here holds state in memory: any process can die at any point and
//! another can pick up the work from the database.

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
        let pool = PgPoolOptions::new()
            .max_connections(max_connections)
            .connect(url)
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
        if name.trim().is_empty() {
            return Err(StoreError::Invalid("name is required".into()));
        }
        let id = AccountId::from_suffix(new_suffix());
        let api_key = format!("sk_test_{}", random_token(32));
        let webhook_secret = format!("whsec_{}", random_token(32));
        let mut tx = self.begin().await?;
        sqlx::query("INSERT INTO accounts (id, kind) VALUES ($1, 'client_liability')")
            .bind(id.as_str())
            .execute(&mut *tx)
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
            .fetch_one(&mut *tx)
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
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO balances (account_id, bucket, currency) VALUES ($1, 'available', 'USD'), ($1, 'held', 'USD')",
        )
        .bind(id.as_str())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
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
            "SELECT id, name, account_number, webhook_url, webhook_secret, review_threshold
             FROM clients WHERE api_key_hash = $1",
        )
        .bind(sha256_hex(api_key.as_bytes()))
        .fetch_optional(&self.pool)
        .await?;
        row.map(|r| client_from_row(&r)).transpose()
    }

    pub async fn client(&self, id: &AccountId) -> Result<Client> {
        let row = sqlx::query(
            "SELECT id, name, account_number, webhook_url, webhook_secret, review_threshold
             FROM clients WHERE id = $1",
        )
        .bind(id.as_str())
        .fetch_optional(&self.pool)
        .await?
        .ok_or(StoreError::NotFound)?;
        client_from_row(&row)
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
    })
}
