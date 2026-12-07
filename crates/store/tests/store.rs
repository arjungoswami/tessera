//! Store behaviour against a real Postgres.

mod common;

use common::{assert_healthy, client, fresh_store, fund};
use ledger_core::{PaymentId, PaymentStatus, Rail};
use rails::Beneficiary;
use serde_json::json;
use std::collections::BTreeSet;
use store::idempotency::IdemRequest;
use store::inbound::InboundWire;
use store::model::NewPayment;
use store::payments::Patch;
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
        counterparty_id: None,
        description: None,
        metadata: json!({}),
    }
}

fn idem<'a>(key: &'a str, hash: &'a str) -> IdemRequest<'a> {
    IdemRequest {
        scope: "test-client",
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
    let canceled = s.cancel(&c.id, &p, None).await.expect("cancel");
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
        s.cancel(&c.id, &q, None).await,
        Err(StoreError::Transition(_))
    ));
    // Another client cannot see or cancel it.
    let (_, other) = client(&s, "Other").await;
    assert!(matches!(
        s.cancel(&other.id, &q, None).await,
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
    s.release_inbound(&held.id, "reviewer@ops", i64::MAX)
        .await
        .expect("release");
    s.assign_inbound(&sus.id, &c.id, "ops", i64::MAX)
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

// ------------------------------------------------------------ added controls

async fn to_status(s: &store::Store, id: &PaymentId, path: &[PaymentStatus]) {
    for to in path {
        s.transition(id, *to, "test", None, &Patch::default())
            .await
            .expect("transition");
    }
}

#[tokio::test]
async fn duplicate_waits_briefly_then_gets_in_progress() {
    let Some(s) = fresh_store().await else { return };
    let (nc, c) = client(&s, "Acme").await;
    fund(&s, &nc.account_number, 10_000).await;
    // Hold the key open in an uncommitted transaction, as a slow original would.
    let held = s.idem_begin(idem("slow", "h")).await.expect("begin");
    let store::idempotency::IdemStart::Fresh(tx) = held else {
        panic!("fresh")
    };
    let started = std::time::Instant::now();
    let dup = s.create_payment(&c, idem("slow", "h"), &wire(100)).await;
    assert!(
        matches!(dup, Err(StoreError::IdempotencyInProgress)),
        "{dup:?}"
    );
    assert!(started.elapsed() < std::time::Duration::from_secs(10));
    drop(tx); // the original rolls back: the key is free again
    assert_eq!(
        s.create_payment(&c, idem("slow", "h"), &wire(100))
            .await
            .expect("retry")
            .status,
        202
    );
}

#[tokio::test]
async fn if_match_and_idempotent_cancel() {
    let Some(s) = fresh_store().await else { return };
    let (nc, c) = client(&s, "Acme").await;
    fund(&s, &nc.account_number, 10_000).await;
    let p = pid(&s
        .create_payment(&c, idem("a", "h"), &wire(1_000))
        .await
        .expect("create")
        .body);
    let v = s
        .payment(Some(&c.id), &p, false)
        .await
        .expect("get")
        .version;
    assert!(matches!(
        s.cancel(&c.id, &p, Some(v + 5)).await,
        Err(StoreError::PreconditionFailed { current }) if current == v
    ));
    let canceled = s.cancel(&c.id, &p, Some(v)).await.expect("cancel");
    assert_eq!(canceled.status, PaymentStatus::Canceled);
    assert!(canceled.version > v);
    // A retried cancel returns the same canceled payment, and money moved once.
    assert_eq!(
        s.cancel(&c.id, &p, None).await.expect("again").status,
        PaymentStatus::Canceled
    );
    assert_eq!(
        s.balance(&c.id).await.expect("b").available[0].amount,
        10_000
    );
    assert_healthy(&s).await;
}

#[tokio::test]
async fn large_approvals_need_two_different_reviewers() {
    use store::payments::{Review, ReviewDecision};
    let Some(s) = fresh_store().await else { return };
    let (nc, c) = client(&s, "Acme").await;
    fund(&s, &nc.account_number, 10_000_000).await;
    let p = pid(&s
        .create_payment(&c, idem("big", "h"), &wire(6_000_000))
        .await
        .expect("create")
        .body);
    to_status(
        &s,
        &p,
        &[PaymentStatus::Screening, PaymentStatus::ManualReview],
    )
    .await;
    let review = |who: &'static str| Review {
        decision: ReviewDecision::Approve,
        reviewer: who,
        note: None,
        dual_control_threshold: 5_000_000,
        approved_value_date: None,
        if_version: None,
    };
    let first = s.review(&p, &review("alice")).await.expect("alice");
    assert_eq!(first.status, PaymentStatus::ManualReview);
    assert_eq!(first.approvals.as_ref().map(Vec::len), Some(1));
    // The same reviewer approving again does not count twice.
    let again = s.review(&p, &review("alice")).await.expect("alice again");
    assert_eq!(
        (again.status, again.approvals.as_ref().map(Vec::len)),
        (PaymentStatus::ManualReview, Some(1))
    );
    let second = s.review(&p, &review("bob")).await.expect("bob");
    assert_eq!(second.status, PaymentStatus::Approved);
    // A retried approval is not an error; blocking after approval is.
    assert_eq!(
        s.review(&p, &review("bob")).await.expect("retry").status,
        PaymentStatus::Approved
    );
    let block = Review {
        decision: ReviewDecision::Block,
        ..review("carol")
    };
    assert!(s.review(&p, &block).await.is_err());
    assert_healthy(&s).await;
}

#[tokio::test]
async fn inbound_returns_keep_the_books_balanced() {
    let Some(s) = fresh_store().await else { return };
    let (nc, c) = client(&s, "Acme").await;
    let w = |imad: &str, acct: &str| InboundWire {
        imad: imad.into(),
        amount: 4_000,
        beneficiary_account_number: acct.into(),
        beneficiary_name: "Acme".into(),
        originator_name: "Sender".into(),
        raw: json!({}),
    };
    let (held, _) = s
        .receive_inbound_wire(&w("H1", &nc.account_number), Some("hit".into()))
        .await
        .expect("held");
    let (sus, _) = s
        .receive_inbound_wire(&w("S1", "0000000001"), None)
        .await
        .expect("suspense");
    for id in [&held.id, &sus.id] {
        let r = s
            .request_return(id, "ops", "unknown beneficiary")
            .await
            .expect("return");
        assert_eq!(r.status, "returning");
        assert_eq!(
            s.request_return(id, "ops", "again")
                .await
                .expect("idempotent")
                .status,
            "returning"
        );
        assert_healthy(&s).await; // money still where it was until the Fed settles
    }
    let done = s
        .complete_return(&held.id, "IMAD-RET-1")
        .await
        .expect("complete");
    assert_eq!(
        (done.status.as_str(), done.return_reference.as_deref()),
        ("returned", Some("IMAD-RET-1"))
    );
    let back = s.abort_return(&sus.id, "refused").await.expect("abort");
    assert_eq!(back.status, "suspense");
    assert_eq!(s.balance(&c.id).await.expect("b").held[0].amount, 0);
    assert_healthy(&s).await;
}

#[tokio::test]
async fn settled_wire_returned_later() {
    let Some(s) = fresh_store().await else { return };
    let (nc, c) = client(&s, "Acme").await;
    fund(&s, &nc.account_number, 50_000).await;
    let body = s
        .create_payment(&c, idem("a", "h"), &wire(20_000))
        .await
        .expect("create")
        .body;
    let p = pid(&body);
    to_status(
        &s,
        &p,
        &[
            PaymentStatus::Screening,
            PaymentStatus::Approved,
            PaymentStatus::Submitting,
            PaymentStatus::Submitted,
            PaymentStatus::Completed,
        ],
    )
    .await;
    let msg = rails::message_id_for(&p);
    assert!(
        s.payment_returned(&msg, "RET1", 19_000, "AC04")
            .await
            .is_err(),
        "partial"
    );
    let (ret, dup) = s
        .payment_returned(&msg, "RET1", 20_000, "AC04: account closed")
        .await
        .expect("return");
    assert_eq!((ret.status, dup), (PaymentStatus::Returned, false));
    let (_, dup) = s
        .payment_returned(&msg, "RET1", 20_000, "AC04")
        .await
        .expect("redelivery");
    assert!(dup);
    assert_eq!(
        s.balance(&c.id).await.expect("b").available[0].amount,
        50_000
    );
    assert_healthy(&s).await;
}

#[tokio::test]
async fn frozen_accounts_hold_inbound_funds() {
    let Some(s) = fresh_store().await else { return };
    let (nc, c) = client(&s, "Acme").await;
    let frozen = s
        .set_frozen(&c.id, true, "investigation", "compliance@ops")
        .await
        .expect("freeze");
    assert!(frozen.frozen);
    let (rec, _) = s
        .receive_inbound_wire(
            &InboundWire {
                imad: "F1".into(),
                amount: 2_000,
                beneficiary_account_number: nc.account_number.clone(),
                beneficiary_name: "Acme".into(),
                originator_name: "Sender".into(),
                raw: json!({}),
            },
            None,
        )
        .await
        .expect("inbound");
    assert_eq!(rec.status, "held_for_review");
    assert_eq!(s.balance(&c.id).await.expect("b").held[0].amount, 2_000);
    assert!(
        !s.set_frozen(&c.id, false, "", "compliance@ops")
            .await
            .expect("unfreeze")
            .frozen
    );
    assert_healthy(&s).await;
}

#[tokio::test]
async fn counterparties_dedupe_and_gate_payments() {
    let Some(s) = fresh_store().await else { return };
    let (nc, c) = client(&s, "Acme").await;
    fund(&s, &nc.account_number, 50_000).await;
    let b = Beneficiary::BankAccount {
        name: "Supplier".into(),
        routing_number: "026009593".into(),
        account_number: "777".into(),
    };
    let scope = c.id.to_string();
    let ik = |k: &'static str| IdemRequest {
        scope: &scope,
        key: k,
        method: "POST",
        path: "/v1/counterparties",
        hash: k,
    };
    let first = s
        .create_counterparty(&c.id, ik("k1"), &b, &json!({}), None)
        .await
        .expect("create");
    assert_eq!(first.status, 201);
    let same = s
        .create_counterparty(&c.id, ik("k2"), &b, &json!({}), None)
        .await
        .expect("same address");
    assert_eq!((same.status, &same.body["id"]), (200, &first.body["id"]));
    let cp = first.body["id"].as_str().expect("id").to_owned();

    let mut req = wire(1_000);
    req.counterparty_id = Some(cp.clone());
    assert_eq!(
        s.create_payment(&c, idem("p1", "h"), &req)
            .await
            .expect("pay")
            .status,
        202
    );
    s.decide_counterparty(&cp, "block", "reviewer-1")
        .await
        .expect("block");
    let declined = s
        .create_payment(&c, idem("p2", "h"), &req)
        .await
        .expect("decline");
    assert_eq!(
        (declined.status, declined.body["error"]["code"].as_str()),
        (409, Some("counterparty_not_payable"))
    );
    // Typing the blocked destination inline does not get around the block.
    let inline = s
        .create_payment(
            &c,
            idem("p3", "h"),
            &NewPayment {
                counterparty_id: None,
                beneficiary: b.clone(),
                ..req.clone()
            },
        )
        .await
        .expect("inline");
    assert_eq!(inline.status, 409);
    // A screening hit starts in review and cannot be paid until activated.
    let flagged = Beneficiary::BankAccount {
        name: "Supplier".into(),
        routing_number: "026009593".into(),
        account_number: "888".into(),
    };
    let pending = s
        .create_counterparty(&c.id, ik("k3"), &flagged, &json!({}), Some("hit".into()))
        .await
        .expect("flagged");
    assert_eq!(pending.body["status"], "pending_review");
    assert_healthy(&s).await;
}

