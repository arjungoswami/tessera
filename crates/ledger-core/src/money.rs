//! Money is an integer amount of minor units tagged with its currency.
//!
//! Floats are never used. Arithmetic is checked, and mixing currencies is an error.

use serde::{Deserialize, Serialize};
use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Currency {
    /// US dollar, 2 decimal places (cents).
    Usd,
    /// USDC, 6 decimal places on-chain. Tracked as its own currency in the
    /// treasury; client balances are USD.
    Usdc,
}

impl Currency {
    pub const fn decimals(self) -> u32 {
        match self {
            Currency::Usd => 2,
            Currency::Usdc => 6,
        }
    }

    pub const fn code(self) -> &'static str {
        match self {
            Currency::Usd => "USD",
            Currency::Usdc => "USDC",
        }
    }

    /// Parse an ISO-style code, case-insensitively ("usd", "USD").
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_uppercase().as_str() {
            "USD" => Some(Currency::Usd),
            "USDC" => Some(Currency::Usdc),
            _ => None,
        }
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum MoneyError {
    #[error("currency mismatch: {0:?} vs {1:?}")]
    CurrencyMismatch(Currency, Currency),
    #[error("arithmetic overflow")]
    Overflow,
}

/// A signed amount in minor units. Signed because ledger entries are debits (+)
/// and credits (-) of the same type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Money {
    minor: i64,
    currency: Currency,
}

impl Money {
    pub const fn new(minor: i64, currency: Currency) -> Self {
        Self { minor, currency }
    }

    pub const fn zero(currency: Currency) -> Self {
        Self::new(0, currency)
    }

    pub const fn minor(self) -> i64 {
        self.minor
    }

    pub const fn currency(self) -> Currency {
        self.currency
    }

    pub const fn is_negative(self) -> bool {
        self.minor < 0
    }

    pub fn checked_add(self, other: Money) -> Result<Money, MoneyError> {
        self.same_currency(other)?;
        self.minor
            .checked_add(other.minor)
            .map(|m| Money::new(m, self.currency))
            .ok_or(MoneyError::Overflow)
    }

    pub fn checked_sub(self, other: Money) -> Result<Money, MoneyError> {
        self.same_currency(other)?;
        self.minor
            .checked_sub(other.minor)
            .map(|m| Money::new(m, self.currency))
            .ok_or(MoneyError::Overflow)
    }

    pub fn checked_neg(self) -> Result<Money, MoneyError> {
        self.minor
            .checked_neg()
            .map(|m| Money::new(m, self.currency))
            .ok_or(MoneyError::Overflow)
    }

    fn same_currency(self, other: Money) -> Result<(), MoneyError> {
        if self.currency == other.currency {
            Ok(())
        } else {
            Err(MoneyError::CurrencyMismatch(self.currency, other.currency))
        }
    }
}

impl fmt::Display for Money {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let scale = 10i64.pow(self.currency.decimals());
        let sign = if self.minor < 0 { "-" } else { "" };
        let abs = self.minor.unsigned_abs();
        write!(
            f,
            "{sign}{}.{:0width$} {}",
            abs / scale as u64,
            abs % scale as u64,
            self.currency.code(),
            width = self.currency.decimals() as usize
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adds_same_currency() {
        let a = Money::new(1050, Currency::Usd);
        let b = Money::new(50, Currency::Usd);
        assert_eq!(a.checked_add(b), Ok(Money::new(1100, Currency::Usd)));
    }

    #[test]
    fn rejects_mixed_currency() {
        let a = Money::new(1, Currency::Usd);
        let b = Money::new(1, Currency::Usdc);
        assert_eq!(
            a.checked_add(b),
            Err(MoneyError::CurrencyMismatch(Currency::Usd, Currency::Usdc))
        );
    }

    #[test]
    fn detects_overflow() {
        let a = Money::new(i64::MAX, Currency::Usd);
        assert_eq!(
            a.checked_add(Money::new(1, Currency::Usd)),
            Err(MoneyError::Overflow)
        );
    }

    #[test]
    fn displays_with_decimals() {
        assert_eq!(Money::new(1050, Currency::Usd).to_string(), "10.50 USD");
        assert_eq!(Money::new(-7, Currency::Usd).to_string(), "-0.07 USD");
        assert_eq!(
            Money::new(1_500_000, Currency::Usdc).to_string(),
            "1.500000 USDC"
        );
    }
}
