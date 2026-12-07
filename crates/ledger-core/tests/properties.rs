//! Property-based tests: random inputs, invariants must always hold.

use ledger_core::{
    AccountId, Bucket, Currency, JournalBuilder, JournalId, LedgerError, Money, PaymentStatus,
};
use proptest::prelude::*;

fn currency() -> impl Strategy<Value = Currency> {
    prop_oneof![Just(Currency::Usd), Just(Currency::Usdc)]
}

proptest! {
    /// A journal builds if and only if every currency nets to zero
    /// (and it has >= 2 non-zero entries).
    #[test]
    fn journal_builds_iff_balanced(entries in prop::collection::vec((0u8..4, currency(), -1_000_000i64..1_000_000), 0..8)) {
        let mut b = JournalBuilder::new(JournalId::from_suffix(1), "prop");
        for (acct, cur, amt) in &entries {
            b = b.debit(&AccountId::from_suffix(acct), Bucket::Available, Money::new(*amt, *cur));
        }
        let res = b.build();
        let usd: i64 = entries.iter().filter(|e| e.1 == Currency::Usd).map(|e| e.2).sum();
        let usdc: i64 = entries.iter().filter(|e| e.1 == Currency::Usdc).map(|e| e.2).sum();
        let has_zero = entries.iter().any(|e| e.2 == 0);
        let ok = entries.len() >= 2 && !has_zero && usd == 0 && usdc == 0;
        prop_assert_eq!(res.is_ok(), ok, "entries={:?} res={:?}", entries, res.err());
    }

    /// transfer() always produces a balanced journal for any positive amount.
    #[test]
    fn transfer_always_balances(amt in 1i64..i64::MAX, cur in currency()) {
        let a = AccountId::from_suffix("a");
        let b = AccountId::from_suffix("b");
        let j = JournalBuilder::new(JournalId::from_suffix(1), "t")
            .transfer((&a, Bucket::Available), (&b, Bucket::Held), Money::new(amt, cur))
            .and_then(JournalBuilder::build);
        prop_assert!(j.is_ok());
    }

    /// Checked arithmetic never panics and never silently wraps.
    #[test]
    fn money_add_is_checked(x in any::<i64>(), y in any::<i64>()) {
        let r = Money::new(x, Currency::Usd).checked_add(Money::new(y, Currency::Usd));
        match x.checked_add(y) {
            Some(s) => prop_assert_eq!(r.map(Money::minor), Ok(s)),
            None => prop_assert!(r.is_err()),
        }
    }

    /// Random walks through the state machine never leave a terminal state
    /// and never go from Unknown back to Submitting (no blind resend).
    #[test]
    fn state_machine_walks(steps in prop::collection::vec(0usize..11, 0..30)) {
        use PaymentStatus::*;
        let all = [Created, Screening, ManualReview, Blocked, Approved, Canceled, Submitting, Submitted, Unknown, Completed, Rejected];
        let mut s = Created;
        for i in steps {
            let to = all[i];
            match s.transition(to) {
                Ok(next) => {
                    prop_assert!(!s.is_terminal());
                    prop_assert!(!(s == Unknown && next == Submitting));
                    s = next;
                }
                Err(e) => prop_assert_eq!(e.from, s),
            }
        }
    }
}

#[test]
fn unbalanced_error_reports_offset() {
    let a = AccountId::from_suffix("a");
    let r = JournalBuilder::new(JournalId::from_suffix(1), "x")
        .debit(&a, Bucket::Available, Money::new(5, Currency::Usd))
        .debit(&a, Bucket::Held, Money::new(-3, Currency::Usd))
        .build();
    assert_eq!(r, Err(LedgerError::Unbalanced(Currency::Usd, 2)));
}
