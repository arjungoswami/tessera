//! Fedwire Funds Service simulator.
//!
//! Stands in for the Fed so the payment core can be exercised end to end. It
//! runs as its own process, so its records survive a crash of the core, as
//! the real Fed's would. It models what matters for correctness:
//!
//! - **Finality.** An accepted customer transfer (pacs.008) settles at once
//!   and is never reversed. The response is a pacs.002 with `ACSC` and an IMAD.
//! - **Dedupe.** A message ID seen before returns the original status report
//!   and moves no money. This is what makes a resend with the *same* ID safe.
//! - **Status queries.** pacs.028 for a message returns its pacs.002, or 404
//!   if the simulator never processed it.
//! - **Faults.** Refuse before processing (503), or process and then lose the
//!   response (504): the "did my wire go out?" case. Rates are adjustable at
//!   runtime through `/fedwire/admin/faults`.
//! - **Validation.** Bad ABA checksums are rejected (`RC01`); creditor
//!   accounts starting with `0000` are rejected as unknown (`AC03`), which
//!   gives demos a deterministic rejection.
//! - **Statement.** Every settled debit and credit of our master account, for
//!   end-of-day reconciliation.
//! - **Inbound wires.** `/fedwire/admin/inbound` creates a wire from another
//!   bank and delivers it to the core as a pacs.008.
//! - **Returns.** `/fedwire/returns` accepts a pacs.004 sending an inbound
//!   wire back (full amount, once). `/fedwire/admin/return_outbound` makes a
//!   beneficiary's bank return one of our settled wires, delivered to the
//!   core as a pacs.004 linked to our original message ID.

use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, NaiveDate, Utc};
use rails::calendar::{self, HoursMode};
use rails::iso20022::{valid_aba, CreditTransfer, Pacs002, Pacs004, Pacs008, Pacs028, TxSts};
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct Faults {
    /// Probability a request is refused before processing (503).
    pub fail_before: f64,
    /// Probability a request is processed and then the response is lost (504).
    pub drop_response: f64,
    /// Probability a valid transfer is rejected anyway (`AC03`).
    pub reject: f64,
}

#[derive(Debug, Clone)]
pub struct Config {
    /// ABA routing number of the bank this simulator serves.
    pub bank_routing: String,
    /// Where inbound pacs.008 messages are delivered (the core's endpoint).
    pub bank_inbound_url: String,
    /// Where returns of our settled wires (pacs.004) are delivered.
    pub bank_returns_url: String,
    /// Bearer token for the core's internal endpoints.
    pub bank_token: String,
    pub hours: HoursMode,
    pub seed: u64,
    pub faults: Faults,
}

#[derive(Debug, Clone, Serialize)]
pub struct StatementLine {
    pub imad: String,
    pub message_id: String,
    /// `debit` (money left our master account) or `credit`.
    pub direction: &'static str,
    pub amount: i64,
    pub value_date: NaiveDate,
    pub counterparty: String,
    pub at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
struct Record {
    instr_id: String,
    end_to_end_id: String,
    status: TxSts,
    reason: Option<(String, String)>,
    imad: Option<String>,
}

struct Inner {
    cfg: Config,
    rng: StdRng,
    seq: u64,
    outbound: BTreeMap<String, Record>,
    statement: Vec<StatementLine>,
    /// Inbound IMADs already returned (each can be returned once).
    returned_inbound: BTreeMap<String, String>,
    /// Our settled messages that the beneficiary bank returned: msg -> IMAD.
    returned_outbound: BTreeMap<String, String>,
}

#[derive(Clone)]
pub struct Sim {
    inner: Arc<Mutex<Inner>>,
    http: reqwest::Client,
}

impl Sim {
    pub fn new(cfg: Config) -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner {
                rng: StdRng::seed_from_u64(cfg.seed),
                cfg,
                seq: 0,
                outbound: BTreeMap::new(),
                statement: Vec::new(),
                returned_inbound: BTreeMap::new(),
                returned_outbound: BTreeMap::new(),
            })),
            http: reqwest::Client::new(),
        }
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, Inner>, Response> {
        self.inner
            .lock()
            .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "state poisoned").into_response())
    }
}

impl Inner {
    fn imad(&mut self, now: DateTime<Utc>) -> String {
        self.seq += 1;
        // Input Message Accountability Data: cycle date, source ID, sequence.
        format!("{}TSRASIM1{:06}", now.format("%Y%m%d"), self.seq)
    }
}

fn xml(status: StatusCode, body: String) -> Response {
    (status, [("content-type", "application/xml")], body).into_response()
}

