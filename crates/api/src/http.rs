//! HTTP API.
//!
//! Conventions: resource-oriented JSON, prefixed IDs, integer minor units,
//! `Idempotency-Key` on every money-moving POST (stored response replayed on
//! retry, `409` if reused with a different body), cursor pagination
//! (`limit`, `starting_after`), `expand[]=events` on payments, structured
//! errors, a `Tessera-Version` header, and a `Request-Id` on every response.
//!
//! `/v1/*` is the client API (secret-key bearer auth). `/internal/*` is for
//! operations and the Fedwire connection (admin token).

use crate::reconcile;
use crate::AppState;
use axum::body::Bytes;
use axum::extract::{FromRequestParts, Path, Query, State};
use axum::http::request::Parts;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use ledger_core::{AccountId, PaymentId, PaymentStatus, Rail as RailKind};
use rails::calendar;
use rails::iso20022::{valid_aba, Pacs008};
use rails::Beneficiary;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use store::inbound::InboundWire;
use store::model::{error_json, Client, NewPayment};
use store::payments::{IdemRequest, Patch};
use store::{sha256_hex, StoreError};

pub const API_VERSION: &str = "2026-12-01";
const MAX_AMOUNT: i64 = 10_000_000_000_000; // $100bn in cents: a sanity bound, not a limit

// ------------------------------------------------------------------ errors

#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    body: Value,
}

impl ApiError {
    pub fn new(
        status: StatusCode,
        kind: &'static str,
        code: &'static str,
        message: impl Into<String>,
        param: Option<&'static str>,
    ) -> Self {
        Self {
            status,
            body: error_json(kind, code, message, param),
        }
    }

    fn invalid(code: &'static str, message: impl Into<String>, param: &'static str) -> Self {
        Self::new(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            code,
            message,
            Some(param),
        )
    }

    fn not_found(what: &str) -> Self {
        Self::new(
            StatusCode::NOT_FOUND,
            "invalid_request_error",
            "resource_missing",
            format!("No such {what}."),
            None,
        )
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.status, Json(self.body)).into_response()
    }
}

impl From<StoreError> for ApiError {
    fn from(e: StoreError) -> Self {
        match e {
            StoreError::NotFound => ApiError::not_found("object"),
            StoreError::IdempotencyMismatch => ApiError::new(
                StatusCode::CONFLICT,
                "idempotency_error",
                "idempotency_key_reused",
                "This Idempotency-Key was used with a different request. Use a new key for a new request.",
                None,
            ),
            StoreError::IdempotencyInProgress => ApiError::new(
                StatusCode::CONFLICT,
                "idempotency_error",
                "request_in_progress",
                "A request with this Idempotency-Key is still being processed. Retry shortly.",
                None,
            ),
            StoreError::Transition(t) => ApiError::new(
                StatusCode::CONFLICT,
                "invalid_request_error",
                "invalid_state",
                format!(
                    "This payment is {} and cannot become {}.",
                    t.from.as_str(),
                    t.to.as_str()
                ),
                None,
            ),
            StoreError::Invalid(m) => ApiError::new(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                "invalid_request",
                m,
                None,
            ),
            other => {
                tracing::error!(error = %other, "internal error");
                ApiError::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "api_error",
                    "internal_error",
                    "Something went wrong on our side. It is safe to retry with the same Idempotency-Key.",
                    None,
                )
            }
        }
    }
}

type ApiResult<T> = Result<T, ApiError>;

// -------------------------------------------------------------------- auth

/// A client authenticated by its secret key (`Authorization: Bearer sk_...`).
pub struct Authed(pub Client);

impl FromRequestParts<AppState> for Authed {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, st: &AppState) -> Result<Self, Self::Rejection> {
        let unauthorized = || {
            ApiError::new(
                StatusCode::UNAUTHORIZED,
                "authentication_error",
                "invalid_api_key",
                "Provide a valid secret key as `Authorization: Bearer sk_...`.",
                None,
            )
        };
        let key = parts
            .headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .ok_or_else(unauthorized)?;
        st.store
            .authenticate(key)
            .await?
            .map(Authed)
            .ok_or_else(unauthorized)
    }
}

