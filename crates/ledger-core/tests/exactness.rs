//! Exactness and conservation, checked over random inputs.
//!
//! Money in Tessera is always an integer number of minor units (cents for
//! USD, base units for USDC), so no amount is ever rounded. These tests check
//! that this holds wherever amounts are combined or converted, and that the
//! posting rules conserve money over every path a payment can take.

use ledger_core::posting::{
    hold, journals_for_transition, split_usdc_units, usd_to_usdc, Legs, USDC_UNITS_PER_CENT,
};
use ledger_core::{
    accounts, AccountId, Bucket, Currency, Journal, JournalId, Money, MoneyError, PaymentId,
    PaymentStatus, Rail,
};
use proptest::prelude::*;
use std::collections::BTreeMap;

type Balances = BTreeMap<(AccountId, Bucket, Currency), i128>;

fn apply(b: &mut Balances, j: &Journal) {
    // Every journal must net to zero in each currency on its own.
    let mut net: BTreeMap<Currency, i128> = BTreeMap::new();
    for e in j.entries() {
        *b.entry((e.account.clone(), e.bucket, e.amount.currency()))
            .or_insert(0) += i128::from(e.amount.minor());
        *net.entry(e.amount.currency()).or_insert(0) += i128::from(e.amount.minor());
    }
    assert!(net.values().all(|v| *v == 0), "unbalanced journal: {j:?}");
}

fn bal(b: &Balances, a: &AccountId, bucket: Bucket, c: Currency) -> i128 {
    b.get(&(a.clone(), bucket, c)).copied().unwrap_or(0)
}

fn rail() -> impl Strategy<Value = Rail> {
    prop_oneof![Just(Rail::Fedwire), Just(Rail::BaseUsdc)]
}

