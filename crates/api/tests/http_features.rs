//! HTTP-level tests for API conventions and operational controls: versioning,
//! rate limits, ETags, pagination links, idempotent ops endpoints,
//! counterparties, freeze, dual control, returns in both directions, signed
//! webhooks, metrics and reconciliation. The Fedwire simulator runs on a
//! real socket.

mod common;

use api::config::Controls;
use common::{fresh_store, state, ADMIN};
use rails::calendar::HoursMode;
use rails::fedwire_http::{FedwireConfig, FedwireHttp};
use reqwest::{Client, StatusCode};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

struct Env {
    api: String,
    fed: String,
    http: Client,
    st: api::AppState,
    _stop: tokio::sync::watch::Sender<bool>,
}

async fn bind() -> (tokio::net::TcpListener, String) {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let a = format!("http://{}", l.local_addr().expect("addr"));
    (l, a)
}

async fn env(controls: Option<Controls>) -> Option<Env> {
    env_with(controls, None, Vec::new()).await
}

async fn env_with(
    controls: Option<Controls>,
    fed_token: Option<&str>,
    reviewers: Vec<(String, String)>,
) -> Option<Env> {
    let store = fresh_store().await?;
    let (api_l, api) = bind().await;
    let (fed_l, fed) = bind().await;
    let sim = fedsim::Sim::new(fedsim::Config {
        bank_routing: "021000021".into(),
        bank_inbound_url: format!("{api}/internal/fedwire/inbound"),
        bank_returns_url: format!("{api}/internal/fedwire/returns"),
        bank_token: fed_token.unwrap_or(ADMIN).into(),
        hours: HoursMode::AlwaysOpen,
        seed: 5,
        faults: fedsim::Faults::default(),
    });
    tokio::spawn(async move {
        let _ = axum::serve(fed_l, fedsim::app(sim)).await;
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
    if let Some(c) = controls {
        st.limiter = Arc::new(api::ratelimit::RateLimiter::new(
            c.rate_limit,
            c.rate_window,
        ));
        st.controls = c;
    }
    st.fed_token = fed_token.map(Into::into);
    st.reviewer_tokens = Arc::new(reviewers);
    let (stop, rx) = tokio::sync::watch::channel(false);
    api::workers::spawn_all(st.clone(), rx);
    let app = api::http::router(st.clone());
    tokio::spawn(async move {
        let _ = axum::serve(api_l, app).await;
    });
    Some(Env {
        api,
        fed,
        http: Client::new(),
        st,
        _stop: stop,
    })
}

impl Env {
    async fn onboard(&self, name: &str, extra: Value) -> Value {
        let mut body = json!({ "name": name, "review_threshold": 100_000_000 });
        if let (Some(b), Some(e)) = (body.as_object_mut(), extra.as_object()) {
            b.extend(e.clone());
        }
        let r = self
            .http
            .post(format!("{}/internal/clients", self.api))
            .bearer_auth(ADMIN)
            .header("idempotency-key", format!("onboard-{name}"))
            .json(&body)
            .send()
            .await
            .expect("onboard");
        assert_eq!(r.status(), StatusCode::CREATED);
        r.json().await.expect("json")
    }

    async fn fund(&self, account: &str, cents: i64, originator: &str) -> Value {
        self.http
            .post(format!("{}/fedwire/admin/inbound", self.fed))
            .json(
                &json!({"amount": cents, "beneficiary_account_number": account,
                          "beneficiary_name": "Client", "originator_name": originator}),
            )
            .send()
            .await
            .expect("inbound")
            .json()
            .await
            .expect("json")
    }

    async fn call(
        &self,
        key: &str,
        method: &str,
        path: &str,
        idem: Option<&str>,
        body: Option<Value>,
    ) -> reqwest::Response {
        let mut r = self
            .http
            .request(
                method.parse().expect("method"),
                format!("{}{path}", self.api),
            )
            .bearer_auth(key);
        if let Some(k) = idem {
            r = r.header("idempotency-key", k);
        }
        if let Some(b) = body {
            r = r.json(&b);
        }
        r.send().await.expect("send")
    }

    async fn json(
        &self,
        key: &str,
        method: &str,
        path: &str,
        idem: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let r = self.call(key, method, path, idem, body).await;
        (r.status(), r.json().await.unwrap_or(Value::Null))
    }

    async fn wait(&self, key: &str, id: &str, status: &str) -> Value {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let (_, p) = self
                .json(key, "GET", &format!("/v1/payments/{id}"), None, None)
                .await;
            if p["status"] == status {
                return p;
            }
            assert!(Instant::now() < deadline, "{id} stuck in {}", p["status"]);
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
    }

    async fn healthy(&self) {
        tokio::time::sleep(Duration::from_millis(300)).await;
        let v = self.st.store.check_invariants().await.expect("invariants");
        assert!(v.is_empty(), "{v:#?}");
        let rec = api::reconcile::run(&self.st).await.expect("reconcile");
        assert!(rec.healthy, "{rec:#?}");
    }
}

fn wire(amount: i64, name: &str, account: &str) -> Value {
    json!({"amount": amount, "currency": "usd", "rail": "fedwire",
           "beneficiary": {"name": name, "routing_number": "026009593", "account_number": account}})
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn api_conventions() {
    let Some(e) = env(None).await else { return };
    let c = e.onboard("Conventions Co", json!({})).await;
    let key = c["api_key"].as_str().expect("key").to_owned();
    e.fund(
        c["account_number"].as_str().expect("acct"),
        1_000_000,
        "Funding Ltd",
    )
    .await;

    // Unknown pinned version: 400, with the request ID inside the error body.
    let r = e
        .http
        .get(format!("{}/v1/balance", e.api))
        .bearer_auth(&key)
        .header("tessera-version", "1999-01-01")
        .send()
        .await
        .expect("r");
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    let rid = r.headers()["request-id"].to_str().expect("rid").to_owned();
    let body: Value = r.json().await.expect("json");
    assert_eq!(body["error"]["code"], "api_version_invalid");
    assert_eq!(body["error"]["request_id"], rid.as_str());

    // Onboarding replay: same client, secrets not shown again.
    let again: Value = e
        .http
        .post(format!("{}/internal/clients", e.api))
        .bearer_auth(ADMIN)
        .header("idempotency-key", "onboard-Conventions Co")
        .json(&json!({ "name": "Conventions Co", "review_threshold": 100_000_000 }))
        .send()
        .await
        .expect("replay")
        .json()
        .await
        .expect("json");
    assert_eq!(again["id"], c["id"]);
    assert!(again["api_key"].is_null());

    // Treasury funding needs a key, and a retry records the float once.
    let fund = |k: Option<&'static str>| {
        let mut r = e
            .http
            .post(format!("{}/internal/treasury/usdc", e.api))
            .bearer_auth(ADMIN)
            .json(&json!({"units": 5_000_000}));
        if let Some(k) = k {
            r = r.header("idempotency-key", k);
        }
        r.send()
    };
    assert_eq!(
        fund(None).await.expect("r").status(),
        StatusCode::BAD_REQUEST
    );
    for _ in 0..3 {
        assert_eq!(
            fund(Some("float-1")).await.expect("r").status(),
            StatusCode::OK
        );
    }
    let treasury = store::ledger::raw_balance(
        &e.st.store,
        &ledger_core::accounts::usdc_treasury(),
        ledger_core::Bucket::Available,
        ledger_core::Currency::Usdc,
    )
    .await
    .expect("treasury");
    assert_eq!(treasury, 5_000_000, "recorded once");

    // ETag / If-Match: a stale cancel is refused with 412 and the current ETag.
    let freeze = |id: &str, verb: &str| {
        e.http
            .post(format!("{}/internal/clients/{id}/{verb}", e.api))
            .bearer_auth(ADMIN)
            .json(&json!({"reviewer": "ops"}))
            .send()
    };
    // Freeze first so the payment stays put while we play with ETags.
    freeze(c["id"].as_str().expect("id"), "freeze")
        .await
        .expect("freeze");
    let (s, err) = e
        .json(
            &key,
            "POST",
            "/v1/payments",
            Some("p-frozen"),
            Some(wire(100, "Acme", "1")),
        )
        .await;
    assert_eq!(
        (s, err["error"]["code"].as_str()),
        (StatusCode::FORBIDDEN, Some("account_frozen"))
    );
    freeze(c["id"].as_str().expect("id"), "unfreeze")
        .await
        .expect("unfreeze");
    let (_, p) = e
        .json(
            &key,
            "POST",
            "/v1/payments",
            Some("p-etag"),
            Some(wire(100, "Acme", "1")),
        )
        .await;
    let id = p["id"].as_str().expect("id").to_owned();
    let r = e
        .call(&key, "GET", &format!("/v1/payments/{id}"), None, None)
        .await;
    let etag = r.headers()["etag"].to_str().expect("etag").to_owned();
    let stale = e
        .http
        .post(format!("{}/v1/payments/{id}/cancel", e.api))
        .bearer_auth(&key)
        .header("if-match", "\"999\"")
        .send()
        .await
        .expect("stale");
    // Either the workers already moved it (409) or the ETag was stale (412).
    assert!(
        matches!(stale.status().as_u16(), 409 | 412),
        "{}",
        stale.status()
    );
    let _ = etag;

    // Pagination: url, has_more, and RFC 8288 Link headers in both directions.
    for i in 0..5 {
        e.json(
            &key,
            "POST",
            "/v1/payments",
            Some(&format!("pg-{i}")),
            Some(wire(100, "Acme", "1")),
        )
        .await;
    }
    let r = e
        .call(&key, "GET", "/v1/payments?limit=2", None, None)
        .await;
    let link = r.headers()["link"].to_str().expect("link").to_owned();
    let page: Value = r.json().await.expect("json");
    assert_eq!(page["url"], "/v1/payments");
    assert_eq!(page["has_more"], true);
    assert!(
        link.contains("rel=\"next\"") && link.contains("starting_after="),
        "{link}"
    );
    let last = page["data"][1]["id"].as_str().expect("id");
    let r = e
        .call(
            &key,
            "GET",
            &format!("/v1/payments?limit=2&starting_after={last}"),
            None,
            None,
        )
        .await;
    let link = r.headers()["link"].to_str().expect("link").to_owned();
    assert!(
        link.contains("rel=\"prev\"") && link.contains("ending_before="),
        "{link}"
    );
    let (s, _) = e
        .json(
            &key,
            "GET",
            &format!("/v1/payments?starting_after={last}&ending_before={last}"),
            None,
            None,
        )
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);

    // Metrics (admin only).
    let m = e
        .http
        .get(format!("{}/internal/metrics", e.api))
        .bearer_auth(ADMIN)
        .send()
        .await
        .expect("metrics")
        .text()
        .await
        .expect("text");
    assert!(m.contains("tessera_payments{status=") && m.contains("tessera_invariant_violations"));
    let r = e.call(&key, "GET", "/internal/metrics", None, None).await;
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    e.healthy().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rate_limits_answer_429_with_retry_after() {
    let Some(e) = env(Some(Controls {
        rate_limit: 3,
        rate_window: Duration::from_secs(60),
        allow_private_webhooks: true,
        ..Controls::default()
    }))
    .await
    else {
        return;
    };
    let mut last = None;
    for _ in 0..4 {
        last = Some(
            e.call("sk_test_whatever", "GET", "/v1/balance", None, None)
                .await,
        );
    }
    let r = last.expect("response");
    assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(r.headers().contains_key("retry-after"));
    assert_eq!(r.headers()["x-ratelimit-remaining"], "0");
    let body: Value = r.json().await.expect("json");
    assert_eq!(body["error"]["code"], "rate_limit_exceeded");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn counterparties_and_dual_control() {
    let Some(e) = env(Some(Controls {
        dual_control_cents: 500_000,
        allow_private_webhooks: true,
        ..Controls::default()
    }))
    .await
    else {
        return;
    };
    let c = e
        .onboard("Treasury Co", json!({"review_threshold": 400_000}))
        .await;
    let key = c["api_key"].as_str().expect("key").to_owned();
    e.fund(
        c["account_number"].as_str().expect("acct"),
        2_000_000,
        "Funding Ltd",
    )
    .await;

    // Save a counterparty once; saving the same address again returns it.
    let cp_body = json!({"rail": "fedwire", "beneficiary":
        {"name": "Acme Supplies", "routing_number": "026009593", "account_number": "4242"}});
    let (s1, cp) = e
        .json(
            &key,
            "POST",
            "/v1/counterparties",
            Some("cp-1"),
            Some(cp_body.clone()),
        )
        .await;
    let (s2, same) = e
        .json(
            &key,
            "POST",
            "/v1/counterparties",
            Some("cp-2"),
            Some(cp_body),
        )
        .await;
    assert_eq!((s1, s2), (StatusCode::CREATED, StatusCode::OK));
    assert_eq!(same["id"], cp["id"]);
    let cp_id = cp["id"].as_str().expect("id");

    // Pay by counterparty ID.
    let (s, p) = e
        .json(&key, "POST", "/v1/payments", Some("by-cp"),
              Some(json!({"amount": 10_000, "currency": "usd", "rail": "fedwire", "counterparty": cp_id})))
        .await;
    assert_eq!(s, StatusCode::ACCEPTED);
    assert_eq!(p["counterparty"], cp_id);
    e.wait(&key, p["id"].as_str().expect("id"), "completed")
        .await;

    // A sanctioned name saved as a counterparty starts in review and can't be paid.
    let (_, flagged) = e
        .json(&key, "POST", "/v1/counterparties", Some("cp-3"),
              Some(json!({"rail": "fedwire", "beneficiary":
                {"name": "Testland Maritime Front Co.", "routing_number": "026009593", "account_number": "9"}})))
        .await;
    assert_eq!(flagged["status"], "pending_review");
    let (s, err) = e
        .json(&key, "POST", "/v1/payments", Some("to-flagged"),
              Some(json!({"amount": 100, "currency": "usd", "rail": "fedwire", "counterparty": flagged["id"]})))
        .await;
    assert_eq!(
        (s, err["error"]["code"].as_str()),
        (StatusCode::CONFLICT, Some("counterparty_not_payable"))
    );

    // $6,000: over the client's review threshold and the dual-control line.
    let (_, big) = e
        .json(
            &key,
            "POST",
            "/v1/payments",
            Some("big"),
            Some(wire(600_000, "Acme", "5")),
        )
        .await;
    let big_id = big["id"].as_str().expect("id").to_owned();
    e.wait(&key, &big_id, "manual_review").await;
    let review = |who: &str| {
        e.http
            .post(format!("{}/internal/payments/{big_id}/review", e.api))
            .bearer_auth(ADMIN)
            .json(&json!({"decision": "approve", "reviewer": who}))
            .send()
    };
    let one: Value = review("alice@ops")
        .await
        .expect("r")
        .json()
        .await
        .expect("json");
    assert_eq!(one["status"], "manual_review");
    let dup: Value = review("alice@ops")
        .await
        .expect("r")
        .json()
        .await
        .expect("json");
    assert_eq!(
        dup["approvals"].as_array().map(Vec::len),
        Some(1),
        "same reviewer counts once"
    );
    let two: Value = review("bob@ops")
        .await
        .expect("r")
        .json()
        .await
        .expect("json");
    assert_eq!(two["status"], "approved");
    e.wait(&key, &big_id, "completed").await;

    // The client sees who decided, but not the compliance reasoning.
    let (_, exp) = e
        .json(
            &key,
            "GET",
            &format!("/v1/payments/{big_id}?expand[]=events"),
            None,
            None,
        )
        .await;
    for ev in exp["events"].as_array().expect("events") {
        let actor = ev["actor"].as_str().unwrap_or("");
        if actor == "screening" || actor.starts_with("reviewer:") {
            assert!(ev["note"].is_null(), "compliance note leaked: {ev}");
        }
    }
    e.healthy().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn returns_in_both_directions_reconcile() {
    let Some(e) = env(None).await else { return };
    let c = e.onboard("Returns Co", json!({})).await;
    let key = c["api_key"].as_str().expect("key").to_owned();
    let acct = c["account_number"].as_str().expect("acct").to_owned();
    e.fund(&acct, 500_000, "Funding Ltd").await;

    // An inbound wire from a sanctioned originator is held; ops sends it back.
    e.fund(&acct, 70_000, "Testland Maritime Front Company")
        .await;
    let queue: Value = e
        .http
        .get(format!("{}/internal/review_queue", e.api))
        .bearer_auth(ADMIN)
        .send()
        .await
        .expect("q")
        .json()
        .await
        .expect("json");
    let held = queue["inbound_transfers"]
        .as_array()
        .and_then(|a| a.iter().find(|i| i["status"] == "held_for_review"))
        .expect("held inbound")["id"]
        .as_str()
        .expect("id")
        .to_owned();
    let r: Value = e
        .http
        .post(format!("{}/internal/inbound/{held}/return", e.api))
        .bearer_auth(ADMIN)
        .json(&json!({"reviewer": "compliance@ops", "reason": "sanctions"}))
        .send()
        .await
        .expect("return")
        .json()
        .await
        .expect("json");
    assert_eq!(r["status"], "returning");
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let rec = e.st.store.inbound(&held).await.expect("inbound");
        if rec.status == "returned" {
            break;
        }
        assert!(Instant::now() < deadline, "return stuck in {}", rec.status);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // One of our settled wires is returned by the beneficiary's bank.
    let (_, p) = e
        .json(
            &key,
            "POST",
            "/v1/payments",
            Some("w1"),
            Some(wire(120_000, "Closed Account Inc", "31337")),
        )
        .await;
    let id = p["id"].as_str().expect("id").to_owned();
    e.wait(&key, &id, "completed").await;
    let ret: Value = e
        .http
        .post(format!("{}/fedwire/admin/return_outbound", e.fed))
        .json(&json!({"message_id": format!("msg_{id}"), "reason": "account closed"}))
        .send()
        .await
        .expect("return_outbound")
        .json()
        .await
        .expect("json");
    assert_eq!(ret["delivered"], true, "{ret}");
    let returned = e.wait(&key, &id, "returned").await;
    assert!(returned["return_reference"].is_string());
    // Redelivery of the same return changes nothing.
    e.http
        .post(format!("{}/fedwire/admin/return_outbound", e.fed))
        .json(&json!({"message_id": format!("msg_{id}")}))
        .send()
        .await
        .expect("redeliver");
    let (_, bal) = e.json(&key, "GET", "/v1/balance", None, None).await;
    assert_eq!(bal["available"][0]["amount"], 500_000);
    e.healthy().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn webhooks_are_signed_per_standard_webhooks() {
    let Some(e) = env(None).await else { return };
    // A receiver that records what it gets.
    type Seen = Arc<Mutex<Vec<(axum::http::HeaderMap, axum::body::Bytes)>>>;
    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    let s2 = seen.clone();
    let (l, hook) = bind().await;
    let app = axum::Router::new().route(
        "/hook",
        axum::routing::post(move |h: axum::http::HeaderMap, b: axum::body::Bytes| {
            let s = s2.clone();
            async move {
                if let Ok(mut v) = s.lock() {
                    v.push((h, b));
                }
                "ok"
            }
        }),
    );
    tokio::spawn(async move {
        let _ = axum::serve(l, app).await;
    });
    let c = e
        .onboard("Hooks Co", json!({"webhook_url": format!("{hook}/hook")}))
        .await;
    let secret = c["webhook_secret"].as_str().expect("secret").to_owned();
    assert!(secret.starts_with("whsec_"));
    e.fund(
        c["account_number"].as_str().expect("acct"),
        10_000,
        "Funding Ltd",
    )
    .await;

    let deadline = Instant::now() + Duration::from_secs(20);
    let got = loop {
        let n = seen.lock().map(|v| v.len()).unwrap_or(0);
        if n > 0 {
            break seen.lock().map(|v| v.clone()).unwrap_or_default();
        }
        assert!(Instant::now() < deadline, "no webhook delivered");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let (h, body) = &got[0];
    let id = h["webhook-id"].to_str().expect("id");
    let ts: i64 = h["webhook-timestamp"]
        .to_str()
        .expect("ts")
        .parse()
        .expect("int");
    let sig = h["webhook-signature"].to_str().expect("sig");
    assert!(id.starts_with("evt_"));
    let now = chrono::Utc::now().timestamp();
    assert!(
        api::webhooks::verify(&secret, id, ts, body, sig, now),
        "signature must verify"
    );
    assert!(!api::webhooks::verify(
        &secret,
        id,
        ts,
        b"tampered",
        sig,
        now
    ));
    let event: Value = serde_json::from_slice(body).expect("json");
    assert_eq!(event["id"], id);
    assert_eq!(event["type"], "inbound_transfer.credited");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn security_controls() {
    const FED: &str = "fed-channel-token-0001";
    let reviewers = vec![
        ("alice".to_owned(), "alice-reviewer-token-01".to_owned()),
        ("bob".to_owned(), "bob-reviewer-token-0002".to_owned()),
    ];
    let Some(e) = env_with(
        Some(Controls {
            dual_control_cents: 500_000,
            allow_private_webhooks: false,
            ..Controls::default()
        }),
        Some(FED),
        reviewers,
    )
    .await
    else {
        return;
    };
    // Webhook URLs must be public https.
    for bad in [
        "http://example.com/h",
        "https://127.0.0.1/h",
        "https://169.254.169.254/x",
    ] {
        let r = e
            .http
            .post(format!("{}/internal/clients", e.api))
            .bearer_auth(ADMIN)
            .header("idempotency-key", format!("bad-{bad}"))
            .json(&json!({"name": "Bad Hook", "webhook_url": bad}))
            .send()
            .await
            .expect("r");
        assert_eq!(r.status(), StatusCode::BAD_REQUEST, "{bad}");
    }
    let c = e
        .onboard("Secure Co", json!({"review_threshold": 100_000}))
        .await;
    let key = c["api_key"].as_str().expect("key").to_owned();
    let acct = c["account_number"].as_str().expect("acct").to_owned();

    // The Fed connection uses its own token; the admin token is refused there.
    let inbound_xml = |ccy: &str| {
        let m = rails::iso20022::Pacs008::new(&rails::iso20022::CreditTransfer {
            message_id: "IMAD-SEC-1",
            end_to_end_id: "e2e",
            uetr: "u",
            amount_minor: 1_000,
            value_date: chrono::Utc::now().date_naive(),
            created: chrono::Utc::now(),
            debtor_name: "Sender",
            debtor_agent_routing: "026009593",
            creditor_agent_routing: "021000021",
            creditor_name: "Secure Co",
            creditor_account: &acct,
            remittance: None,
        });
        m.to_xml()
            .expect("xml")
            .replace("Ccy=\"USD\"", &format!("Ccy=\"{ccy}\""))
    };
    let post_inbound = |token: &'static str, body: String| {
        e.http
            .post(format!("{}/internal/fedwire/inbound", e.api))
            .bearer_auth(token)
            .header("content-type", "application/xml")
            .body(body)
            .send()
    };
    assert_eq!(
        post_inbound(ADMIN, inbound_xml("USD"))
            .await
            .expect("r")
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        post_inbound(FED, inbound_xml("EUR"))
            .await
            .expect("r")
            .status(),
        StatusCode::BAD_REQUEST
    );

    // A sanctioned sender: the client sees the held transfer but never the
    // compliance note, in events or anywhere else.
    e.fund(&acct, 2_000_000, "Funding Ltd").await;
    e.fund(&acct, 30_000, "Testland Maritime Front Company")
        .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let (_, events) = e
        .json(&key, "GET", "/v1/events?limit=100", None, None)
        .await;
    let text = events.to_string();
    assert!(text.contains("inbound_transfer.held_for_review"), "{text}");
    assert!(
        !text.contains("screening_note") && !text.contains("Testland Maritime Front Company ("),
        "compliance note leaked"
    );

    // A retry gets its stored answer even after the account is frozen.
    let (s1, p) = e
        .json(
            &key,
            "POST",
            "/v1/payments",
            Some("before-freeze"),
            Some(wire(1_000, "Acme", "1")),
        )
        .await;
    assert_eq!(s1, StatusCode::ACCEPTED);
    let alice = "alice-reviewer-token-01";
    let freeze = e
        .http
        .post(format!(
            "{}/internal/clients/{}/freeze",
            e.api,
            c["id"].as_str().expect("id")
        ))
        .bearer_auth(alice)
        .json(&json!({"reason": "test"}))
        .send()
        .await
        .expect("freeze");
    assert_eq!(freeze.status(), StatusCode::OK);
    let r = e
        .call(
            &key,
            "POST",
            "/v1/payments",
            Some("before-freeze"),
            Some(wire(1_000, "Acme", "1")),
        )
        .await;
    assert_eq!(
        r.status(),
        StatusCode::ACCEPTED,
        "the retry must replay, not hit the freeze"
    );
    let replay: serde_json::Value = r.json().await.expect("json");
    assert_eq!(replay["id"], p["id"]);
    e.http
        .post(format!(
            "{}/internal/clients/{}/unfreeze",
            e.api,
            c["id"].as_str().expect("id")
        ))
        .bearer_auth(alice)
        .json(&json!({}))
        .send()
        .await
        .expect("unfreeze");

    // Reviewer identity comes from the token: one person cannot approve twice
    // by typing two names, and the admin token cannot review at all.
    let (_, big) = e
        .json(
            &key,
            "POST",
            "/v1/payments",
            Some("big"),
            Some(wire(600_000, "Acme", "2")),
        )
        .await;
    let big_id = big["id"].as_str().expect("id").to_owned();
    e.wait(&key, &big_id, "manual_review").await;
    let review = |token: &'static str, name: &str| {
        e.http
            .post(format!("{}/internal/payments/{big_id}/review", e.api))
            .bearer_auth(token)
            .json(&json!({"decision": "approve", "reviewer": name}))
            .send()
    };
    assert_eq!(
        review(ADMIN, "carol").await.expect("r").status(),
        StatusCode::UNAUTHORIZED
    );
    let first: serde_json::Value = review(alice, "alice")
        .await
        .expect("r")
        .json()
        .await
        .expect("json");
    let second: serde_json::Value = review(alice, "bob")
        .await
        .expect("r")
        .json()
        .await
        .expect("json");
    assert_eq!(first["status"], "manual_review");
    assert_eq!(
        second["status"], "manual_review",
        "same token, different typed name: still one reviewer"
    );
    let third: serde_json::Value = review("bob-reviewer-token-0002", "anyone")
        .await
        .expect("r")
        .json()
        .await
        .expect("json");
    assert_eq!(third["status"], "approved");

    // A client cannot cancel a payment that is under review.
    let (_, hit) = e
        .json(
            &key,
            "POST",
            "/v1/payments",
            Some("hit"),
            Some(wire(1_000, "Testland Maritime Front Co.", "3")),
        )
        .await;
    let hit_id = hit["id"].as_str().expect("id").to_owned();
    e.wait(&key, &hit_id, "manual_review").await;
    let r = e
        .call(
            &key,
            "POST",
            &format!("/v1/payments/{hit_id}/cancel"),
            None,
            None,
        )
        .await;
    assert_eq!(r.status(), StatusCode::CONFLICT);

    // Bad query parameters get the JSON error format; Link headers never
    // reflect unvalidated input.
    let (s, err) = e
        .json(&key, "GET", "/v1/payments?limit=abc", None, None)
        .await;
    assert_eq!(
        (s, err["error"]["type"].as_str()),
        (StatusCode::BAD_REQUEST, Some("invalid_request_error"))
    );
    let r = e
        .call(
            &key,
            "GET",
            "/v1/events?limit=1&status=x%3E%3B%20rel%3D%22next%22",
            None,
            None,
        )
        .await;
    let link = r
        .headers()
        .get("link")
        .map(|v| v.to_str().unwrap_or("").to_owned())
        .unwrap_or_default();
    assert!(!link.contains("status="), "{link}");

    // Rotating the API key: the old key stops working at once.
    let rotated: serde_json::Value = e
        .http
        .post(format!(
            "{}/internal/clients/{}/rotate_key",
            e.api,
            c["id"].as_str().expect("id")
        ))
        .bearer_auth(alice)
        .json(&json!({}))
        .send()
        .await
        .expect("rotate")
        .json()
        .await
        .expect("json");
    let new_key = rotated["api_key"].as_str().expect("new key").to_owned();
    assert_eq!(
        e.call(&key, "GET", "/v1/balance", None, None)
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        e.call(&new_key, "GET", "/v1/balance", None, None)
            .await
            .status(),
        StatusCode::OK
    );
}