/// Operations staff or the Fedwire connection (`Authorization: Bearer <admin token>`).
pub struct Admin;

impl FromRequestParts<AppState> for Admin {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, st: &AppState) -> Result<Self, Self::Rejection> {
        let given = parts
            .headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .unwrap_or("");
        // Compare digests so the comparison time does not depend on the token.
        if sha256_hex(given.as_bytes()) == sha256_hex(st.admin_token.as_bytes()) {
            Ok(Admin)
        } else {
            Err(ApiError::new(
                StatusCode::UNAUTHORIZED,
                "authentication_error",
                "invalid_admin_token",
                "Admin token required.",
                None,
            ))
        }
    }
}

// --------------------------------------------------------------- helpers

/// Sort object keys recursively so the request hash does not depend on key order.
fn canonical(v: &Value) -> Value {
    match v {
        Value::Object(m) => {
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort();
            let mut out = Map::new();
            for k in keys {
                out.insert(k.clone(), canonical(&m[k]));
            }
            Value::Object(out)
        }
        Value::Array(a) => Value::Array(a.iter().map(canonical).collect()),
        other => other.clone(),
    }
}

fn idempotency_key(headers: &HeaderMap) -> ApiResult<String> {
    let key = headers
        .get("idempotency-key")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .unwrap_or("");
    if key.is_empty() || key.len() > 255 {
        return Err(ApiError::invalid(
            "idempotency_key_required",
            "Money-moving requests need an Idempotency-Key header (1-255 characters). \
             Reuse the same key when retrying.",
            "Idempotency-Key",
        ));
    }
    Ok(key.to_owned())
}

#[derive(Deserialize, Default)]
pub struct ListParams {
    limit: Option<usize>,
    starting_after: Option<String>,
    status: Option<String>,
}

impl ListParams {
    fn limit(&self) -> ApiResult<usize> {
        match self.limit {
            None => Ok(10),
            Some(n) if (1..=100).contains(&n) => Ok(n),
            Some(_) => Err(ApiError::invalid(
                "parameter_invalid",
                "limit must be between 1 and 100",
                "limit",
            )),
        }
    }
}

fn str_field<'a>(o: &'a Map<String, Value>, k: &str) -> Option<&'a str> {
    o.get(k).and_then(Value::as_str).map(str::trim)
}