fn report(rec: &Record, now: DateTime<Utc>) -> Response {
    let reason = rec.reason.as_ref().map(|(c, i)| (c.as_str(), i.as_str()));
    let rpt = Pacs002::new(
        &format!("rpt_{}", rec.instr_id),
        now,
        &rec.instr_id,
        &rec.end_to_end_id,
        rec.status,
        reason,
        rec.imad.as_deref(),
    );
    match rpt.to_xml() {
        Ok(x) => xml(StatusCode::OK, x),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

/// `POST /fedwire/messages`: a pacs.008 customer credit transfer.
async fn submit(State(sim): State<Sim>, body: Bytes) -> Response {
    let now = Utc::now();
    let Ok(text) = std::str::from_utf8(&body) else {
        return (StatusCode::BAD_REQUEST, "not utf-8").into_response();
    };
    let msg = match Pacs008::from_xml(text) {
        Ok(m) => m,
        Err(e) => return (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    };
    let mut g = match sim.lock() {
        Ok(g) => g,
        Err(r) => return r,
    };
    let faults = g.cfg.faults;
    if g.rng.gen_bool(faults.fail_before.clamp(0.0, 1.0)) {
        return (StatusCode::SERVICE_UNAVAILABLE, "try again").into_response();
    }

    let tx = msg.tx().clone();
    let instr_id = tx.pmt_id.instr_id.clone();

    // Dedupe: a known message returns its original report, moves nothing.
    if let Some(rec) = g.outbound.get(&instr_id).cloned() {
        return report(&rec, now);
    }

    let value_date: Option<NaiveDate> = tx.intr_bk_sttlm_dt.parse().ok();
    let amount = msg.amount_minor().ok().filter(|a| *a > 0);
    let reject = |code: &str, info: &str| Some((code.to_owned(), info.to_owned()));
    let reason = match (amount, value_date) {
        (None, _) => reject("AM12", "invalid amount"),
        (_, None) => reject("DT01", "invalid settlement date"),
        (_, Some(vd)) if !calendar::can_send(now, vd, g.cfg.hours) => reject(
            "TM01",
            "outside Fedwire operating hours for this value date",
        ),
        _ if !valid_aba(tx.cdtr_agt.routing()) => reject("RC01", "invalid routing number"),
        _ if tx.cdtr_acct.as_str().starts_with("0000") => {
            reject("AC03", "creditor account number invalid")
        }
        _ if g.rng.gen_bool(faults.reject.clamp(0.0, 1.0)) => {
            reject("AC03", "creditor account number invalid")
        }
        _ => None,
    };

    let rec = match (reason, amount, value_date) {
        (None, Some(amount), Some(vd)) => {
            let imad = g.imad(now);
            g.statement.push(StatementLine {
                imad: imad.clone(),
                message_id: instr_id.clone(),
                direction: "debit",
                amount,
                value_date: vd,
                counterparty: tx.cdtr.nm.clone(),
                at: now,
            });
            Record {
                instr_id: instr_id.clone(),
                end_to_end_id: tx.pmt_id.end_to_end_id.clone(),
                status: TxSts::ACSC,
                reason: None,
                imad: Some(imad),
            }
        }
        (reason, _, _) => Record {
            instr_id: instr_id.clone(),
            end_to_end_id: tx.pmt_id.end_to_end_id.clone(),
            status: TxSts::RJCT,
            reason: reason.or_else(|| reject("NARR", "invalid message")),
            imad: None,
        },
    };
    g.outbound.insert(instr_id, rec.clone());

    if g.rng.gen_bool(faults.drop_response.clamp(0.0, 1.0)) {
        // Processed, but the caller never hears back.
        return (StatusCode::GATEWAY_TIMEOUT, "").into_response();
    }
    report(&rec, now)
}

/// `POST /fedwire/status`: a pacs.028 status request.
async fn status(State(sim): State<Sim>, body: Bytes) -> Response {
    let Ok(text) = std::str::from_utf8(&body) else {
        return (StatusCode::BAD_REQUEST, "not utf-8").into_response();
    };
    let req = match Pacs028::from_xml(text) {
        Ok(r) => r,
        Err(e) => return (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    };
    let g = match sim.lock() {
        Ok(g) => g,
        Err(r) => return r,
    };
    match g.outbound.get(&req.request.tx_inf.orgnl_instr_id) {
        Some(rec) => report(rec, Utc::now()),
        None => (StatusCode::NOT_FOUND, "no such message").into_response(),
    }
}

#[derive(Serialize)]
struct Statement {
    account_routing: String,
    lines: Vec<StatementLine>,
    total_debits: i64,
    total_credits: i64,
}

/// `GET /fedwire/statement`: every settled movement on our master account.
async fn statement(State(sim): State<Sim>) -> Response {
    let g = match sim.lock() {
        Ok(g) => g,
        Err(r) => return r,
    };
    let sum = |dir: &str| {
        g.statement
            .iter()
            .filter(|l| l.direction == dir)
            .map(|l| l.amount)
            .sum()
    };
    Json(Statement {
        account_routing: g.cfg.bank_routing.clone(),
        total_debits: sum("debit"),
        total_credits: sum("credit"),
        lines: g.statement.clone(),
    })
    .into_response()
}

async fn get_faults(State(sim): State<Sim>) -> Response {
    match sim.lock() {
        Ok(g) => Json(g.cfg.faults).into_response(),
        Err(r) => r,
    }
}

async fn set_faults(State(sim): State<Sim>, Json(f): Json<Faults>) -> Response {
    match sim.lock() {
        Ok(mut g) => {
            g.cfg.faults = f;
            Json(f).into_response()
        }
        Err(r) => r,
    }
}

#[derive(Deserialize)]
struct InboundRequest {
    /// Minor units (cents).
    amount: i64,
    beneficiary_account_number: String,
    beneficiary_name: String,
    originator_name: String,
    #[serde(default = "default_originator_routing")]
    originator_routing: String,
    #[serde(default)]
    remittance: Option<String>,
}

fn default_originator_routing() -> String {
    "026009593".into()
}

#[derive(Serialize)]
struct InboundResult {
    imad: String,
    delivered: bool,
    bank_status: Option<u16>,
}

/// `POST /fedwire/admin/inbound`: another bank wires money to one of our
/// clients. The Fed settles it into our master account (statement credit)
/// and delivers the pacs.008 to the core. If delivery fails the money has
/// still arrived; reconciliation will flag the missing credit.
async fn inbound(State(sim): State<Sim>, Json(req): Json<InboundRequest>) -> Response {
    if req.amount <= 0 {
        return (StatusCode::BAD_REQUEST, "amount must be positive").into_response();
    }
    let now = Utc::now();
    let (imad, url, token, routing) = {
        let mut g = match sim.lock() {
            Ok(g) => g,
            Err(r) => return r,
        };
        let imad = g.imad(now);
        g.statement.push(StatementLine {
            imad: imad.clone(),
            message_id: imad.clone(),
            direction: "credit",
            amount: req.amount,
            value_date: now.date_naive(),
            counterparty: req.originator_name.clone(),
            at: now,
        });
        (
            imad,
            g.cfg.bank_inbound_url.clone(),
            g.cfg.bank_token.clone(),
            g.cfg.bank_routing.clone(),
        )
    };
    let uetr = rails::fedwire_http::FedwireHttp::uetr(&imad);
    let msg = Pacs008::new(&CreditTransfer {
        message_id: &imad,
        end_to_end_id: &imad,
        uetr: &uetr,
        amount_minor: req.amount,
        value_date: now.date_naive(),
        created: now,
        debtor_name: &req.originator_name,
        debtor_agent_routing: &req.originator_routing,
        creditor_agent_routing: &routing,
        creditor_name: &req.beneficiary_name,
        creditor_account: &req.beneficiary_account_number,
        remittance: req.remittance.as_deref(),
    });
    let body = match msg.to_xml() {
        Ok(b) => b,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    };
    let sent = sim
        .http
        .post(url)
        .bearer_auth(token)
        .header("content-type", "application/xml")
        .body(body)
        .send()
        .await;
    let bank_status = sent.as_ref().ok().map(|r| r.status().as_u16());
    Json(InboundResult {
        imad,
        delivered: bank_status.is_some_and(|s| (200..300).contains(&s)),
        bank_status,
    })
    .into_response()
}

/// `POST /fedwire/returns`: we send an inbound wire back (pacs.004).
async fn returns(State(sim): State<Sim>, body: Bytes) -> Response {
    let now = Utc::now();
    let Ok(text) = std::str::from_utf8(&body) else {
        return (StatusCode::BAD_REQUEST, "not utf-8").into_response();
    };
    let msg = match Pacs004::from_xml(text) {
        Ok(m) => m,
        Err(e) => return (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    };
    let mut g = match sim.lock() {
        Ok(g) => g,
        Err(r) => return r,
    };
    let faults = g.cfg.faults;
    if g.rng.gen_bool(faults.fail_before.clamp(0.0, 1.0)) {
        return (StatusCode::SERVICE_UNAVAILABLE, "try again").into_response();
    }
    let tx = msg.ret.tx_inf.clone();
    if let Some(rec) = g.outbound.get(&tx.rtr_id).cloned() {
        return report(&rec, now);
    }
    let original_amount = g
        .statement
        .iter()
        .find(|l| l.direction == "credit" && l.imad == tx.orgnl_instr_id)
        .map(|l| l.amount);
    let amount = msg.amount_minor().ok();
    let reject = |info: &str| Some(("NARR".to_owned(), info.to_owned()));
    let reason = match (original_amount, amount) {
        (None, _) => reject("original transfer not found"),
        _ if g.returned_inbound.contains_key(&tx.orgnl_instr_id) => reject("already returned"),
        (Some(a), Some(b)) if a != b => reject("only full returns are accepted"),
        (_, None) => reject("invalid amount"),
        _ => None,
    };
    let rec = match (reason, amount) {
        (None, Some(amount)) => {
            let imad = g.imad(now);
            g.statement.push(StatementLine {
                imad: imad.clone(),
                message_id: tx.rtr_id.clone(),
                direction: "debit",
                amount,
                value_date: now.date_naive(),
                counterparty: format!("return of {}", tx.orgnl_instr_id),
                at: now,
            });
            g.returned_inbound
                .insert(tx.orgnl_instr_id.clone(), tx.rtr_id.clone());
            Record {
                instr_id: tx.rtr_id.clone(),
                end_to_end_id: tx.orgnl_instr_id.clone(),
                status: TxSts::ACSC,
                reason: None,
                imad: Some(imad),
            }
        }
        (reason, _) => Record {
            instr_id: tx.rtr_id.clone(),
            end_to_end_id: tx.orgnl_instr_id.clone(),
            status: TxSts::RJCT,
            reason: reason.or_else(|| reject("invalid return")),
            imad: None,
        },
    };
    g.outbound.insert(tx.rtr_id.clone(), rec.clone());
    if g.rng.gen_bool(faults.drop_response.clamp(0.0, 1.0)) {
        return (StatusCode::GATEWAY_TIMEOUT, "").into_response();
    }
    report(&rec, now)
}

#[derive(Deserialize)]
struct ReturnOutboundRequest {
    message_id: String,
    #[serde(default = "default_return_reason")]
    reason: String,
}

fn default_return_reason() -> String {
    "account closed".into()
}

/// `POST /fedwire/admin/return_outbound`: the beneficiary's bank sends one
/// of our settled wires back. Calling it again redelivers the same return.
async fn return_outbound(
    State(sim): State<Sim>,
    Json(req): Json<ReturnOutboundRequest>,
) -> Response {
    let now = Utc::now();
    let (imad, amount, url, token) = {
        let mut g = match sim.lock() {
            Ok(g) => g,
            Err(r) => return r,
        };
        let settled = g
            .outbound
            .get(&req.message_id)
            .is_some_and(|r| r.status == TxSts::ACSC);
        let amount = g
            .statement
            .iter()
            .find(|l| l.direction == "debit" && l.message_id == req.message_id)
            .map(|l| l.amount);
        let Some(amount) = amount.filter(|_| settled) else {
            return (
                StatusCode::NOT_FOUND,
                "no settled wire with that message ID",
            )
                .into_response();
        };
        let imad = match g.returned_outbound.get(&req.message_id).cloned() {
            Some(imad) => imad,
            None => {
                let imad = g.imad(now);
                g.statement.push(StatementLine {
                    imad: imad.clone(),
                    message_id: imad.clone(),
                    direction: "credit",
                    amount,
                    value_date: now.date_naive(),
                    counterparty: format!("return of {}", req.message_id),
                    at: now,
                });
                g.returned_outbound
                    .insert(req.message_id.clone(), imad.clone());
                imad
            }
        };
        (
            imad,
            amount,
            g.cfg.bank_returns_url.clone(),
            g.cfg.bank_token.clone(),
        )
    };
    let msg = Pacs004::new(
        &imad,
        &req.message_id,
        amount,
        now.date_naive(),
        now,
        "AC04",
        &req.reason,
    );
    let body = match msg.to_xml() {
        Ok(b) => b,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    };
    let sent = sim
        .http
        .post(url)
        .bearer_auth(token)
        .header("content-type", "application/xml")
        .body(body)
        .send()
        .await;
    let bank_status = sent.as_ref().ok().map(|r| r.status().as_u16());
    Json(InboundResult {
        imad,
        delivered: bank_status.is_some_and(|s| (200..300).contains(&s)),
        bank_status,
    })
    .into_response()
}

pub fn app(sim: Sim) -> Router {
    Router::new()
        .route("/health", get(|| async { "ok" }))
        .route("/fedwire/messages", post(submit))
        .route("/fedwire/status", post(status))
        .route("/fedwire/statement", get(statement))
        .route("/fedwire/admin/faults", get(get_faults).post(set_faults))
        .route("/fedwire/admin/inbound", post(inbound))
        .route("/fedwire/returns", post(returns))
        .route("/fedwire/admin/return_outbound", post(return_outbound))
        .with_state(sim)
}