#[tokio::test]
async fn pagination_is_stable_while_items_are_added() {
    use store::model::Direction;
    let Some(s) = fresh_store().await else { return };
    let (nc, c) = client(&s, "Acme").await;
    fund(&s, &nc.account_number, 100_000_000).await;
    let mut created = Vec::new();
    for i in 0..250 {
        created.push(pid(&s
            .create_payment(&c, idem(&format!("k{i}"), "h"), &wire(100))
            .await
            .expect("create")
            .body));
    }
    // Page through, newest first, while new payments keep arriving.
    let mut seen = Vec::new();
    let mut cursor: Option<PaymentId> = None;
    let mut extra = 0;
    loop {
        let page = s
            .list_payments(
                &c.id,
                37,
                cursor.as_ref().map(|p| (Direction::Older, p)),
                None,
            )
            .await
            .expect("page");
        seen.extend(page.data.iter().map(|p| p.id.clone()));
        s.create_payment(&c, idem(&format!("late{extra}"), "h"), &wire(100))
            .await
            .expect("late");
        extra += 1;
        if !page.has_more {
            break;
        }
        cursor = page.data.last().map(|p| p.id.clone());
    }
    let unique: BTreeSet<_> = seen.iter().cloned().collect();
    assert_eq!(unique.len(), seen.len(), "an item appeared twice");
    assert_eq!(
        seen.len(),
        250,
        "every original item exactly once, none of the late ones"
    );
    let mut expected = created.clone();
    expected.reverse();
    assert_eq!(seen, expected, "newest first, in creation order");
    // Paging backwards from the oldest item returns the next-newer ones, newest first.
    let back = s
        .list_payments(&c.id, 5, Some((Direction::Newer, &created[0])), None)
        .await
        .expect("back");
    let ids: Vec<_> = back.data.iter().map(|p| p.id.clone()).collect();
    let mut want: Vec<_> = created[1..6].to_vec();
    want.reverse();
    assert_eq!(ids, want);
    assert!(back.has_more);
}