/// Validate a create-payment body. Errors name the offending parameter.
pub fn parse_new_payment(v: &Value) -> ApiResult<NewPayment> {
    let o = v.as_object().ok_or_else(|| {
        ApiError::invalid(
            "invalid_body",
            "Request body must be a JSON object.",
            "body",
        )
    })?;
    let amount = o
        .get("amount")
        .and_then(Value::as_i64)
        .filter(|a| *a > 0 && *a <= MAX_AMOUNT)
        .ok_or_else(|| {
            ApiError::invalid(
                "parameter_invalid",
                "amount must be a positive integer number of cents (e.g. 1050 for $10.50).",
                "amount",
            )
        })?;
    match str_field(o, "currency") {
        Some(c) if c.eq_ignore_ascii_case("usd") => {}
        _ => {
            return Err(ApiError::invalid(
                "parameter_invalid",
                "currency must be \"usd\". Client balances are held in USD; choose the payout rail with `rail`.",
                "currency",
            ))
        }
    }
    let rail = str_field(o, "rail")
        .and_then(RailKind::parse)
        .ok_or_else(|| {
            ApiError::invalid(
                "parameter_invalid",
                "rail must be \"fedwire\" or \"base_usdc\".",
                "rail",
            )
        })?;
    let b = o
        .get("beneficiary")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            ApiError::invalid(
                "parameter_missing",
                "beneficiary is required.",
                "beneficiary",
            )
        })?;
    let name = str_field(b, "name")
        .filter(|n| !n.is_empty() && n.len() <= 140)
        .ok_or_else(|| {
            ApiError::invalid(
                "parameter_invalid",
                "beneficiary.name is required (max 140 characters).",
                "beneficiary.name",
            )
        })?
        .to_owned();
    let beneficiary = match rail {
        RailKind::Fedwire => {
            let routing = str_field(b, "routing_number")
                .filter(|r| valid_aba(r))
                .ok_or_else(|| {
                    ApiError::invalid(
                        "parameter_invalid",
                        "beneficiary.routing_number must be a valid 9-digit ABA routing number.",
                        "beneficiary.routing_number",
                    )
                })?;
            let account = str_field(b, "account_number")
                .filter(|a| {
                    (1..=17).contains(&a.len()) && a.chars().all(|c| c.is_ascii_alphanumeric())
                })
                .ok_or_else(|| {
                    ApiError::invalid(
                        "parameter_invalid",
                        "beneficiary.account_number must be 1-17 letters or digits.",
                        "beneficiary.account_number",
                    )
                })?;
            Beneficiary::BankAccount {
                name,
                routing_number: routing.to_owned(),
                account_number: account.to_owned(),
            }
        }
        RailKind::BaseUsdc => {
            let address = str_field(b, "address")
                .filter(|a| {
                    a.len() == 42
                        && a.starts_with("0x")
                        && a[2..].chars().all(|c| c.is_ascii_hexdigit())
                })
                .ok_or_else(|| {
                    ApiError::invalid(
                        "parameter_invalid",
                        "beneficiary.address must be a 0x-prefixed 20-byte hex address.",
                        "beneficiary.address",
                    )
                })?;
            Beneficiary::Wallet {
                name,
                address: address.to_owned(),
            }
        }
    };
    let description = match o.get("description") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.len() <= 500 => Some(s.clone()),
        Some(_) => {
            return Err(ApiError::invalid(
                "parameter_invalid",
                "description must be a string of at most 500 characters.",
                "description",
            ))
        }
    };
    let metadata = match o.get("metadata") {
        None | Some(Value::Null) => json!({}),
        Some(Value::Object(m))
            if m.len() <= 20
                && m.iter().all(|(k, v)| {
                    k.len() <= 40 && v.as_str().is_some_and(|s| s.len() <= 500)
                }) =>
        {
            Value::Object(m.clone())
        }
        Some(_) => {
            return Err(ApiError::invalid(
                "parameter_invalid",
                "metadata must be an object of up to 20 string values (keys up to 40, values up to 500 characters).",
                "metadata",
            ))
        }
    };
    Ok(NewPayment {
        amount,
        rail,
        beneficiary,
        description,
        metadata,
    })
}

fn payment_id(s: &str) -> ApiResult<PaymentId> {
    PaymentId::parse(s).ok_or_else(|| ApiError::not_found("payment"))
}

// ------------------------------------------------------------ client API

