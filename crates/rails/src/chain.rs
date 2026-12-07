//! The chain transaction journal: what the USDC rail writes down *before* it
//! broadcasts a signed transaction.
//!
//! After a crash the core then knows which nonce a payment used and which
//! transaction hashes were sent for it. A stuck transaction can be replaced
//! with the same nonce and a higher fee, so at most one of them can ever be
//! mined, instead of guessing and spending a new nonce.
//!
//! The trait uses plain types so storage crates can implement it without
//! depending on a chain library.

use crate::RailError;
use std::sync::Mutex;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChainTx {
    pub message_id: String,
    /// Lowercase 0x address of the signing wallet.
    pub wallet: String,
    pub nonce: u64,
    /// Lowercase 0x transaction hash.
    pub tx_hash: String,
    pub max_fee_per_gas: u128,
    pub max_priority_fee_per_gas: u128,
}

#[async_trait::async_trait]
pub trait TxJournal: Send + Sync {
    /// Durably record a signed transaction. Called before broadcasting it.
    async fn record(&self, tx: &ChainTx) -> Result<(), RailError>;
    /// The most recent transaction recorded for `message_id`, if any.
    async fn latest(&self, message_id: &str) -> Result<Option<ChainTx>, RailError>;
    /// Every transaction recorded for `message_id`, newest first.
    async fn all(&self, message_id: &str) -> Result<Vec<ChainTx>, RailError>;
    /// The message that most recently used `nonce` on `wallet`, if any.
    async fn nonce_owner(&self, wallet: &str, nonce: u64) -> Result<Option<String>, RailError>;
    /// The highest nonce recorded for `wallet`, if any.
    async fn max_nonce(&self, wallet: &str) -> Result<Option<u64>, RailError>;
    /// Hold an exclusive lock on `wallet` across every process sharing this
    /// journal, until the returned guard is dropped. This is what makes the
    /// nonce manager a single writer even with several service instances.
    async fn lock_wallet(&self, wallet: &str) -> Result<WalletLock, RailError>;
}

/// Held while a nonce is chosen, signed, journaled and broadcast.
pub struct WalletLock(#[allow(dead_code)] Box<dyn std::any::Any + Send>);

impl WalletLock {
    pub fn new(inner: Box<dyn std::any::Any + Send>) -> Self {
        Self(inner)
    }
}

/// In-memory journal for tests and devnets. Not durable, and its wallet lock
/// only covers one process.
#[derive(Default)]
pub struct MemoryJournal(Mutex<Vec<ChainTx>>, std::sync::Arc<tokio::sync::Mutex<()>>);

impl MemoryJournal {
    pub fn all(&self) -> Vec<ChainTx> {
        self.0.lock().map(|v| v.clone()).unwrap_or_default()
    }
}

#[async_trait::async_trait]
impl TxJournal for MemoryJournal {
    async fn record(&self, tx: &ChainTx) -> Result<(), RailError> {
        self.0
            .lock()
            .map_err(|_| RailError::Unavailable("journal lock poisoned".into()))?
            .push(tx.clone());
        Ok(())
    }

    async fn latest(&self, message_id: &str) -> Result<Option<ChainTx>, RailError> {
        Ok(self
            .0
            .lock()
            .map_err(|_| RailError::Unavailable("journal lock poisoned".into()))?
            .iter()
            .rev()
            .find(|t| t.message_id == message_id)
            .cloned())
    }

    async fn all(&self, message_id: &str) -> Result<Vec<ChainTx>, RailError> {
        Ok(self
            .0
            .lock()
            .map_err(|_| RailError::Unavailable("journal lock poisoned".into()))?
            .iter()
            .rev()
            .filter(|t| t.message_id == message_id)
            .cloned()
            .collect())
    }

    async fn nonce_owner(&self, wallet: &str, nonce: u64) -> Result<Option<String>, RailError> {
        Ok(self
            .0
            .lock()
            .map_err(|_| RailError::Unavailable("journal lock poisoned".into()))?
            .iter()
            .rev()
            .find(|t| t.wallet == wallet && t.nonce == nonce)
            .map(|t| t.message_id.clone()))
    }

    async fn max_nonce(&self, wallet: &str) -> Result<Option<u64>, RailError> {
        Ok(self
            .0
            .lock()
            .map_err(|_| RailError::Unavailable("journal lock poisoned".into()))?
            .iter()
            .filter(|t| t.wallet == wallet)
            .map(|t| t.nonce)
            .max())
    }

    async fn lock_wallet(&self, _wallet: &str) -> Result<WalletLock, RailError> {
        // Covers one process only; fine for tests and devnets.
        let guard = self.1.clone().lock_owned().await;
        Ok(WalletLock::new(Box::new(guard)))
    }
}
