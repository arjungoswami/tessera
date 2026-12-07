//! End to end over HTTP: the API, its workers and the Fedwire simulator,
//! each on a real socket, as in the demo.

mod common;

use api::reconcile;
use common::{fresh_store, state, ADMIN};
use rails::calendar::HoursMode;
use rails::fedwire_http::{FedwireConfig, FedwireHttp};
use reqwest::{Client, StatusCode};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::{Duration, Instant};

struct Env {
    api: String,
    fed: String,
    http: Client,
    key: String,
    account_number: String,
}

impl Env {
    async fn post(&self, path: &str, idem: Option<&str>, body: Value) -> (StatusCode, Value, bool) {
        let mut req = self
            .http
            .post(format!("{}{path}", self.api))
            .bearer_auth(&self.key)
            .json(&body);
        if let Some(k) = idem {
            req = req.header("idempotency-key", k);
        }
        let r = req.send().await.expect("request");
        let replayed = r.headers().contains_key("idempotent-replayed");
        (r.status(), r.json().await.unwrap_or(Value::Null), replayed)
    }

    async fn get(&self, path: &str) -> Value {
        self.http
            .get(format!("{}{path}", self.api))
            .bearer_auth(&self.key)
            .send()
            .await
            .expect("get")
            .json()
            .await
            .expect("json")
    }

    async fn admin(&self, path: &str, body: Option<Value>) -> Value {
        let r = match body {
            Some(b) => self.http.post(format!("{}{path}", self.api)).json(&b),
            None => self.http.get(format!("{}{path}", self.api)),
        };
        r.bearer_auth(ADMIN)
            .send()
            .await
            .expect("admin")
            .json()
            .await
            .expect("json")
    }

