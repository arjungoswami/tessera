//! Which journals each payment transition posts.
//!
//! This is the single place that decides how money moves through the books
//! for an outbound payment. The Postgres store and the in-memory simulator
//! both call it, so the chaos harness exercises the same accounting rules the
//! service runs.
//!
//! ```text
//! accept      client.available -> client.held
//! submitted   client.held      -> in_flight(rail)
//! completed   in_flight(rail)  -> fed_master                (Fedwire)
//!             in_flight(rail)  -> usdc_conversion -> usdc_treasury   (USDC, two currencies)
//! released    client.held      -> client.available          (cancel, block, reject before acceptance)
//! returned    in_flight(rail)  -> client.available          (rail rejects after acceptance)
//! returned    fed_master       -> client.available          (settled wire sent back later)
//!             usdc_treasury -> usdc_conversion -> client.available   (USDC sent back)
//! ```
//!
//! Sign convention as in [`crate::ledger`]: `transfer(debit, credit)`.

use crate::ledger::accounts;
use crate::{
    AccountId, Bucket, Currency, Journal, JournalBuilder, JournalId, LedgerError, Money,
    MoneyError, PaymentId, PaymentStatus, Rail,
};

/// The facts about a payment that its journals depend on.
#[derive(Debug, Clone, Copy)]
pub struct Legs<'a> {
    pub payment: &'a PaymentId,
    pub client: &'a AccountId,
    pub rail: Rail,
    /// Amount in USD minor units (client balances are USD).
    pub amount: Money,
}

/// USD cents to USDC base units (6 decimals): 1 cent = 10_000 units.
pub fn usd_to_usdc(amount: Money) -> Result<Money, LedgerError> {
    if amount.currency() != Currency::Usd {
        return Err(MoneyError::CurrencyMismatch(amount.currency(), Currency::Usd).into());
    }
    amount
        .minor()
        .checked_mul(USDC_UNITS_PER_CENT)
        .map(|m| Money::new(m, Currency::Usdc))
        .ok_or(LedgerError::Money(MoneyError::Overflow))
}

/// USDC base units per USD cent (USDC has 6 decimals, cents have 2).
pub const USDC_UNITS_PER_CENT: i64 = 10_000;

/// Split an on-chain USDC amount into whole cents and sub-cent dust, so that
/// `cents * 10_000 + dust == units` exactly. `None` if the cents would not
/// fit in an i64 (far beyond the real USDC supply).
pub fn split_usdc_units(units: u128) -> Option<(i64, i64)> {
    let per = USDC_UNITS_PER_CENT as u128;
    let cents = i64::try_from(units / per).ok()?;
    let dust = (units % per) as i64; // always < 10_000
    Some((cents, dust))
}

pub fn in_flight_account(rail: Rail) -> AccountId {
    match rail {
        Rail::Fedwire => accounts::in_flight_fedwire(),
        Rail::BaseUsdc => accounts::in_flight_base_usdc(),
    }
}

/// Accepting a payment: reserve the funds.
pub fn hold(legs: Legs<'_>, id: JournalId) -> Result<Journal, LedgerError> {
    JournalBuilder::new(id, "hold for outbound payment")
        .for_payment(legs.payment.clone())
        .transfer(
            (legs.client, Bucket::Available),
            (legs.client, Bucket::Held),
            legs.amount,
        )?
        .build()
}

fn to_in_flight(legs: Legs<'_>, id: JournalId) -> Result<Journal, LedgerError> {
    JournalBuilder::new(id, "outbound payment accepted by rail")
        .for_payment(legs.payment.clone())
        .transfer(
            (legs.client, Bucket::Held),
            (&in_flight_account(legs.rail), Bucket::Available),
            legs.amount,
        )?
        .build()
}

fn settle(legs: Legs<'_>, id: JournalId) -> Result<Journal, LedgerError> {
    let in_flight = in_flight_account(legs.rail);
    let b = JournalBuilder::new(id, "outbound payment settled").for_payment(legs.payment.clone());
    match legs.rail {
        Rail::Fedwire => b
            .transfer(
                (&in_flight, Bucket::Available),
                (&accounts::fed_master(), Bucket::Available),
                legs.amount,
            )?
            .build(),
        Rail::BaseUsdc => {
            let conv = accounts::usdc_conversion();
            b.transfer(
                (&in_flight, Bucket::Available),
                (&conv, Bucket::Available),
                legs.amount,
            )?
            .transfer(
                (&conv, Bucket::Available),
                (&accounts::usdc_treasury(), Bucket::Available),
                usd_to_usdc(legs.amount)?,
            )?
            .build()
        }
    }
}

