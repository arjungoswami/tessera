//! Store behaviour against a real Postgres.

mod common;

use common::{assert_healthy, client, fresh_store, fund};
use ledger_core::{PaymentId, PaymentStatus, Rail};
use rails::Beneficiary;
use serde_json::json;
use std::collections::BTreeSet;
use store::inbound::InboundWire;
use store::model::NewPayment;
use store::payments::{IdemRequest, Patch};
use store::StoreError;

fn wire(amount: i64) -> NewPayment {
    NewPayment {
        amount,
        rail: Rail::Fedwire,
        beneficiary: Beneficiary::BankAccount {
            name: "Beneficiary Corp".into(),
            routing_number: "026009593".into(),
            account_number: "123456789".into(),
        },
        description: None,
        metadata: json!({}),
    }
}

fn idem<'a>(key: &'a str, hash: &'a str) -> IdemRequest<'a> {
    IdemRequest {
        key,
        method: "POST",
        path: "/v1/payments",
        hash,
    }
}

fn pid(body: &serde_json::Value) -> PaymentId {
    PaymentId::parse(body["id"].as_str().expect("id")).expect("payment id")
}

#[tokio::test]
async fn idempotent_create_replays_and_detects_mismatch() {
    let Some(s) = fresh_store().await else { return };
    let (nc, c) = client(&s, "Acme").await;
    fund(&s, &nc.account_number, 100_000).await;

    let first = s
        .create_payment(&c, idem("k1", "h1"), &wire(25_000))
        .await
        .expect("create");
    assert_eq!(first.status, 202);
    assert!(!first.replayed);

    let again = s
        .create_payment(&c, idem("k1", "h1"), &wire(25_000))
        .await
        .expect("replay");
    assert!(again.replayed);
    assert_eq!(
        again.body, first.body,
        "replay returns the identical object"
    );

    let mismatch = s.create_payment(&c, idem("k1", "h2"), &wire(30_000)).await;
    assert!(matches!(mismatch, Err(StoreError::IdempotencyMismatch)));

    let bal = s.balance(&c.id).await.expect("balance");
    assert_eq!(bal.available[0].amount, 75_000);
    assert_eq!(bal.held[0].amount, 25_000);
    assert_healthy(&s).await;
}

#[tokio::test]
async fn insufficient_funds_is_a_stored_decline() {
    let Some(s) = fresh_store().await else { return };
    let (nc, c) = client(&s, "Acme").await;
    fund(&s, &nc.account_number, 1_000).await;
    let r = s
        .create_payment(&c, idem("k", "h"), &wire(1_050))
        .await
        .expect("create");
    assert_eq!(r.status, 402);
    assert_eq!(r.body["error"]["code"], "balance_insufficient");
    // A retry gets the same decline, even though nothing about the request changed.
    let again = s
        .create_payment(&c, idem("k", "h"), &wire(1_050))
        .await
        .expect("replay");
    assert_eq!((again.status, again.replayed), (402, true));
    assert_healthy(&s).await;
}

#[tokio::test]
async fn concurrent_payments_never_overdraw() {
    let Some(s) = fresh_store().await else { return };
    let (nc, c) = client(&s, "Acme").await;
    fund(&s, &nc.account_number, 100_000).await; // $1,000.00

    // 50 parallel $30 payments: exactly 33 fit.
    let mut tasks = Vec::new();
    for i in 0..50 {
        let (s, c) = (s.clone(), c.clone());
        tasks.push(tokio::spawn(async move {
            let key = format!("k{i}");
            s.create_payment(&c, idem(&key, "h"), &wire(3_000))
                .await
                .map(|r| r.status)
        }));
    }
    let mut accepted = 0;
    for t in tasks {
        match t.await.expect("join").expect("create") {
            202 => accepted += 1,
            402 => {}
            other => panic!("unexpected status {other}"),
        }
    }
    assert_eq!(accepted, 33);
    let bal = s.balance(&c.id).await.expect("balance");
    assert_eq!(bal.available[0].amount, 1_000);
    assert_healthy(&s).await;
}

