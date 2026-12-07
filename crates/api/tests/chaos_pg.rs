//! Chaos test of the real service code against Postgres.
//!
//! The deterministic harness in `crates/sim` checks the accounting rules in
//! memory. This test runs the *service*: the Postgres store, the real
//! worker passes (screening, submission, recovery) running as several
//! concurrent "instances", clients creating payments concurrently and
//! retrying with the same idempotency keys, inbound deposits arriving
//! throughout, and a rail that refuses requests, loses responses and
//! rejects wires. On top, the submitter "crashes" after sending and before
//! recording. At the end every payment must be terminal, every invariant
//! must hold, and the rail's record must match the ledger exactly.

mod common;

use api::workers::{recovery_pass, screening_pass, submission_pass};
use api::{AppState, Chaos};
use common::{fresh_store, state};
use ledger_core::{accounts, Bucket, Currency, PaymentId, PaymentStatus, Rail};
use rails::fedwire_sim::{FaultConfig, FedwireSim};
use rails::{Beneficiary, SharedSim};
use rand::{Rng, SeedableRng};
use serde_json::json;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use store::idempotency::IdemRequest;
use store::inbound::InboundWire;
use store::model::NewPayment;

const CLIENTS: usize = 6;
const PAYMENTS_PER_CLIENT: usize = 60;