#[tokio::test]
async fn usdc_deposits_credit_once_per_block_range() {
    use store::inbound::UsdcDeposit;
    let Some(s) = fresh_store().await else { return };
    let (_, c) = client(&s, "Acme").await;
    s.add_deposit_addresses(&["0x00000000000000000000000000000000000000d1".into()])
        .await
        .expect("pool");
    let addr = s.deposit_address(&c.id).await.expect("assign");
    assert_eq!(
        s.deposit_address(&c.id).await.expect("same"),
        addr,
        "one address per client"
    );
    let dep = |ordinal: u32, units: u128| UsdcDeposit {
        tx_hash: "0xabc".into(),
        ordinal,
        block: 10,
        from: "0x00000000000000000000000000000000000000f1".into(),
        to: addr.clone(),
        units,
    };
    assert_eq!(s.seed_chain_cursor("scan", 0).await.expect("seed"), 0);
    // 12.345678 USDC: $12.34 to the client, 0.005678 USDC of dust to fees.
    let credited = s
        .record_usdc_deposits(
            "scan",
            0,
            11,
            &[
                (dep(0, 12_345_678), None),
                (dep(1, 5_000_000), Some("hit".into())),
            ],
        )
        .await
        .expect("record");
    assert_eq!(credited.len(), 2);
    let bal = s.balance(&c.id).await.expect("b");
    assert_eq!((bal.available[0].amount, bal.held[0].amount), (1_234, 500));
    // A stale cursor is refused, so a range is never applied twice.
    assert!(s
        .record_usdc_deposits("scan", 0, 11, &[(dep(0, 12_345_678), None)])
        .await
        .is_err());
    // Re-reading overlapping blocks with the current cursor credits nothing
    // already seen, including sub-cent dust; a genuinely new deposit is credited.
    let dust_only = dep(2, 1_234);
    let again = s
        .record_usdc_deposits(
            "scan",
            11,
            15,
            &[
                (dep(0, 12_345_678), None),
                (dust_only.clone(), None),
                (dep(3, 10_000), None),
            ],
        )
        .await
        .expect("overlap");
    assert_eq!(
        again.len(),
        1,
        "only the new one-cent deposit creates a transfer"
    );
    s.record_usdc_deposits("scan", 15, 16, &[(dust_only, None)])
        .await
        .expect("dust again");
    assert_eq!(s.chain_cursor("scan").await.expect("cursor"), Some(16));
    assert_eq!(
        s.balance(&c.id).await.expect("b").available[0].amount,
        1_235
    );
    let dust_journals: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM ledger_entries WHERE account_id = 'acct_fees' AND amount < 0 AND currency = 'USDC'",
    )
    .fetch_one(s.pool())
    .await
    .expect("count");
    assert_eq!(
        dust_journals, 2,
        "one dust entry per distinct deposit with dust"
    );
    // A deposit to an address that belongs to no client goes to suspense.
    let stranger = UsdcDeposit {
        to: "0x00000000000000000000000000000000000000d9".into(),
        ..dep(9, 20_000)
    };
    let sus = s
        .record_usdc_deposits("scan", 16, 17, &[(stranger, None)])
        .await
        .expect("suspense");
    assert_eq!(sus[0].status, "suspense");
    assert_healthy(&s).await;
}

