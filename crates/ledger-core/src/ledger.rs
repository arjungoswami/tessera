//! Double-entry journals.
//!
//! Every movement of money is a `Journal`: a set of entries whose amounts sum
//! to zero per currency. Journals are immutable once built; mistakes are fixed
//! by posting a compensating journal, never by editing.
//!
//! Sign convention: positive = debit, negative = credit.
//! - Asset accounts (Fed master, USDC treasury) increase with debits.
//! - Liability accounts (client balances) increase with credits.

use crate::ids::{AccountId, JournalId, PaymentId};
use crate::money::{Currency, Money, MoneyError};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountKind {
    /// Money owed to a client. Normal balance is a credit.
    ClientLiability,
    /// Reserves at the central bank. Normal balance is a debit.
    FedMaster,
    /// USDC held in our wallets. Normal balance is a debit.
    UsdcTreasury,
    /// Money that has left a client but not yet settled on a rail.
    InFlight,
    /// Inbound funds that could not be matched to a client.
    Suspense,
    /// Fee income.
    Fees,
    /// USD/USDC conversion position (1:1 mint and redeem with the issuer).
    Conversion,
    /// Owners' capital; the source of opening balances.
    Equity,
    /// USDC at client deposit addresses awaiting a sweep.
    UsdcDeposits,
}

/// Sub-balance within an account. Client funds move `Available -> Held` when a
/// payment is accepted, and out of `Held` when it settles.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Bucket {
    Available,
    Held,
}

impl Bucket {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Available => "available",
            Self::Held => "held",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "available" => Some(Self::Available),
            "held" => Some(Self::Held),
            _ => None,
        }
    }
}

impl AccountKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ClientLiability => "client_liability",
            Self::FedMaster => "fed_master",
            Self::UsdcTreasury => "usdc_treasury",
            Self::InFlight => "in_flight",
            Self::Suspense => "suspense",
            Self::Fees => "fees",
            Self::Conversion => "conversion",
            Self::Equity => "equity",
            Self::UsdcDeposits => "usdc_deposits",
        }
    }
}

/// Well-known internal accounts. Client accounts get generated IDs.
pub mod accounts {
    use crate::AccountId;

