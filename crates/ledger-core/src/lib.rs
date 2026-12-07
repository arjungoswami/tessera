//! Core domain types for Tessera.
//!
//! This crate has no I/O. It defines what is *allowed* to happen to money;
//! storage and rails live elsewhere and must go through these types.

pub mod ids;
pub mod ledger;
pub mod money;
pub mod payment;
pub mod posting;

pub use ids::{AccountId, JournalId, PaymentId};
pub use ledger::{accounts, AccountKind, Bucket, Entry, Journal, JournalBuilder, LedgerError};
pub use money::{Currency, Money, MoneyError};
pub use payment::{PaymentStatus, Rail, TransitionError};