#[tokio::test]
async fn chain_journal_round_trips() {
    use rails::chain::{ChainTx, TxJournal};
    let Some(s) = fresh_store().await else { return };
    let tx = |hash: &str, fee: u128| ChainTx {
        message_id: "msg_pay_1".into(),
        wallet: "0xabc".into(),
        nonce: 7,
        tx_hash: hash.into(),
        max_fee_per_gas: fee,
        max_priority_fee_per_gas: fee / 10,
    };
    assert_eq!(s.latest("msg_pay_1").await.expect("none"), None);
    s.record(&tx("0x01", 100)).await.expect("record");
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    s.record(&tx("0x02", u128::MAX))
        .await
        .expect("record replacement");
    assert_eq!(
        s.latest("msg_pay_1").await.expect("latest"),
        Some(tx("0x02", u128::MAX))
    );
}

/// Dual control counts only approvals for the same decision. Two reviewers
/// assigning a large suspense wire to a frozen client must not also count as
/// approvals to release it: releasing still needs two people.
#[tokio::test]
async fn approvals_for_one_decision_do_not_count_for_another() {
    let Some(s) = fresh_store().await else { return };
    let (_nc, c) = client(&s, "Frozen Co").await;
    s.set_frozen(&c.id, true, "investigation", "compliance@ops")
        .await
        .expect("freeze");
    let (sus, _) = s
        .receive_inbound_wire(
            &InboundWire {
                imad: "BIG-1".into(),
                amount: 900_000,
                beneficiary_account_number: "0000000001".into(),
                beneficiary_name: "Frozen Co".into(),
                originator_name: "Sender".into(),
                raw: json!({}),
            },
            None,
        )
        .await
        .expect("suspense");
    assert_eq!(sus.status, "suspense");
    let threshold = 500_000;
    let a = s
        .assign_inbound(&sus.id, &c.id, "alice", threshold)
        .await
        .expect("a");
    assert_eq!(a.status, "suspense", "one assignment is not enough");
    let b = s
        .assign_inbound(&sus.id, &c.id, "bob", threshold)
        .await
        .expect("b");
    assert_eq!(b.status, "held_for_review", "frozen client: funds are held");

    let r1 = s
        .release_inbound(&sus.id, "carol", threshold)
        .await
        .expect("r1");
    assert_eq!(
        r1.status, "held_for_review",
        "assign approvals must not count toward release"
    );
    let again = s
        .release_inbound(&sus.id, "carol", threshold)
        .await
        .expect("again");
    assert_eq!(
        again.status, "held_for_review",
        "the same reviewer twice is still one"
    );
    let r2 = s
        .release_inbound(&sus.id, "alice", threshold)
        .await
        .expect("r2");
    assert_eq!(r2.status, "released");
    assert_healthy(&s).await;

    // Freezing an already frozen account records nothing new.
    let before: i64 = sqlx::query_scalar("SELECT count(*) FROM account_actions")
        .fetch_one(s.pool())
        .await
        .expect("count");
    s.set_frozen(&c.id, true, "again", "compliance@ops")
        .await
        .expect("refreeze");
    let after: i64 = sqlx::query_scalar("SELECT count(*) FROM account_actions")
        .fetch_one(s.pool())
        .await
        .expect("count");
    assert_eq!(before, after);
}