    /// Reserves at the Fed (asset, USD).
    pub fn fed_master() -> AccountId {
        AccountId::from_suffix("fed_master")
    }
    /// USDC held in the payout vault (asset, USDC).
    pub fn usdc_treasury() -> AccountId {
        AccountId::from_suffix("usdc_treasury")
    }
    /// USD/USDC 1:1 conversion position. Its USD and USDC legs offset.
    pub fn usdc_conversion() -> AccountId {
        AccountId::from_suffix("usdc_conversion")
    }
    /// Wires accepted by the rail but not yet final.
    pub fn in_flight_fedwire() -> AccountId {
        AccountId::from_suffix("in_flight_fedwire")
    }
    /// USDC payouts mined but not yet past the confirmation depth.
    pub fn in_flight_base_usdc() -> AccountId {
        AccountId::from_suffix("in_flight_base_usdc")
    }
    /// Inbound funds that could not be matched to a client.
    pub fn suspense() -> AccountId {
        AccountId::from_suffix("suspense")
    }
    /// Owners' capital (opening balances, e.g. the initial USDC float).
    pub fn equity() -> AccountId {
        AccountId::from_suffix("equity")
    }
    /// USDC received at client deposit addresses and not yet swept (asset, USDC).
    pub fn usdc_deposits() -> AccountId {
        AccountId::from_suffix("usdc_deposits")
    }
    /// Fee income (and sub-cent deposit dust).
    pub fn fees() -> AccountId {
        AccountId::from_suffix("fees")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub account: AccountId,
    pub bucket: Bucket,
    pub amount: Money,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Journal {
    pub id: JournalId,
    pub payment: Option<PaymentId>,
    pub description: String,
    entries: Vec<Entry>,
}

impl Journal {
    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum LedgerError {
    #[error("journal has fewer than two entries")]
    TooFewEntries,
    #[error("journal contains a zero-amount entry")]
    ZeroEntry,
    #[error("journal does not balance for {0:?}: off by {1} minor units")]
    Unbalanced(Currency, i64),
    #[error("a transfer amount must be positive")]
    NonPositiveTransfer,
    #[error(transparent)]
    Money(#[from] MoneyError),
}

/// Builds a journal and refuses to produce one that does not balance.
#[derive(Debug)]
pub struct JournalBuilder {
    id: JournalId,
    payment: Option<PaymentId>,
    description: String,
    entries: Vec<Entry>,
}

impl JournalBuilder {
    pub fn new(id: JournalId, description: impl Into<String>) -> Self {
        Self {
            id,
            payment: None,
            description: description.into(),
            entries: Vec::new(),
        }
    }

    pub fn for_payment(mut self, payment: PaymentId) -> Self {
        self.payment = Some(payment);
        self
    }

    pub fn debit(mut self, account: &AccountId, bucket: Bucket, amount: Money) -> Self {
        self.entries.push(Entry {
            account: account.clone(),
            bucket,
            amount,
        });
        self
    }

    /// Credit is a negative entry. `amount` is given as a positive number.
    pub fn credit(
        mut self,
        account: &AccountId,
        bucket: Bucket,
        amount: Money,
    ) -> Result<Self, LedgerError> {
        self.entries.push(Entry {
            account: account.clone(),
            bucket,
            amount: amount.checked_neg()?,
        });
        Ok(self)
    }

    /// Convenience: move `amount` from one (account, bucket) to another.
    /// The source is debited for liabilities going down; callers should think
    /// in debit/credit terms, but this covers the common "move" case.
    pub fn transfer(
        self,
        debit: (&AccountId, Bucket),
        credit: (&AccountId, Bucket),
        amount: Money,
    ) -> Result<Self, LedgerError> {
        // A negative amount would silently move money the other way.
        if amount.minor() <= 0 {
            return Err(LedgerError::NonPositiveTransfer);
        }
        self.debit(debit.0, debit.1, amount)
            .credit(credit.0, credit.1, amount)
    }

    pub fn build(self) -> Result<Journal, LedgerError> {
        if self.entries.len() < 2 {
            return Err(LedgerError::TooFewEntries);
        }
        let mut sums: BTreeMap<Currency, i64> = BTreeMap::new();
        for e in &self.entries {
            if e.amount.minor() == 0 {
                return Err(LedgerError::ZeroEntry);
            }
            let s = sums.entry(e.amount.currency()).or_insert(0);
            *s = s
                .checked_add(e.amount.minor())
                .ok_or(MoneyError::Overflow)?;
        }
        if let Some((cur, off)) = sums.into_iter().find(|(_, s)| *s != 0) {
            return Err(LedgerError::Unbalanced(cur, off));
        }
        Ok(Journal {
            id: self.id,
            payment: self.payment,
            description: self.description,
            entries: self.entries,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usd(m: i64) -> Money {
        Money::new(m, Currency::Usd)
    }

    #[test]
    fn hold_journal_balances() {
        let client = AccountId::from_suffix("client1");
        let j = JournalBuilder::new(JournalId::from_suffix(1), "hold for payout")
            .transfer(
                (&client, Bucket::Available),
                (&client, Bucket::Held),
                usd(1050),
            )
            .and_then(JournalBuilder::build);
        assert!(j.is_ok());
    }

    #[test]
    fn rejects_unbalanced() {
        let a = AccountId::from_suffix("a");
        let b = AccountId::from_suffix("b");
        let err = JournalBuilder::new(JournalId::from_suffix(1), "bad")
            .debit(&a, Bucket::Available, usd(100))
            .debit(&b, Bucket::Available, usd(-99))
            .build();
        assert_eq!(err, Err(LedgerError::Unbalanced(Currency::Usd, 1)));
    }

    #[test]
    fn rejects_single_entry() {
        let a = AccountId::from_suffix("a");
        let err = JournalBuilder::new(JournalId::from_suffix(1), "bad")
            .debit(&a, Bucket::Available, usd(100))
            .build();
        assert_eq!(err, Err(LedgerError::TooFewEntries));
    }
}
