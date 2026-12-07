//! In-memory Fedwire simulator with fault injection.
//!
//! Models the properties that matter for correctness, not the real protocol:
//! - Accepted messages are final (no reversal).
//! - Duplicate `message_id`s are deduped (returns the original result).
//! - Responses can be dropped after the message was processed (the classic
//!   "sent but don't know it" case), or the call can fail before processing.
//! - Some messages are rejected (e.g. invalid beneficiary account).
//!
//! This is the deterministic, in-process rail used by the chaos harness. The
//! networked simulator (`crates/fedsim`) adds ISO 20022 messages, operating
//! hours and an account statement on top of the same behaviour.

use crate::{Instruction, RailAdapter, RailError, RailStatus, SubmitOutcome};
use ledger_core::Money;
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy)]
pub struct FaultConfig {
    /// Probability the call fails before the message is processed.
    pub fail_before: f64,
    /// Probability the message is processed but the response is lost.
    pub drop_response: f64,
    /// Probability the message is rejected.
    pub reject: f64,
}

impl FaultConfig {
    pub const NONE: Self = Self {
        fail_before: 0.0,
        drop_response: 0.0,
        reject: 0.0,
    };
}

#[derive(Debug, Clone)]
struct Record {
    status: RailStatus,
    amount: Money,
}

pub struct FedwireSim {
    rng: StdRng,
    faults: FaultConfig,
    seq: u64,
    received: BTreeMap<String, Record>,
}

impl FedwireSim {
    pub fn new(seed: u64, faults: FaultConfig) -> Self {
        Self {
            rng: StdRng::seed_from_u64(seed),
            faults,
            seq: 0,
            received: BTreeMap::new(),
        }
    }

    /// Total amount the rail has settled. Used by reconciliation:
    /// this must equal what our ledger says left the Fed master account.
    pub fn settled_total_minor(&self) -> i64 {
        self.received
            .values()
            .filter(|r| matches!(r.status, RailStatus::Settled { .. }))
            .map(|r| r.amount.minor())
            .sum()
    }

    /// How many times each message settled. Anything above 1 is a double payment.
    pub fn settled_count(&self) -> usize {
        self.received
            .values()
            .filter(|r| matches!(r.status, RailStatus::Settled { .. }))
            .count()
    }
}

impl RailAdapter for FedwireSim {
    fn submit(&mut self, ix: &Instruction) -> Result<SubmitOutcome, RailError> {
        if self.rng.gen_bool(self.faults.fail_before) {
            return Err(RailError::Unavailable("connection reset".into()));
        }

        // Dedupe: a resubmitted message returns the original result and
        // never moves money twice.
        if let Some(rec) = self.received.get(&ix.message_id) {
            return Ok(match &rec.status {
                RailStatus::Settled { rail_ref } | RailStatus::Pending { rail_ref } => {
                    SubmitOutcome::Accepted {
                        rail_ref: rail_ref.clone(),
                    }
                }
                RailStatus::Rejected { reason } => SubmitOutcome::Rejected {
                    reason: reason.clone(),
                },
                RailStatus::NotFound => SubmitOutcome::Unknown,
            });
        }

        let status = if self.rng.gen_bool(self.faults.reject) {
            RailStatus::Rejected {
                reason: "beneficiary account not found".into(),
            }
        } else {
            self.seq += 1;
            // Fedwire is final on acceptance; the sim settles immediately.
            RailStatus::Settled {
                rail_ref: format!("IMAD{:010}", self.seq),
            }
        };
        self.received.insert(
            ix.message_id.clone(),
            Record {
                status: status.clone(),
                amount: ix.amount,
            },
        );

        if self.rng.gen_bool(self.faults.drop_response) {
            return Ok(SubmitOutcome::Unknown);
        }
        Ok(match status {
            RailStatus::Settled { rail_ref } | RailStatus::Pending { rail_ref } => {
                SubmitOutcome::Accepted { rail_ref }
            }
            RailStatus::Rejected { reason } => SubmitOutcome::Rejected { reason },
            RailStatus::NotFound => SubmitOutcome::Unknown,
        })
    }

    fn query(&mut self, message_id: &str) -> Result<RailStatus, RailError> {
        Ok(self
            .received
            .get(message_id)
            .map(|r| r.status.clone())
            .unwrap_or(RailStatus::NotFound))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{message_id_for, Beneficiary};
    use ledger_core::{Currency, PaymentId};

    fn ix() -> Instruction {
        let p = PaymentId::from_suffix(1);
        Instruction {
            message_id: message_id_for(&p),
            payment: p,
            amount: Money::new(10_000, Currency::Usd),
            beneficiary: Beneficiary::BankAccount {
                name: "Acme".into(),
                routing_number: "021000021".into(),
                account_number: "123".into(),
            },
            originator_name: "Client".into(),
            value_date: None,
            remittance: None,
        }
    }

    #[test]
    fn resubmission_is_deduped() {
        let mut sim = FedwireSim::new(1, FaultConfig::NONE);
        let a = sim.submit(&ix()).ok();
        let b = sim.submit(&ix()).ok();
        assert_eq!(a, b);
        assert_eq!(sim.settled_count(), 1);
    }

    #[test]
    fn dropped_response_is_visible_via_query() {
        let mut sim = FedwireSim::new(
            1,
            FaultConfig {
                drop_response: 1.0,
                ..FaultConfig::NONE
            },
        );
        assert_eq!(sim.submit(&ix()).ok(), Some(SubmitOutcome::Unknown));
        assert!(matches!(
            sim.query(&ix().message_id).ok(),
            Some(RailStatus::Settled { .. })
        ));
    }
}
