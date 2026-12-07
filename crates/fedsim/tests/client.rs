//! The Fedwire HTTP client against the simulator, over a real socket.

use fedsim::{app, Config, Faults, Sim};
use ledger_core::{Currency, Money, PaymentId};
use rails::calendar::HoursMode;
use rails::fedwire_http::{FedwireConfig, FedwireHttp};
use rails::{message_id_for, Beneficiary, Instruction, Rail, RailStatus, SubmitOutcome};
use std::time::Duration;

async fn start(faults: Faults) -> (String, Sim) {
    let sim = Sim::new(Config {
        bank_routing: "021000021".into(),
        bank_inbound_url: "http://127.0.0.1:1/unused".into(),
        bank_returns_url: "http://127.0.0.1:1/unused".into(),
        bank_token: "t".into(),
        hours: HoursMode::AlwaysOpen,
        seed: 1,
        faults,
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let s = sim.clone();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app(s)).await;
    });
    (format!("http://{addr}"), sim)
}

fn client(base: &str) -> FedwireHttp {
    FedwireHttp::new(FedwireConfig {
        base_url: base.into(),
        our_routing: "021000021".into(),
        timeout: Duration::from_secs(5),
    })
    .expect("client")
}

fn ix(n: u64, account: &str) -> Instruction {
    let p = PaymentId::from_suffix(n);
    Instruction {
        message_id: message_id_for(&p),
        payment: p,
        amount: Money::new(125_000, Currency::Usd),
        beneficiary: Beneficiary::BankAccount {
            name: "Beneficiary Corp".into(),
            routing_number: "026009593".into(),
            account_number: account.into(),
        },
        originator_name: "Client Inc".into(),
        value_date: None,
        remittance: Some("invoice 7".into()),
    }
}

#[tokio::test]
async fn settles_and_dedupes() {
    let (base, _) = start(Faults::default()).await;
    let c = client(&base);
    let first = c.submit(&ix(1, "123456789")).await.expect("submit");
    let SubmitOutcome::Accepted { rail_ref } = first.clone() else {
        panic!("expected accepted, got {first:?}");
    };
    assert!(rail_ref.contains("TSRASIM1"));
    // Same message ID again: same IMAD, no second settlement.
    assert_eq!(
        c.submit(&ix(1, "123456789")).await.expect("resubmit"),
        first
    );
    let stmt = c.statement().await.expect("statement");
    assert_eq!(stmt["total_debits"], 125_000);
    assert_eq!(stmt["lines"].as_array().map(Vec::len), Some(1));
}

#[tokio::test]
async fn lost_response_is_resolved_by_query() {
    let (base, _) = start(Faults {
        drop_response: 1.0,
        ..Faults::default()
    })
    .await;
    let c = client(&base);
    let i = ix(2, "123456789");
    assert_eq!(c.submit(&i).await.expect("submit"), SubmitOutcome::Unknown);
    assert!(matches!(
        c.query(&i.message_id).await.expect("query"),
        RailStatus::Settled { .. }
    ));
    assert_eq!(
        c.query("msg_pay_never_sent").await.expect("query"),
        RailStatus::NotFound
    );
}

#[tokio::test]
async fn invalid_account_is_rejected_with_reason() {
    let (base, _) = start(Faults::default()).await;
    let c = client(&base);
    match c.submit(&ix(3, "0000123")).await.expect("submit") {
        SubmitOutcome::Rejected { reason } => assert!(reason.starts_with("AC03"), "{reason}"),
        other => panic!("expected rejection, got {other:?}"),
    }
}