fn release(legs: Legs<'_>, id: JournalId, why: &str) -> Result<Journal, LedgerError> {
    JournalBuilder::new(id, format!("release hold: {why}"))
        .for_payment(legs.payment.clone())
        .transfer(
            (legs.client, Bucket::Held),
            (legs.client, Bucket::Available),
            legs.amount,
        )?
        .build()
}

fn return_from_in_flight(legs: Legs<'_>, id: JournalId) -> Result<Journal, LedgerError> {
    JournalBuilder::new(id, "outbound payment returned by rail")
        .for_payment(legs.payment.clone())
        .transfer(
            (&in_flight_account(legs.rail), Bucket::Available),
            (legs.client, Bucket::Available),
            legs.amount,
        )?
        .build()
}

/// A settled payment came back: the reverse of [`settle`], straight to the
/// client's available balance.
fn returned_after_settlement(legs: Legs<'_>, id: JournalId) -> Result<Journal, LedgerError> {
    let b = JournalBuilder::new(id, "settled payment returned by the beneficiary's bank")
        .for_payment(legs.payment.clone());
    match legs.rail {
        Rail::Fedwire => b
            .transfer(
                (&accounts::fed_master(), Bucket::Available),
                (legs.client, Bucket::Available),
                legs.amount,
            )?
            .build(),
        Rail::BaseUsdc => {
            let conv = accounts::usdc_conversion();
            b.transfer(
                (&accounts::usdc_treasury(), Bucket::Available),
                (&conv, Bucket::Available),
                usd_to_usdc(legs.amount)?,
            )?
            .transfer(
                (&conv, Bucket::Available),
                (legs.client, Bucket::Available),
                legs.amount,
            )?
            .build()
        }
    }
}

/// Journals to post, in order, when a payment moves `from -> to`. The caller
/// must already have checked the transition with [`PaymentStatus::transition`];
/// transitions that move no money return an empty list.
pub fn journals_for_transition(
    from: PaymentStatus,
    to: PaymentStatus,
    legs: Legs<'_>,
    next_id: &mut impl FnMut() -> JournalId,
) -> Result<Vec<Journal>, LedgerError> {
    use PaymentStatus::*;
    Ok(match (from, to) {
        (Submitting | Unknown, Submitted) => vec![to_in_flight(legs, next_id())?],
        (Submitted, Completed) => vec![settle(legs, next_id())?],
        // Resolved straight from "unknown": both legs in one transaction.
        (Unknown, Completed) => vec![to_in_flight(legs, next_id())?, settle(legs, next_id())?],
        (Submitted, Rejected) => vec![return_from_in_flight(legs, next_id())?],
        (Completed, Returned) => vec![returned_after_settlement(legs, next_id())?],
        (f, Canceled | Blocked | Rejected) if f.holds_funds() => {
            vec![release(legs, next_id(), to.as_str())?]
        }
        _ => Vec::new(),
    })
}

/// Inbound credit from a rail into a client (or suspense) account.
pub fn inbound_credit(
    reserve: &AccountId,
    to: (&AccountId, Bucket),
    amount: Money,
    id: JournalId,
    description: &str,
) -> Result<Journal, LedgerError> {
    JournalBuilder::new(id, description)
        .transfer((reserve, Bucket::Available), to, amount)?
        .build()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn apply(balances: &mut BTreeMap<(AccountId, Bucket, Currency), i64>, j: &Journal) {
        for e in j.entries() {
            *balances
                .entry((e.account.clone(), e.bucket, e.amount.currency()))
                .or_insert(0) += e.amount.minor();
        }
    }

    #[test]
    fn usdc_settlement_balances_in_both_currencies() {
        let p = PaymentId::from_suffix(1);
        let c = AccountId::from_suffix("c");
        let legs = Legs {
            payment: &p,
            client: &c,
            rail: Rail::BaseUsdc,
            amount: Money::new(1050, Currency::Usd),
        };
        let mut n = 0;
        let mut ids = || {
            n += 1;
            JournalId::from_suffix(n)
        };
        let js = journals_for_transition(
            PaymentStatus::Unknown,
            PaymentStatus::Completed,
            legs,
            &mut ids,
        )
        .expect("journals");
        assert_eq!(js.len(), 2);
        let mut b = BTreeMap::new();
        for j in &js {
            apply(&mut b, j);
        }
        // Client held went down by 10.50 USD, treasury down by 10.5 USDC.
        assert_eq!(b[&(c.clone(), Bucket::Held, Currency::Usd)], 1050);
        assert_eq!(
            b[&(accounts::usdc_treasury(), Bucket::Available, Currency::Usdc)],
            -10_500_000
        );
        // In-flight and the conversion position net out in USD.
        assert_eq!(
            b[&(
                accounts::in_flight_base_usdc(),
                Bucket::Available,
                Currency::Usd
            )],
            0
        );
    }
}