async fn create_payment(
    State(st): State<AppState>,
    Authed(client): Authed,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<Response> {
    let key = idempotency_key(&headers)?;
    let value: Value = serde_json::from_slice(&body).map_err(|e| {
        ApiError::invalid(
            "invalid_json",
            format!("Body is not valid JSON: {e}"),
            "body",
        )
    })?;
    let req = parse_new_payment(&value)?;
    if st.rails.get(req.rail).is_none() {
        return Err(ApiError::invalid(
            "rail_unavailable",
            format!(
                "The {} rail is not enabled on this deployment.",
                req.rail.as_str()
            ),
            "rail",
        ));
    }
    let canonical_body = serde_json::to_vec(&canonical(&value))
        .map_err(|e| ApiError::invalid("invalid_json", e.to_string(), "body"))?;
    let hash = sha256_hex(&canonical_body);
    let stored = st
        .store
        .create_payment(
            &client,
            IdemRequest {
                key: &key,
                method: "POST",
                path: "/v1/payments",
                hash: &hash,
            },
            &req,
        )
        .await?;
    let status = StatusCode::from_u16(stored.status).unwrap_or(StatusCode::OK);
    let mut resp = (status, Json(stored.body)).into_response();
    if stored.replayed {
        resp.headers_mut()
            .insert("idempotent-replayed", HeaderValue::from_static("true"));
    }
    Ok(resp)
}

async fn get_payment(
    State(st): State<AppState>,
    Authed(client): Authed,
    Path(id): Path<String>,
    Query(params): Query<Vec<(String, String)>>,
) -> ApiResult<Json<Value>> {
    let expand = params
        .iter()
        .any(|(k, v)| (k == "expand[]" || k == "expand") && v == "events");
    let p = st
        .store
        .payment(Some(&client.id), &payment_id(&id)?, expand)
        .await
        .map_err(|e| match e {
            StoreError::NotFound => ApiError::not_found("payment"),
            e => e.into(),
        })?;
    Ok(Json(json!(p)))
}

async fn list_payments(
    State(st): State<AppState>,
    Authed(client): Authed,
    Query(q): Query<ListParams>,
) -> ApiResult<Json<Value>> {
    let after = q.starting_after.as_deref().map(payment_id).transpose()?;
    let status =
        match q.status.as_deref() {
            None => None,
            Some(s) => Some(PaymentStatus::parse(s).ok_or_else(|| {
                ApiError::invalid("parameter_invalid", "unknown status", "status")
            })?),
        };
    Ok(Json(json!(
        st.store
            .list_payments(&client.id, q.limit()?, after.as_ref(), status)
            .await?
    )))
}

async fn cancel_payment(
    State(st): State<AppState>,
    Authed(client): Authed,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let p = st
        .store
        .cancel(&client.id, &payment_id(&id)?)
        .await
        .map_err(|e| match e {
            StoreError::NotFound => ApiError::not_found("payment"),
            StoreError::Transition(t) => ApiError::new(
                StatusCode::CONFLICT,
                "invalid_request_error",
                "payment_not_cancelable",
                format!(
                    "A {} payment can no longer be canceled: it has been handed to the rail.",
                    t.from.as_str()
                ),
                None,
            ),
            e => e.into(),
        })?;
    Ok(Json(json!(p)))
}

async fn balance(State(st): State<AppState>, Authed(client): Authed) -> ApiResult<Json<Value>> {
    Ok(Json(json!(st.store.balance(&client.id).await?)))
}

async fn balance_transactions(
    State(st): State<AppState>,
    Authed(client): Authed,
    Query(q): Query<ListParams>,
) -> ApiResult<Json<Value>> {
    Ok(Json(json!(
        st.store
            .balance_transactions(&client.id, q.limit()?, q.starting_after.as_deref())
            .await?
    )))
}

async fn events(
    State(st): State<AppState>,
    Authed(client): Authed,
    Query(q): Query<ListParams>,
) -> ApiResult<Json<Value>> {
    Ok(Json(json!(
        st.store
            .events(&client.id, q.limit()?, q.starting_after.as_deref())
            .await?
    )))
}

async fn account(Authed(client): Authed, State(st): State<AppState>) -> Json<Value> {
    Json(json!({
        "id": client.id,
        "object": "account",
        "name": client.name,
        "account_number": client.account_number,
        "routing_number": st.store.routing_number,
        "review_threshold": client.review_threshold,
    }))
}

// ---------------------------------------------------------- internal API

#[derive(Deserialize)]
struct NewClientReq {
    name: String,
    webhook_url: Option<String>,
    review_threshold: Option<i64>,
}

async fn create_client(
    State(st): State<AppState>,
    _: Admin,
    Json(req): Json<NewClientReq>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    if req.review_threshold.is_some_and(|t| t <= 0) {
        return Err(ApiError::invalid(
            "parameter_invalid",
            "review_threshold must be positive",
            "review_threshold",
        ));
    }
    let c = st
        .store
        .create_client(&req.name, req.webhook_url.as_deref(), req.review_threshold)
        .await?;
    Ok((StatusCode::CREATED, Json(json!(c))))
}

/// The Fed delivers an inbound customer transfer (pacs.008). The money has
/// already settled into our master account; this records whose it is.
async fn fedwire_inbound(
    State(st): State<AppState>,
    _: Admin,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    let text = std::str::from_utf8(&body)
        .map_err(|_| ApiError::invalid("invalid_body", "body must be UTF-8 XML", "body"))?;
    let msg = Pacs008::from_xml(text)
        .map_err(|e| ApiError::invalid("invalid_message", e.to_string(), "body"))?;
    let amount = msg
        .amount_minor()
        .map_err(|e| ApiError::invalid("invalid_message", e.to_string(), "IntrBkSttlmAmt"))?;
    let tx = msg.tx();
    let originator = tx.dbtr.nm.clone();
    let screen = match st.sanctions.screen_name(&originator) {
        screening::Decision::Clear => None,
        screening::Decision::PotentialMatch { hits } => Some(format!(
            "originator potential match: {}",
            hits.iter()
                .map(|h| format!("{} ({:.2})", h.listed_name, h.score))
                .collect::<Vec<_>>()
                .join(", ")
        )),
    };
    let (rec, duplicate) = st
        .store
        .receive_inbound_wire(
            &InboundWire {
                imad: msg.transfer.grp_hdr.msg_id.clone(),
                amount,
                beneficiary_account_number: tx.cdtr_acct.as_str().to_owned(),
                beneficiary_name: tx.cdtr.nm.clone(),
                originator_name: originator,
                raw: json!({ "pacs008": text }),
            },
            screen,
        )
        .await?;
    Ok(Json(
        json!({ "inbound_transfer": rec, "duplicate": duplicate }),
    ))
}

async fn review_queue(State(st): State<AppState>, _: Admin) -> ApiResult<Json<Value>> {
    Ok(Json(json!({
        "payments": st.store.review_queue(100).await?,
        "inbound_transfers": st.store.inbound_needing_action().await?,
    })))
}

#[derive(Deserialize)]
struct ReviewReq {
    decision: String,
    reviewer: String,
    note: Option<String>,
}

/// A compliance reviewer decides a payment held for manual review. The
/// decision and reviewer are recorded in the payment's audit trail.
async fn review_payment(
    State(st): State<AppState>,
    _: Admin,
    Path(id): Path<String>,
    Json(req): Json<ReviewReq>,
) -> ApiResult<Json<Value>> {
    if req.reviewer.trim().is_empty() {
        return Err(ApiError::invalid(
            "parameter_missing",
            "reviewer is required",
            "reviewer",
        ));
    }
    let id = payment_id(&id)?;
    let current = st.store.payment(None, &id, false).await?;
    if current.status != PaymentStatus::ManualReview {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "invalid_request_error",
            "invalid_state",
            format!(
                "Payment is {}, not in manual review.",
                current.status.as_str()
            ),
            None,
        ));
    }
    let (to, patch) = match req.decision.as_str() {
        "approve" => (
            PaymentStatus::Approved,
            Patch {
                value_date: (current.rail == RailKind::Fedwire)
                    .then(|| calendar::value_date(chrono::Utc::now(), st.hours)),
                ..Patch::default()
            },
        ),
        "block" => (
            PaymentStatus::Blocked,
            Patch {
                failure: Some((
                    "compliance_block".into(),
                    "Blocked after compliance review.".into(),
                )),
                ..Patch::default()
            },
        ),
        _ => {
            return Err(ApiError::invalid(
                "parameter_invalid",
                "decision must be \"approve\" or \"block\"",
                "decision",
            ))
        }
    };
    let actor = format!("reviewer:{}", req.reviewer.trim());
    let p = st
        .store
        .transition(&id, to, &actor, req.note.as_deref(), &patch)
        .await?;
    Ok(Json(json!(p)))
}

