//! Rail adapters.
//!
//! The core never talks to a rail directly. It hands an [`Instruction`] to a
//! rail and records the [`SubmitOutcome`]. Every instruction carries a
//! deterministic `message_id` derived from the payment ID, so the rail can be
//! asked "did you receive this?" after a timeout or crash.
//!
//! Two traits, same contract:
//! - [`RailAdapter`] is synchronous, for the deterministic in-memory simulator.
//! - [`Rail`] is async, for the service: the Fedwire HTTP client, the Base
//!   USDC adapter, and a wrapper that puts the simulator behind it for tests.

#[cfg(feature = "base")]
pub mod base_usdc;
pub mod calendar;
pub mod chain;
pub mod fedwire_http;
pub mod fedwire_sim;
pub mod iso20022;

use chrono::NaiveDate;
use ledger_core::{Money, PaymentId};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Instruction {
    pub payment: PaymentId,
    /// Deterministic and unique per payment; the rail's dedupe key.
    pub message_id: String,
    pub amount: Money,
    pub beneficiary: Beneficiary,
    /// Our client, as the originator of the payment.
    pub originator_name: String,
    /// Fedwire business day the wire settles on.
    pub value_date: Option<NaiveDate>,
    /// Free-text remittance information for the beneficiary.
    pub remittance: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Beneficiary {
    BankAccount {
        name: String,
        routing_number: String,
        account_number: String,
    },
    Wallet {
        /// Name of the wallet's owner, for screening.
        name: String,
        address: String,
    },
}

impl Beneficiary {
    pub fn name(&self) -> &str {
        match self {
            Beneficiary::BankAccount { name, .. } | Beneficiary::Wallet { name, .. } => name,
        }
    }
}

/// Result of handing an instruction to a rail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubmitOutcome {
    /// The rail acknowledged receipt. `rail_ref` is its reference (IMAD, tx hash).
    /// Whether that is already final depends on the rail.
    Accepted { rail_ref: String },
    /// The rail refused it; no money moved.
    Rejected { reason: String },
    /// Timeout or dropped response: money may or may not have moved.
    /// Must be resolved with a status query, never by resending blind.
    Unknown,
}

/// What the rail says about a message it may have received.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RailStatus {
    /// The rail has no record of the message. Only now is a resend (with the
    /// same message ID) safe.
    NotFound,
    /// Received, not final yet (e.g. too few confirmations).
    Pending {
        rail_ref: String,
    },
    Settled {
        rail_ref: String,
    },
    Rejected {
        reason: String,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum RailError {
    #[error("rail unavailable: {0}")]
    Unavailable(String),
    #[error("outside operating hours")]
    Closed,
    #[error("invalid instruction: {0}")]
    Invalid(String),
}

/// Synchronous rail, used by the deterministic simulator.
pub trait RailAdapter {
    fn submit(&mut self, ix: &Instruction) -> Result<SubmitOutcome, RailError>;
    fn query(&mut self, message_id: &str) -> Result<RailStatus, RailError>;
}

/// Async rail, used by the service.
#[async_trait::async_trait]
pub trait Rail: Send + Sync {
    async fn submit(&self, ix: &Instruction) -> Result<SubmitOutcome, RailError>;
    async fn query(&self, message_id: &str) -> Result<RailStatus, RailError>;
    /// Like [`Rail::query`], but the rail may also check that what it paid
    /// matches the instruction (recipient and amount).
    async fn query_for(&self, ix: &Instruction) -> Result<RailStatus, RailError> {
        self.query(&ix.message_id).await
    }
}

/// The in-memory simulator behind the async trait, so the service's workers
/// can be chaos-tested against it without a network.
#[derive(Clone)]
pub struct SharedSim(pub Arc<Mutex<fedwire_sim::FedwireSim>>);

impl SharedSim {
    pub fn new(sim: fedwire_sim::FedwireSim) -> Self {
        Self(Arc::new(Mutex::new(sim)))
    }

    pub fn with<T>(
        &self,
        f: impl FnOnce(&mut fedwire_sim::FedwireSim) -> T,
    ) -> Result<T, RailError> {
        let mut g = self
            .0
            .lock()
            .map_err(|_| RailError::Unavailable("simulator lock poisoned".into()))?;
        Ok(f(&mut g))
    }
}

#[async_trait::async_trait]
impl Rail for SharedSim {
    async fn submit(&self, ix: &Instruction) -> Result<SubmitOutcome, RailError> {
        self.with(|s| s.submit(ix))?
    }
    async fn query(&self, message_id: &str) -> Result<RailStatus, RailError> {
        self.with(|s| s.query(message_id))?
    }
}

/// Deterministic message ID for a payment on a rail. Same payment, same ID,
/// always; this is what makes rail-level dedupe and status queries possible.
pub fn message_id_for(payment: &PaymentId) -> String {
    format!("msg_{}", payment.as_str())
}