#[tokio::test]
async fn concurrent_retries_with_one_key_create_one_payment() {
    let Some(s) = fresh_store().await else { return };
    let (nc, c) = client(&s, "Acme").await;
    fund(&s, &nc.account_number, 100_000).await;
    let mut tasks = Vec::new();
    for _ in 0..20 {
        let (s, c) = (s.clone(), c.clone());
        tasks.push(tokio::spawn(async move {
            s.create_payment(&c, idem("same", "h"), &wire(10_000)).await
        }));
    }
    let mut ids = BTreeSet::new();
    for t in tasks {
        match t.await.expect("join") {
            Ok(r) => {
                ids.insert(r.body["id"].as_str().expect("id").to_owned());
            }
            // A duplicate that arrives while the first is mid-flight may be told to retry.
            Err(StoreError::IdempotencyInProgress) => {}
            Err(e) => panic!("{e}"),
        }
    }
    assert_eq!(ids.len(), 1, "{ids:?}");
    assert_eq!(s.balance(&c.id).await.expect("bal").held[0].amount, 10_000);
    assert_healthy(&s).await;
}

#[tokio::test]
async fn ledger_is_append_only_and_balanced_at_commit() {
    let Some(s) = fresh_store().await else { return };
    let (nc, c) = client(&s, "Acme").await;
    fund(&s, &nc.account_number, 5_000).await;
    // A payment, so that payment_events has rows for the trigger to guard.
    s.create_payment(&c, idem("k", "h"), &wire(1_000))
        .await
        .expect("create");
    let pool = s.pool();
    for sql in [
        "UPDATE ledger_entries SET amount = amount + 1",
        "DELETE FROM ledger_entries",
        "DELETE FROM journals",
        "TRUNCATE ledger_entries CASCADE",
        "UPDATE payment_events SET actor = 'x'",
    ] {
        let err = sqlx::query(sql).execute(pool).await;
        assert!(err.is_err(), "{sql} should be refused");
    }
    // An unbalanced journal written behind the builder's back fails at commit.
    let mut tx = pool.begin().await.expect("tx");
    sqlx::query("INSERT INTO journals (id, description) VALUES ('jrnl_bad', 'bad')")
        .execute(&mut *tx)
        .await
        .expect("journal");
    sqlx::query(
        "INSERT INTO ledger_entries (journal_id, account_id, bucket, currency, amount)
         VALUES ('jrnl_bad', 'acct_fed_master', 'available', 'USD', 100)",
    )
    .execute(&mut *tx)
    .await
    .expect("entry");
    assert!(tx.commit().await.is_err(), "unbalanced journal committed");
    assert_healthy(&s).await;
}

#[tokio::test]
async fn transitions_move_money_through_clearing() {
    let Some(s) = fresh_store().await else { return };
    let (nc, c) = client(&s, "Acme").await;
    fund(&s, &nc.account_number, 50_000).await;
    let p = pid(&s
        .create_payment(&c, idem("a", "h"), &wire(20_000))
        .await
        .expect("create")
        .body);
    let q = pid(&s
        .create_payment(&c, idem("b", "h"), &wire(10_000))
        .await
        .expect("create")
        .body);
    let none = Patch::default();
    for id in [&p, &q] {
        for to in [
            PaymentStatus::Screening,
            PaymentStatus::Approved,
            PaymentStatus::Submitting,
        ] {
            s.transition(id, to, "test", None, &none)
                .await
                .expect("transition");
        }
        s.transition(id, PaymentStatus::Submitted, "test", None, &none)
            .await
            .expect("submitted");
        assert_healthy(&s).await;
    }
    // In flight: not the client's to spend, not yet out of reserves.
    let bal = s.balance(&c.id).await.expect("balance");
    assert_eq!((bal.available[0].amount, bal.held[0].amount), (20_000, 0));

    s.transition(&p, PaymentStatus::Completed, "test", None, &none)
        .await
        .expect("complete");
    s.transition(&q, PaymentStatus::Rejected, "test", None, &none)
        .await
        .expect("return");
    let bal = s.balance(&c.id).await.expect("balance");
    assert_eq!(
        bal.available[0].amount, 30_000,
        "rejected wire returned to the client"
    );
    // Terminal states are final.
    assert!(s
        .transition(&p, PaymentStatus::Rejected, "test", None, &none)
        .await
        .is_err());
    assert_healthy(&s).await;

    let fed = store::ledger::raw_balance(
        &s,
        &ledger_core::accounts::fed_master(),
        ledger_core::Bucket::Available,
        ledger_core::Currency::Usd,
    )
    .await
    .expect("fed");
    assert_eq!(
        fed,
        50_000 - 20_000,
        "reserves: funding in, completed wire out"
    );
}