#[derive(Deserialize)]
struct ResolveReq {
    reviewer: String,
    client: Option<String>,
}

async fn release_inbound(
    State(st): State<AppState>,
    _: Admin,
    Path(id): Path<String>,
    Json(req): Json<ResolveReq>,
) -> ApiResult<Json<Value>> {
    Ok(Json(json!(
        st.store.release_inbound(&id, &req.reviewer).await?
    )))
}

async fn assign_inbound(
    State(st): State<AppState>,
    _: Admin,
    Path(id): Path<String>,
    Json(req): Json<ResolveReq>,
) -> ApiResult<Json<Value>> {
    let client = req
        .client
        .as_deref()
        .and_then(AccountId::parse)
        .ok_or_else(|| ApiError::invalid("parameter_missing", "client is required", "client"))?;
    Ok(Json(json!(
        st.store.assign_inbound(&id, &client, &req.reviewer).await?
    )))
}

async fn invariants(State(st): State<AppState>, _: Admin) -> ApiResult<Json<Value>> {
    let v = st.store.check_invariants().await?;
    Ok(Json(json!({ "healthy": v.is_empty(), "violations": v })))
}

async fn reconciliation(State(st): State<AppState>, _: Admin) -> ApiResult<Json<Value>> {
    Ok(Json(json!(reconcile::run(&st).await?)))
}

