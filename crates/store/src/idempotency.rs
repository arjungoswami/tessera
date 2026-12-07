//! Idempotency keys, claimed in the same transaction as the work they protect.
//!
//! 1. `begin` opens a transaction and inserts the key with `ON CONFLICT DO
//!    NOTHING`. A concurrent request with the same key blocks on the primary
//!    key until the first commits or rolls back, but only for a bounded time:
//!    after that it gets `IdempotencyInProgress` (HTTP 409, retry shortly).
//! 2. If the key already exists, the transaction is abandoned and the stored
//!    response is replayed, provided the method, path and body hash match;
//!    otherwise `IdempotencyMismatch` (HTTP 409).
//! 3. The caller does its work in the returned transaction and calls
//!    `finish` with the response before committing. Key, work and response
//!    commit together or not at all.

use crate::{Result, Store, StoreError, Tx};
use serde_json::Value;
use sqlx::Row;

/// How long a duplicate waits for an in-flight original before giving up.
const IN_FLIGHT_WAIT: &str = "3s";

/// What identifies a request for idempotency purposes.
#[derive(Debug, Clone, Copy)]
pub struct IdemRequest<'a> {
    /// Whose key it is: a client ID, or `internal` for operations endpoints.
    pub scope: &'a str,
    pub key: &'a str,
    pub method: &'a str,
    pub path: &'a str,
    /// sha256 of the canonical request body.
    pub hash: &'a str,
}

/// The response for an idempotent request, fresh or replayed.
#[derive(Debug, Clone)]
pub struct Stored {
    pub status: u16,
    pub body: Value,
    pub replayed: bool,
}

pub enum IdemStart {
    /// First time: do the work in this transaction, then `finish` and commit.
    Fresh(Tx<'static>),
    /// Seen before: return this.
    Replay(Stored),
}

fn is_lock_timeout(e: &sqlx::Error) -> bool {
    matches!(e, sqlx::Error::Database(d) if d.code().as_deref() == Some("55P03"))
}

impl Store {
    pub async fn idem_begin(&self, idem: IdemRequest<'_>) -> Result<IdemStart> {
        let mut tx = self.begin().await?;
        sqlx::query(&format!("SET LOCAL lock_timeout = '{IN_FLIGHT_WAIT}'"))
            .execute(&mut *tx)
            .await?;
        let inserted = sqlx::query(
            "INSERT INTO idempotency_keys (scope, key, request_method, request_path, request_hash)
             VALUES ($1, $2, $3, $4, $5) ON CONFLICT DO NOTHING",
        )
        .bind(idem.scope)
        .bind(idem.key)
        .bind(idem.method)
        .bind(idem.path)
        .bind(idem.hash)
        .execute(&mut *tx)
        .await;
        let claimed = match inserted {
            Ok(r) => r.rows_affected() == 1,
            Err(e) if is_lock_timeout(&e) => return Err(StoreError::IdempotencyInProgress),
            Err(e) => return Err(e.into()),
        };
        if !claimed {
            tx.rollback().await?;
            return Ok(IdemStart::Replay(self.idem_replay(idem).await?));
        }
        sqlx::query("SET LOCAL lock_timeout = DEFAULT")
            .execute(&mut *tx)
            .await?;
        Ok(IdemStart::Fresh(tx))
    }

    /// Look up a key without claiming it: the stored response if there is
    /// one, `None` if the key is unused. Lets the API answer a retry with
    /// its original response before running any other checks (whose answer
    /// may have changed since, for example a freeze).
    pub async fn idem_peek(&self, idem: IdemRequest<'_>) -> Result<Option<Stored>> {
        match self.idem_replay(idem).await {
            Ok(s) => Ok(Some(s)),
            Err(StoreError::IdempotencyInProgress) => {
                let exists: bool = sqlx::query_scalar(
                    "SELECT EXISTS (SELECT 1 FROM idempotency_keys WHERE scope = $1 AND key = $2)",
                )
                .bind(idem.scope)
                .bind(idem.key)
                .fetch_one(self.pool())
                .await?;
                if exists {
                    Err(StoreError::IdempotencyInProgress)
                } else {
                    Ok(None)
                }
            }
            Err(e) => Err(e),
        }
    }

    pub async fn idem_finish(
        tx: &mut Tx<'_>,
        idem: IdemRequest<'_>,
        status: u16,
        body: &Value,
    ) -> Result<()> {
        sqlx::query(
            "UPDATE idempotency_keys SET response_status = $3, response_body = $4
             WHERE scope = $1 AND key = $2",
        )
        .bind(idem.scope)
        .bind(idem.key)
        .bind(i32::from(status))
        .bind(body)
        .execute(&mut **tx)
        .await?;
        Ok(())
    }

    async fn idem_replay(&self, idem: IdemRequest<'_>) -> Result<Stored> {
        let row = sqlx::query(
            "SELECT request_method, request_path, request_hash, response_status, response_body
             FROM idempotency_keys WHERE scope = $1 AND key = $2",
        )
        .bind(idem.scope)
        .bind(idem.key)
        .fetch_optional(self.pool())
        .await?
        // Expired between our insert attempt and this read: let the client retry.
        .ok_or(StoreError::IdempotencyInProgress)?;
        let method: String = row.try_get("request_method")?;
        let path: String = row.try_get("request_path")?;
        let hash: String = row.try_get("request_hash")?;
        if method != idem.method || path != idem.path || hash != idem.hash {
            return Err(StoreError::IdempotencyMismatch);
        }
        let status: Option<i32> = row.try_get("response_status")?;
        let body: Option<Value> = row.try_get("response_body")?;
        match (status, body) {
            (Some(s), Some(body)) => Ok(Stored {
                status: u16::try_from(s).map_err(|_| StoreError::Corrupt("status".into()))?,
                body,
                replayed: true,
            }),
            _ => Err(StoreError::IdempotencyInProgress),
        }
    }
}