    async fn wait_for(&self, id: &str, status: &str) -> Value {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let p = self.get(&format!("/v1/payments/{id}")).await;
            if p["status"] == status {
                return p;
            }
            assert!(Instant::now() < deadline, "{id} stuck in {}", p["status"]);
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn available(&self) -> i64 {
        self.get("/v1/balance").await["available"][0]["amount"]
            .as_i64()
            .expect("amount")
    }
}

fn wire(amount: i64, name: &str, account: &str) -> Value {
    json!({
        "amount": amount, "currency": "usd", "rail": "fedwire",
        "beneficiary": {"name": name, "routing_number": "026009593", "account_number": account},
        "description": "invoice 1042",
        "metadata": {"order_id": "ord_77"}
    })
}

async fn bind() -> (tokio::net::TcpListener, String) {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let a = format!("http://{}", l.local_addr().expect("addr"));
    (l, a)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn full_flow_over_http() {
    let Some(store) = fresh_store().await else {
        return;
    };
    let (api_listener, api) = bind().await;
    let (fed_listener, fed) = bind().await;

    let sim = fedsim::Sim::new(fedsim::Config {
        bank_routing: "021000021".into(),
        bank_inbound_url: format!("{api}/internal/fedwire/inbound"),
        bank_returns_url: format!("{api}/internal/fedwire/returns"),
        bank_token: ADMIN.into(),
        hours: HoursMode::AlwaysOpen,
        seed: 3,
        faults: fedsim::Faults::default(),
    });
    tokio::spawn(async move {
        let _ = axum::serve(fed_listener, fedsim::app(sim)).await;
    });

    let fedwire = Arc::new(
        FedwireHttp::new(FedwireConfig {
            base_url: fed.clone(),
            our_routing: "021000021".into(),
            timeout: Duration::from_secs(5),
        })
        .expect("client"),
    );
    let mut st = state(store, fedwire.clone(), None);
    st.rails.fedwire_http = Some(fedwire);
    let (_stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    api::workers::spawn_all(st.clone(), stop_rx);
    let app = api::http::router(st.clone());
    tokio::spawn(async move {
        let _ = axum::serve(api_listener, app).await;
    });

    let http = Client::new();
    // Onboard a client (ops).
    let nc: Value = http
        .post(format!("{api}/internal/clients"))
        .bearer_auth(ADMIN)
        .header("idempotency-key", "onboard-northwind")
        .json(&json!({"name": "Northwind Treasury", "review_threshold": 500_000}))
        .send()
        .await
        .expect("client")
        .json()
        .await
        .expect("json");
    let env = Env {
        api: api.clone(),
        fed: fed.clone(),
        http: http.clone(),
        key: nc["api_key"].as_str().expect("key").into(),
        account_number: nc["account_number"].as_str().expect("acct").into(),
    };

    // Auth is required.
    let r = http
        .get(format!("{api}/v1/balance"))
        .send()
        .await
        .expect("r");
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    assert!(r.headers().contains_key("request-id"));
    assert_eq!(r.headers()["tessera-version"], "2026-12-01");

    // Another bank wires $10,000.00 in; the Fed delivers it to us.
    let inbound: Value = http
        .post(format!("{fed}/fedwire/admin/inbound"))
        .json(
            &json!({"amount": 1_000_000, "beneficiary_account_number": env.account_number,
                      "beneficiary_name": "Northwind Treasury", "originator_name": "Contoso Ltd"}),
        )
        .send()
        .await
        .expect("inbound")
        .json()
        .await
        .expect("json");
    assert_eq!(inbound["delivered"], true, "{inbound}");
    assert_eq!(env.available().await, 1_000_000);

    // No Idempotency-Key: refused.
    let (s, body, _) = env
        .post(
            "/v1/payments",
            None,
            wire(125_000, "Acme Supplies", "123456789"),
        )
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["code"], "idempotency_key_required");

    // Validation names the bad parameter.
    let (s, body, _) = env
        .post(
            "/v1/payments",
            Some("bad"),
            json!({"amount": 10.5, "currency": "usd", "rail": "fedwire"}),
        )
        .await;
    assert_eq!(
        (s, body["error"]["param"].as_str()),
        (StatusCode::BAD_REQUEST, Some("amount"))
    );

    // A wire: accepted, retried, and settled exactly once.
    let (s, p, replayed) = env
        .post(
            "/v1/payments",
            Some("order-77"),
            wire(125_000, "Acme Supplies", "123456789"),
        )
        .await;
    assert_eq!((s, replayed), (StatusCode::ACCEPTED, false));
    let id = p["id"].as_str().expect("id").to_owned();
    assert!(id.starts_with("pay_"));
    let (s, again, replayed) = env
        .post(
            "/v1/payments",
            Some("order-77"),
            wire(125_000, "Acme Supplies", "123456789"),
        )
        .await;
    assert_eq!((s, replayed), (StatusCode::ACCEPTED, true));
    assert_eq!(again["id"], p["id"]);
    let (s, conflict, _) = env
        .post(
            "/v1/payments",
            Some("order-77"),
            wire(999, "Acme Supplies", "123456789"),
        )
        .await;
    assert_eq!(
        (s, conflict["error"]["code"].as_str()),
        (StatusCode::CONFLICT, Some("idempotency_key_reused"))
    );

    let done = env.wait_for(&id, "completed").await;
    assert!(done["rail_reference"]
        .as_str()
        .expect("imad")
        .contains("TSRASIM1"));
    let expanded = env.get(&format!("/v1/payments/{id}?expand[]=events")).await;
    let trail: Vec<&str> = expanded["events"]
        .as_array()
        .expect("events")
        .iter()
        .map(|e| e["to"].as_str().expect("to"))
        .collect();
    assert_eq!(
        trail,
        [
            "created",
            "screening",
            "approved",
            "submitting",
            "submitted",
            "completed"
        ]
    );
    assert_eq!(env.available().await, 1_000_000 - 125_000);

    // The beneficiary bank rejects an unknown account: funds come back.
    let (_, p, _) = env
        .post(
            "/v1/payments",
            Some("bad-acct"),
            wire(50_000, "Acme Supplies", "0000999"),
        )
        .await;
    let rej = env
        .wait_for(p["id"].as_str().expect("id"), "rejected")
        .await;
    assert_eq!(rej["failure"]["code"], "AC03");
    assert_eq!(env.available().await, 875_000);

    // A sanctions hit goes to manual review; a reviewer blocks it.
    let (_, p, _) = env
        .post(
            "/v1/payments",
            Some("hit"),
            wire(10_000, "Testland Maritime Front Co.", "55555"),
        )
        .await;
    let hit_id = p["id"].as_str().expect("id").to_owned();
    env.wait_for(&hit_id, "manual_review").await;
    let queue = env.admin("/internal/review_queue", None).await;
    assert_eq!(queue["payments"][0]["id"], hit_id.as_str());
    let blocked = env
        .admin(
            &format!("/internal/payments/{hit_id}/review"),
            Some(json!({"decision": "block", "reviewer": "compliance@ops", "note": "confirmed SDN match"})),
        )
        .await;
    assert_eq!(blocked["status"], "blocked");
    assert_eq!(env.available().await, 875_000);

    // Above the client's $5,000 review threshold: a human approves it.
    let (_, p, _) = env
        .post(
            "/v1/payments",
            Some("big"),
            wire(600_000, "Acme Supplies", "123456789"),
        )
        .await;
    let big_id = p["id"].as_str().expect("id").to_owned();
    env.wait_for(&big_id, "manual_review").await;
    let approved = env
        .admin(
            &format!("/internal/payments/{big_id}/review"),
            Some(json!({"decision": "approve", "reviewer": "treasury@ops"})),
        )
        .await;
    assert_eq!(approved["status"], "approved");
    env.wait_for(&big_id, "completed").await;
    assert_eq!(env.available().await, 275_000);

    // More than the balance: a 402 decline, stored like any other response.
    let (s, decline, _) = env
        .post("/v1/payments", Some("too-big"), wire(300_000, "Acme", "1"))
        .await;
    assert_eq!(
        (s, decline["error"]["code"].as_str()),
        (StatusCode::PAYMENT_REQUIRED, Some("balance_insufficient"))
    );
    let (s, _, replayed) = env
        .post("/v1/payments", Some("too-big"), wire(300_000, "Acme", "1"))
        .await;
    assert_eq!((s, replayed), (StatusCode::PAYMENT_REQUIRED, true));

    let (_, p, _) = env
        .post(
            "/v1/payments",
            Some("cancel-me"),
            wire(20_000, "Acme Supplies", "123456789"),
        )
        .await;
    let cancel_id = p["id"].as_str().expect("id").to_owned();
    let r = http
        .post(format!("{api}/v1/payments/{cancel_id}/cancel"))
        .bearer_auth(&env.key)
        .send()
        .await
        .expect("cancel");
    // Either we canceled it in time, or the workers already sent it.
    let status = r.status();
    let body: Value = r.json().await.expect("json");
    match status {
        StatusCode::OK => assert_eq!(body["status"], "canceled"),
        StatusCode::CONFLICT => assert_eq!(body["error"]["code"], "payment_not_cancelable"),
        other => panic!("cancel returned {other}: {body}"),
    }

    // History: cursor pagination over the ledger.
    let page1 = env.get("/v1/balance_transactions?limit=2").await;
    assert_eq!(page1["data"].as_array().map(Vec::len), Some(2));
    assert_eq!(page1["has_more"], true);
    let last = page1["data"][1]["id"].as_str().expect("id");
    let page2 = env
        .get(&format!(
            "/v1/balance_transactions?limit=100&starting_after={last}"
        ))
        .await;
    assert!(page2["data"].as_array().map(Vec::len).unwrap_or(0) >= 3);
    let events = env.get("/v1/events?limit=100").await;
    assert!(events["data"]
        .as_array()
        .expect("events")
        .iter()
        .any(|e| e["type"] == "payment.completed"));

    // Settle everything, then the books must balance and reconcile with the Fed.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let inv = env.admin("/internal/invariants", None).await;
    assert_eq!(inv["healthy"], true, "{inv}");
    let rec = reconcile::run(&st).await.expect("reconcile");
    assert!(rec.healthy, "{:#?}", rec);
    let fedwire = rec.fedwire.expect("fedwire summary");
    assert_eq!(fedwire.statement_credits, 1_000_000);
    assert_eq!(
        fedwire.ledger_reserves,
        fedwire.statement_credits - fedwire.statement_debits
    );
    let _ = &env.fed;
}