#[derive(Deserialize)]
struct TreasuryReq {
    /// USDC base units (6 decimals).
    units: i64,
    note: Option<String>,
}

async fn fund_treasury(
    State(st): State<AppState>,
    _: Admin,
    Json(req): Json<TreasuryReq>,
) -> ApiResult<Json<Value>> {
    st.store
        .fund_usdc_treasury(req.units, req.note.as_deref().unwrap_or("opening float"))
        .await?;
    Ok(Json(json!({ "funded_units": req.units })))
}

// ---------------------------------------------------------------- router

async fn headers_mw(req: axum::extract::Request, next: Next) -> Response {
    let request_id = format!("req_{}", store::new_suffix());
    let method = req.method().clone();
    let path = req.uri().path().to_owned();
    let mut resp = next.run(req).await;
    tracing::info!(%request_id, %method, %path, status = resp.status().as_u16(), "request");
    let h = resp.headers_mut();
    h.insert("tessera-version", HeaderValue::from_static(API_VERSION));
    if let Ok(v) = HeaderValue::from_str(&request_id) {
        h.insert("request-id", v);
    }
    resp
}

pub fn router(st: AppState) -> Router {
    Router::new()
        .route("/health", get(|| async { "ok" }))
        .route("/v1/account", get(account))
        .route("/v1/payments", post(create_payment).get(list_payments))
        .route("/v1/payments/{id}", get(get_payment))
        .route("/v1/payments/{id}/cancel", post(cancel_payment))
        .route("/v1/balance", get(balance))
        .route("/v1/balance_transactions", get(balance_transactions))
        .route("/v1/events", get(events))
        .route("/internal/clients", post(create_client))
        .route("/internal/fedwire/inbound", post(fedwire_inbound))
        .route("/internal/review_queue", get(review_queue))
        .route("/internal/payments/{id}/review", post(review_payment))
        .route("/internal/inbound/{id}/release", post(release_inbound))
        .route("/internal/inbound/{id}/assign", post(assign_inbound))
        .route("/internal/invariants", get(invariants))
        .route("/internal/reconciliation", get(reconciliation))
        .route("/internal/treasury/usdc", post(fund_treasury))
        .layer(middleware::from_fn(headers_mw))
        .with_state(st)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_ignores_key_order() {
        let a: Value =
            serde_json::from_str(r#"{"b":1,"a":{"y":2,"x":[{"q":1,"p":2}]}}"#).expect("a");
        let b: Value =
            serde_json::from_str(r#"{"a":{"x":[{"p":2,"q":1}],"y":2},"b":1}"#).expect("b");
        assert_eq!(
            serde_json::to_vec(&canonical(&a)).expect("a"),
            serde_json::to_vec(&canonical(&b)).expect("b")
        );
    }

    #[test]
    fn validates_payment_bodies() {
        let ok = json!({"amount": 1050, "currency": "usd", "rail": "fedwire",
            "beneficiary": {"name": "Acme", "routing_number": "026009593", "account_number": "12345"}});
        assert!(parse_new_payment(&ok).is_ok());
        for (bad, param) in [
            (
                json!({"amount": 10.5, "currency": "usd", "rail": "fedwire"}),
                "amount",
            ),
            (
                json!({"amount": -1, "currency": "usd", "rail": "fedwire"}),
                "amount",
            ),
            (
                json!({"amount": 1, "currency": "eur", "rail": "fedwire"}),
                "currency",
            ),
            (
                json!({"amount": 1, "currency": "usd", "rail": "ach"}),
                "rail",
            ),
            (
                json!({"amount": 1, "currency": "usd", "rail": "fedwire",
                "beneficiary": {"name": "A", "routing_number": "123456789", "account_number": "1"}}),
                "beneficiary.routing_number",
            ),
            (
                json!({"amount": 1, "currency": "usd", "rail": "base_usdc",
                "beneficiary": {"name": "A", "address": "0x123"}}),
                "beneficiary.address",
            ),
        ] {
            let err = parse_new_payment(&bad).expect_err("should fail");
            assert_eq!(err.body["error"]["param"], param, "{bad}");
        }
    }
}
