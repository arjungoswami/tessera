//! Postgres implementation of the chain transaction journal.

use crate::Store;
use rails::chain::{ChainTx, TxJournal, WalletLock};
use rails::RailError;
use sqlx::Row;

fn rail_err(e: sqlx::Error) -> RailError {
    RailError::Unavailable(format!("tx journal: {e}"))
}

#[async_trait::async_trait]
impl TxJournal for Store {
    async fn record(&self, tx: &ChainTx) -> Result<(), RailError> {
        sqlx::query(
            "INSERT INTO chain_txs (tx_hash, message_id, wallet, nonce, max_fee_per_gas, max_priority_fee_per_gas)
             VALUES ($1, $2, $3, $4, $5, $6) ON CONFLICT (tx_hash) DO NOTHING",
        )
        .bind(&tx.tx_hash)
        .bind(&tx.message_id)
        .bind(&tx.wallet)
        .bind(i64::try_from(tx.nonce).map_err(|_| RailError::Invalid("nonce".into()))?)
        .bind(tx.max_fee_per_gas.to_string())
        .bind(tx.max_priority_fee_per_gas.to_string())
        .execute(self.pool())
        .await
        .map_err(rail_err)?;
        Ok(())
    }

    async fn latest(&self, message_id: &str) -> Result<Option<ChainTx>, RailError> {
        let row = sqlx::query(
            "SELECT tx_hash, message_id, wallet, nonce, max_fee_per_gas, max_priority_fee_per_gas
             FROM chain_txs WHERE message_id = $1 ORDER BY id DESC LIMIT 1",
        )
        .bind(message_id)
        .fetch_optional(self.pool())
        .await
        .map_err(rail_err)?;
        row.as_ref().map(from_row).transpose()
    }

    async fn all(&self, message_id: &str) -> Result<Vec<ChainTx>, RailError> {
        let rows = sqlx::query(
            "SELECT tx_hash, message_id, wallet, nonce, max_fee_per_gas, max_priority_fee_per_gas
             FROM chain_txs WHERE message_id = $1 ORDER BY id DESC",
        )
        .bind(message_id)
        .fetch_all(self.pool())
        .await
        .map_err(rail_err)?;
        rows.iter().map(from_row).collect()
    }

    async fn nonce_owner(&self, wallet: &str, nonce: u64) -> Result<Option<String>, RailError> {
        sqlx::query_scalar(
            "SELECT message_id FROM chain_txs WHERE wallet = $1 AND nonce = $2
             ORDER BY id DESC LIMIT 1",
        )
        .bind(wallet)
        .bind(i64::try_from(nonce).map_err(|_| RailError::Invalid("nonce".into()))?)
        .fetch_optional(self.pool())
        .await
        .map_err(rail_err)
    }

    async fn max_nonce(&self, wallet: &str) -> Result<Option<u64>, RailError> {
        let n: Option<i64> =
            sqlx::query_scalar("SELECT MAX(nonce) FROM chain_txs WHERE wallet = $1")
                .bind(wallet)
                .fetch_one(self.pool())
                .await
                .map_err(rail_err)?;
        Ok(n.and_then(|n| u64::try_from(n).ok()))
    }

    /// A transaction-scoped advisory lock: held until the guard (the open
    /// transaction) is dropped, which rolls it back and releases the lock.
    async fn lock_wallet(&self, wallet: &str) -> Result<WalletLock, RailError> {
        let mut tx = self.pool().begin().await.map_err(rail_err)?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!("tessera-wallet:{wallet}"))
            .execute(&mut *tx)
            .await
            .map_err(rail_err)?;
        Ok(WalletLock::new(Box::new(tx)))
    }
}

fn from_row(r: &sqlx::postgres::PgRow) -> Result<ChainTx, RailError> {
    let parse = |col: &str| -> Result<u128, RailError> {
        r.try_get::<String, _>(col)
            .map_err(rail_err)?
            .parse()
            .map_err(|_| RailError::Unavailable(format!("tx journal: bad {col}")))
    };
    Ok(ChainTx {
        tx_hash: r.try_get("tx_hash").map_err(rail_err)?,
        message_id: r.try_get("message_id").map_err(rail_err)?,
        wallet: r.try_get("wallet").map_err(rail_err)?,
        nonce: u64::try_from(r.try_get::<i64, _>("nonce").map_err(rail_err)?)
            .map_err(|_| RailError::Unavailable("tx journal: bad nonce".into()))?,
        max_fee_per_gas: parse("max_fee_per_gas")?,
        max_priority_fee_per_gas: parse("max_priority_fee_per_gas")?,
    })
}