#[tokio::test]
async fn cancel_only_before_submission() {
    let Some(s) = fresh_store().await else { return };
    let (nc, c) = client(&s, "Acme").await;
    fund(&s, &nc.account_number, 50_000).await;
    let p = pid(&s
        .create_payment(&c, idem("a", "h"), &wire(20_000))
        .await
        .expect("create")
        .body);
    let canceled = s.cancel(&c.id, &p).await.expect("cancel");
    assert_eq!(canceled.status, PaymentStatus::Canceled);
    assert_eq!(
        s.balance(&c.id).await.expect("b").available[0].amount,
        50_000
    );

    let q = pid(&s
        .create_payment(&c, idem("b", "h"), &wire(20_000))
        .await
        .expect("create")
        .body);
    for to in [
        PaymentStatus::Screening,
        PaymentStatus::Approved,
        PaymentStatus::Submitting,
    ] {
        s.transition(&q, to, "test", None, &Patch::default())
            .await
            .expect("t");
    }
    assert!(matches!(
        s.cancel(&c.id, &q).await,
        Err(StoreError::Transition(_))
    ));
    // Another client cannot see or cancel it.
    let (_, other) = client(&s, "Other").await;
    assert!(matches!(
        s.cancel(&other.id, &q).await,
        Err(StoreError::NotFound)
    ));
    assert_healthy(&s).await;
}

#[tokio::test]
async fn inbound_wires_match_screen_and_dedupe() {
    let Some(s) = fresh_store().await else { return };
    let (nc, c) = client(&s, "Acme").await;
    let w = |imad: &str, acct: &str| InboundWire {
        imad: imad.into(),
        amount: 7_500,
        beneficiary_account_number: acct.into(),
        beneficiary_name: "Acme".into(),
        originator_name: "Sender".into(),
        raw: json!({}),
    };
    let (a, dup) = s
        .receive_inbound_wire(&w("I1", &nc.account_number), None)
        .await
        .expect("in");
    assert_eq!((a.status.as_str(), dup), ("credited", false));
    let (_, dup) = s
        .receive_inbound_wire(&w("I1", &nc.account_number), None)
        .await
        .expect("again");
    assert!(dup, "same IMAD twice credits once");

    let (held, _) = s
        .receive_inbound_wire(&w("I2", &nc.account_number), Some("potential match".into()))
        .await
        .expect("held");
    assert_eq!(held.status, "held_for_review");
    let (sus, _) = s
        .receive_inbound_wire(&w("I3", "9999999999"), None)
        .await
        .expect("suspense");
    assert_eq!(sus.status, "suspense");
    assert_healthy(&s).await;

    let bal = s.balance(&c.id).await.expect("b");
    assert_eq!(
        (bal.available[0].amount, bal.held[0].amount),
        (7_500, 7_500)
    );
    s.release_inbound(&held.id, "reviewer@ops")
        .await
        .expect("release");
    s.assign_inbound(&sus.id, &c.id, "ops")
        .await
        .expect("assign");
    let bal = s.balance(&c.id).await.expect("b");
    assert_eq!((bal.available[0].amount, bal.held[0].amount), (22_500, 0));
    assert_healthy(&s).await;
}

#[tokio::test]
async fn leases_hand_each_payment_to_one_worker() {
    let Some(s) = fresh_store().await else { return };
    let (nc, c) = client(&s, "Acme").await;
    fund(&s, &nc.account_number, 1_000_000).await;
    for i in 0..40 {
        s.create_payment(&c, idem(&format!("k{i}"), "h"), &wire(100))
            .await
            .expect("create");
    }
    let mut tasks = Vec::new();
    for _ in 0..8 {
        let s = s.clone();
        tasks.push(tokio::spawn(async move {
            s.lease(
                &[PaymentStatus::Created],
                10,
                std::time::Duration::from_secs(60),
                std::time::Duration::ZERO,
            )
            .await
            .expect("lease")
            .into_iter()
            .map(|p| p.id)
            .collect::<Vec<_>>()
        }));
    }
    let mut seen = BTreeSet::new();
    for t in tasks {
        for id in t.await.expect("join") {
            assert!(seen.insert(id.clone()), "{id} leased twice");
        }
    }
    assert_eq!(seen.len(), 40);
}