async fn worker_loop(st: AppState, stop: Arc<AtomicBool>) {
    while !stop.load(Ordering::Relaxed) {
        for r in [
            screening_pass(&st).await,
            submission_pass(&st).await,
            recovery_pass(&st).await,
        ] {
            r.expect("worker pass");
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn service_survives_faults_crashes_and_retries() {
    let Some(store) = fresh_store().await else {
        return;
    };
    let sim = SharedSim::new(FedwireSim::new(
        11,
        FaultConfig {
            fail_before: 0.05,
            drop_response: 0.10,
            reject: 0.05,
        },
    ));
    let st = state(
        store.clone(),
        Arc::new(sim.clone()),
        Some(Chaos {
            crash_after_send: 0.10,
        }),
    );

    // Clients, each funded with an opening wire.
    let mut clients = Vec::new();
    let mut funded = 0i64;
    for i in 0..CLIENTS {
        let nc = store
            .create_client(&format!("Client {i}"), None, None)
            .await
            .expect("client");
        let c = store
            .authenticate(&nc.api_key)
            .await
            .expect("auth")
            .expect("client");
        let (_, dup) = store
            .receive_inbound_wire(
                &InboundWire {
                    imad: format!("OPEN{i}"),
                    amount: 2_000_000,
                    beneficiary_account_number: nc.account_number.clone(),
                    beneficiary_name: nc.name.clone(),
                    originator_name: "Opening Deposit".into(),
                    raw: json!({}),
                },
                None,
            )
            .await
            .expect("fund");
        assert!(!dup);
        funded += 2_000_000;
        clients.push((nc, c));
    }

    // Three concurrent worker "instances".
    let stop = Arc::new(AtomicBool::new(false));
    let workers: Vec<_> = (0..3)
        .map(|_| tokio::spawn(worker_loop(st.clone(), stop.clone())))
        .collect();

    // Clients create payments concurrently, sometimes retrying the same key,
    // while more deposits arrive.
    let mut tasks = Vec::new();
    for (i, (nc, c)) in clients.iter().cloned().enumerate() {
        let store = store.clone();
        tasks.push(tokio::spawn(async move {
            let mut rng = rand::rngs::StdRng::seed_from_u64(i as u64);
            let mut deposits = 0i64;
            let mut created = 0usize;
            for n in 0..PAYMENTS_PER_CLIENT {
                if rng.gen_bool(0.2) {
                    let amt = rng.gen_range(1..=200_000);
                    store
                        .receive_inbound_wire(
                            &InboundWire {
                                imad: format!("DEP{i}_{n}"),
                                amount: amt,
                                beneficiary_account_number: nc.account_number.clone(),
                                beneficiary_name: nc.name.clone(),
                                originator_name: "Customer Deposit".into(),
                                raw: json!({}),
                            },
                            None,
                        )
                        .await
                        .expect("deposit");
                    deposits += amt;
                }
                let req = NewPayment {
                    amount: rng.gen_range(1..=150_000),
                    rail: Rail::Fedwire,
                    beneficiary: Beneficiary::BankAccount {
                        name: "Supplier".into(),
                        routing_number: "026009593".into(),
                        account_number: "123456789".into(),
                    },
                    counterparty_id: None,
                    description: None,
                    metadata: json!({}),
                };
                let key = format!("c{i}_p{n}");
                let scope = c.id.to_string();
                let idem = IdemRequest {
                    scope: &scope,
                    key: &key,
                    method: "POST",
                    path: "/v1/payments",
                    hash: "h",
                };
                let first = store.create_payment(&c, idem, &req).await.expect("create");
                if first.status == 202 {
                    created += 1;
                }
                if rng.gen_bool(0.25) {
                    // The client never saw the response and retries.
                    let again = store.create_payment(&c, idem, &req).await.expect("retry");
                    assert!(again.replayed);
                    assert_eq!(again.body, first.body);
                }
            }
            (deposits, created)
        }));
    }
    let mut created = 0;
    for t in tasks {
        let (d, n) = t.await.expect("client task");
        funded += d;
        created += n;
    }
    assert!(
        created > 100,
        "too few payments accepted ({created}) to be a meaningful test"
    );

    // Drain: wait until every payment is terminal.
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let open: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM payments WHERE status NOT IN ('completed','rejected','blocked','canceled')",
        )
        .fetch_one(store.pool())
        .await
        .expect("count");
        if open == 0 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "{open} payments never reached a final state"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    stop.store(true, Ordering::Relaxed);
    for w in workers {
        w.await.expect("worker");
    }

    // 1. The database's own invariants.
    let v = store.check_invariants().await.expect("invariants");
    assert!(v.is_empty(), "invariant violations: {v:#?}");

    // 2. The rail agrees with the ledger: same payments, same amounts, once each.
    let rows = sqlx::query_as::<_, (String, i64)>(
        "SELECT message_id, amount FROM payments WHERE status = 'completed'",
    )
    .fetch_all(store.pool())
    .await
    .expect("completed");
    let completed_total: i64 = rows.iter().map(|(_, a)| a).sum();
    let (settled_count, settled_total) = sim
        .with(|s| (s.settled_count(), s.settled_total_minor()))
        .expect("sim");
    assert_eq!(settled_count, rows.len(), "double or lost payment");
    assert_eq!(settled_total, completed_total);

    // 3. Reserves: everything that came in, minus everything the Fed paid out.
    let reserves = store::ledger::raw_balance(
        &store,
        &accounts::fed_master(),
        Bucket::Available,
        Currency::Usd,
    )
    .await
    .expect("reserves");
    assert_eq!(reserves, funded - settled_total);

    // 4. The faults actually happened.
    let in_doubt: i64 = sqlx::query_scalar(
        "SELECT COUNT(DISTINCT payment_id) FROM payment_events WHERE to_status = 'unknown' OR actor = 'recovery'",
    )
    .fetch_one(store.pool())
    .await
    .expect("events");
    let rejected: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM payments WHERE status = 'rejected'")
            .fetch_one(store.pool())
            .await
            .expect("rejected");
    assert!(
        in_doubt > 10,
        "too few in-doubt payments ({in_doubt}) to exercise recovery"
    );
    assert!(rejected > 0, "no rail rejections were exercised");
    eprintln!(
        "chaos_pg: {created} payments, {} completed, {rejected} rejected, {in_doubt} resolved after a crash or timeout, 0 violations",
        rows.len()
    );

    // Every payment still has a coherent audit trail ending in its status.
    let mismatched: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM payments p WHERE p.status <> (
             SELECT to_status FROM payment_events e WHERE e.payment_id = p.id ORDER BY e.id DESC LIMIT 1)",
    )
    .fetch_one(store.pool())
    .await
    .expect("audit");
    assert_eq!(mismatched, 0, "audit trail disagrees with payment status");
    let _ = PaymentId::parse("pay_x");
    let _ = PaymentStatus::Completed;
}