/// Walk a payment through the state machine, choosing among the allowed next
/// states with `choices`, and post every journal the posting rules produce.
/// Returns the final status.
fn walk(
    b: &mut Balances,
    payment: &PaymentId,
    client: &AccountId,
    rail: Rail,
    amount: i64,
    choices: &[usize],
    next_id: &mut impl FnMut() -> JournalId,
) -> PaymentStatus {
    let legs = || Legs {
        payment,
        client,
        rail,
        amount: Money::new(amount, Currency::Usd),
    };
    apply(b, &hold(legs(), next_id()).expect("hold"));
    let mut s = PaymentStatus::Created;
    for c in choices {
        let next: Vec<PaymentStatus> = PaymentStatus::ALL
            .iter()
            .copied()
            .filter(|t| s.can_transition_to(*t))
            .collect();
        if next.is_empty() {
            break;
        }
        let to = next[c % next.len()];
        for j in journals_for_transition(s, to, legs(), next_id).expect("journals") {
            apply(b, &j);
        }
        s = s.transition(to).expect("allowed");
    }
    s
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2_000))]

    /// Dollars to USDC is an exact multiplication: never rounded, and an
    /// overflow is an error rather than a wrapped number.
    #[test]
    fn usd_to_usdc_is_exact(cents in any::<i64>()) {
        let r = usd_to_usdc(Money::new(cents, Currency::Usd));
        match i128::from(cents).checked_mul(i128::from(USDC_UNITS_PER_CENT)).and_then(|u| i64::try_from(u).ok()) {
            Some(expected) => {
                let m = r.expect("in range");
                prop_assert_eq!(m.minor(), expected);
                prop_assert_eq!(m.currency(), Currency::Usdc);
                prop_assert_eq!(m.minor() / USDC_UNITS_PER_CENT, cents);
                prop_assert_eq!(m.minor() % USDC_UNITS_PER_CENT, 0);
            }
            None => prop_assert!(r.is_err()),
        }
    }

    /// A USDC deposit splits into cents and sub-cent dust with nothing lost
    /// or created: cents * 10_000 + dust == units, and 0 <= dust < 10_000.
    #[test]
    fn deposit_split_conserves_units(units in any::<u128>()) {
        match split_usdc_units(units) {
            Some((cents, dust)) => {
                prop_assert!(cents >= 0);
                prop_assert!((0..USDC_UNITS_PER_CENT).contains(&dust));
                prop_assert_eq!(cents as u128 * USDC_UNITS_PER_CENT as u128 + dust as u128, units);
            }
            None => prop_assert!(units / USDC_UNITS_PER_CENT as u128 > i64::MAX as u128),
        }
    }

    /// Adding and subtracting Money matches exact (i128) arithmetic whenever
    /// the result fits, and reports overflow otherwise. Never wraps.
    #[test]
    fn money_arithmetic_is_exact(xs in prop::collection::vec(any::<i64>(), 1..20)) {
        let mut acc = Money::new(0, Currency::Usd);
        let mut exact: i128 = 0;
        for x in xs {
            exact += i128::from(x);
            match acc.checked_add(Money::new(x, Currency::Usd)) {
                Ok(m) => { acc = m; prop_assert_eq!(i128::from(acc.minor()), exact); }
                Err(e) => {
                    prop_assert_eq!(e, MoneyError::Overflow);
                    prop_assert!(exact > i128::from(i64::MAX) || exact < i128::from(i64::MIN));
                    break;
                }
            }
        }
    }

    /// Adding amounts in different currencies is refused, never converted.
    #[test]
    fn currencies_never_mix(a in any::<i64>(), b in any::<i64>()) {
        prop_assert!(Money::new(a, Currency::Usd).checked_add(Money::new(b, Currency::Usdc)).is_err());
        prop_assert!(Money::new(a, Currency::Usdc).checked_sub(Money::new(b, Currency::Usd)).is_err());
    }

    /// One payment, any path through the state machine. At every step all
    /// money is accounted for; at the end the hold is gone, the in-flight
    /// accounts are empty, the conversion account is flat, and the client
    /// has lost exactly the amount if and only if the payment completed.
    #[test]
    fn every_payment_path_conserves_money(
        amount in 1i64..=1_000_000_000_000,
        rail in rail(),
        choices in prop::collection::vec(any::<usize>(), 0..12),
    ) {
        let client = AccountId::from_suffix("client");
        let payment = PaymentId::from_suffix(1);
        let mut n = 0;
        let mut ids = || { n += 1; JournalId::from_suffix(n) };
        let mut b = Balances::new();
        let end = walk(&mut b, &payment, &client, rail, amount, &choices, &mut ids);

        // The whole system nets to zero in each currency.
        for cur in [Currency::Usd, Currency::Usdc] {
            let total: i128 = b.iter().filter(|((_, _, c), _)| *c == cur).map(|(_, v)| *v).sum();
            prop_assert_eq!(total, 0, "{:?} does not net to zero", cur);
        }
        // Client balances are liabilities: an entry of +x reduces them.
        let avail = -bal(&b, &client, Bucket::Available, Currency::Usd);
        let held = -bal(&b, &client, Bucket::Held, Currency::Usd);
        let amount = i128::from(amount);
        let conv = accounts::usdc_conversion();
        let conv_usd = bal(&b, &conv, Bucket::Available, Currency::Usd);
        let conv_usdc = bal(&b, &conv, Bucket::Available, Currency::Usdc);
        prop_assert_eq!(conv_usd * i128::from(USDC_UNITS_PER_CENT) + conv_usdc, 0, "conversion account not flat");

        if end.holds_funds() || end.is_in_flight() {
            // Still in progress: the money is either held or on its way.
            prop_assert_eq!(avail, -amount);
        } else {
            prop_assert_eq!(held, 0, "hold not cleared at {:?}", end);
            for acct in [accounts::in_flight_fedwire(), accounts::in_flight_base_usdc()] {
                for cur in [Currency::Usd, Currency::Usdc] {
                    prop_assert_eq!(bal(&b, &acct, Bucket::Available, cur), 0, "in-flight not empty at {:?}", end);
                }
            }
            let spent = if end == PaymentStatus::Completed { amount } else { 0 };
            prop_assert_eq!(avail, -spent, "client lost the wrong amount at {:?}", end);
        }
    }

    /// Many payments at once, each taking its own path: the totals still
    /// match the sum of the individual outcomes exactly, to the cent.
    #[test]
    fn many_payments_add_up_to_the_cent(
        payments in prop::collection::vec((1i64..=10_000_000_000, rail(), prop::collection::vec(any::<usize>(), 0..12)), 1..40),
    ) {
        let client = AccountId::from_suffix("client");
        let mut n = 0;
        let mut ids = || { n += 1; JournalId::from_suffix(n) };
        let mut b = Balances::new();
        let mut expected_spent: i128 = 0;
        let mut expected_tied_up: i128 = 0;
        for (i, (amount, rail, choices)) in payments.iter().enumerate() {
            let p = PaymentId::from_suffix(i as u128 + 1);
            let end = walk(&mut b, &p, &client, *rail, *amount, choices, &mut ids);
            if end == PaymentStatus::Completed {
                expected_spent += i128::from(*amount);
            } else if end.holds_funds() || end.is_in_flight() {
                expected_tied_up += i128::from(*amount);
            }
        }
        let avail = -bal(&b, &client, Bucket::Available, Currency::Usd);
        prop_assert_eq!(avail, -(expected_spent + expected_tied_up));
        for cur in [Currency::Usd, Currency::Usdc] {
            let total: i128 = b.iter().filter(|((_, _, c), _)| *c == cur).map(|(_, v)| *v).sum();
            prop_assert_eq!(total, 0);
        }
        // USDC left the treasury in exact multiples of 10_000 units per cent.
        let treasury = bal(&b, &accounts::usdc_treasury(), Bucket::Available, Currency::Usdc);
        prop_assert_eq!(treasury % i128::from(USDC_UNITS_PER_CENT), 0);
    }
}
