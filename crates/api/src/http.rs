//! HTTP API.
//!
//! Conventions (see docs/api.md):
//! - Resource-oriented JSON, prefixed IDs, integer minor units, `metadata`.
//! - `Idempotency-Key` required on every POST that creates something; the
//!   stored response is replayed on retry (`Idempotent-Replayed: true`), a
//!   different body under the same key is `409`, a concurrent duplicate is
//!   `409 request_in_progress`. State-changing POSTs on an existing resource
//!   (cancel, review, release) are idempotent by meaning: repeating one that
//!   already took effect returns the resource unchanged.
//! - Optimistic concurrency: payments carry an `ETag`; `If-Match` on cancel
//!   and review makes them conditional (`412` if it changed).
//! - Cursor pagination: `limit` (1-100, default 10), `starting_after` or
//!   `ending_before`, `has_more`, `url`, and RFC 8288 `Link` headers.
//! - Errors: `{"error": {type, code, message, param, request_id}}`.
//! - `Tessera-Version` (requests may pin it; unknown versions are `400`),
//!   `Request-Id` and `X-RateLimit-*` on every response; `429` with
//!   `Retry-After` when over the limit.
//!
//! `/v1/*` is the client API (secret-key bearer auth). `/internal/*` is for
//! operations and the Fedwire connection (admin token).

use crate::{metrics, reconcile, AppState};
use axum::body::{to_bytes, Body, Bytes};
use axum::extract::rejection::QueryRejection;
use axum::extract::{FromRequestParts, Path, Query, State};
use axum::http::request::Parts;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use ledger_core::{AccountId, PaymentId, PaymentStatus, Rail as RailKind};
use rails::calendar;
use rails::iso20022::{valid_aba, Pacs004, Pacs008};
use rails::Beneficiary;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use store::idempotency::{IdemRequest, Stored};
use store::inbound::{InboundWire, ScreenResult};
use store::model::{error_json, Client, Direction, List, NewPayment};
use store::payments::{Review, ReviewDecision};
use store::{sha256_hex, StoreError};

pub const API_VERSION: &str = "2026-12-01";
/// Versions a request may pin with `Tessera-Version`.
pub const SUPPORTED_VERSIONS: &[&str] = &[API_VERSION];
const MAX_AMOUNT: i64 = 10_000_000_000_000; // $100bn in cents: a sanity bound, not a limit
const INTERNAL_SCOPE: &str = "internal";

// ------------------------------------------------------------------ errors

#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    body: Value,
    headers: Vec<(&'static str, String)>,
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
            headers: Vec::new(),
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

    fn conflict(code: &'static str, message: impl Into<String>) -> Self {
        Self::new(
            StatusCode::CONFLICT,
            "invalid_request_error",
            code,
            message,
            None,
        )
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut r = (self.status, Json(self.body)).into_response();
        for (k, v) in self.headers {
            if let Ok(v) = HeaderValue::from_str(&v) {
                r.headers_mut().insert(k, v);
            }
        }
        r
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
            StoreError::Transition(t) => ApiError::conflict(
                "invalid_state",
                format!("This payment is {} and cannot become {}.", t.from.as_str(), t.to.as_str()),
            ),
            StoreError::PreconditionFailed { current } => {
                let mut err = ApiError::new(
                    StatusCode::PRECONDITION_FAILED,
                    "invalid_request_error",
                    "precondition_failed",
                    "The resource changed since you read it (If-Match). Fetch it again and retry.",
                    None,
                );
                err.headers.push(("etag", etag(current)));
                err
            }
            StoreError::CounterpartyNotPayable => ApiError::conflict(
                "counterparty_not_payable",
                "This counterparty is not active or is blocked.",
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

fn bearer(parts: &Parts) -> Option<&str> {
    parts
        .headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
}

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
        let key = bearer(parts).ok_or_else(unauthorized)?;
        st.store
            .authenticate(key)
            .await?
            .map(Authed)
            .ok_or_else(unauthorized)
    }
}

/// Operations staff or the Fedwire connection (`Authorization: Bearer <admin token>`).
pub struct Admin;

pub(crate) type HttpResult<T> = ApiResult<T>;

impl FromRequestParts<AppState> for Admin {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, st: &AppState) -> Result<Self, Self::Rejection> {
        if token_matches(bearer(parts), &st.admin_token) {
            Ok(Admin)
        } else {
            Err(unauthorized("Admin token required."))
        }
    }
}

fn unauthorized(message: &str) -> ApiError {
    ApiError::new(
        StatusCode::UNAUTHORIZED,
        "authentication_error",
        "invalid_token",
        message,
        None,
    )
}

/// Compare a presented token with an expected one. Digests are compared so
/// the time taken does not depend on how much of the token is right, and a
/// missing or empty token never matches.
fn token_matches(given: Option<&str>, expected: &str) -> bool {
    match given {
        Some(g) if !g.is_empty() && !expected.is_empty() => {
            sha256_hex(g.as_bytes()) == sha256_hex(expected.as_bytes())
        }
        _ => false,
    }
}

/// The Fed connection. Uses its own token when one is configured.
pub struct FedChannel;

impl FromRequestParts<AppState> for FedChannel {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, st: &AppState) -> Result<Self, Self::Rejection> {
        let expected = st.fed_token.as_deref().unwrap_or(&st.admin_token);
        if token_matches(bearer(parts), expected) {
            Ok(FedChannel)
        } else {
            Err(unauthorized("Fed connection token required."))
        }
    }
}

/// A metrics scraper: its own read-only token, or the admin token.
pub struct MetricsReader;

impl FromRequestParts<AppState> for MetricsReader {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, st: &AppState) -> Result<Self, Self::Rejection> {
        let given = bearer(parts);
        let ok = token_matches(given, &st.admin_token)
            || st
                .metrics_token
                .as_deref()
                .is_some_and(|t| token_matches(given, t));
        if ok {
            Ok(MetricsReader)
        } else {
            Err(unauthorized("Metrics token required."))
        }
    }
}

/// A person making a compliance decision. With reviewer tokens configured,
/// their name comes from their token, so one person cannot pose as two
/// reviewers. Without them (demo mode), the admin token is required and the
/// name is taken from the request body.
pub struct Reviewer(Option<String>);

impl Reviewer {
    fn name(&self, from_body: &str) -> ApiResult<String> {
        match &self.0 {
            Some(n) => Ok(n.clone()),
            None => {
                let n = from_body.trim();
                if n.is_empty() || n.len() > 200 || n.chars().any(char::is_control) {
                    return Err(ApiError::invalid(
                        "parameter_missing",
                        "reviewer is required",
                        "reviewer",
                    ));
                }
                Ok(n.to_owned())
            }
        }
    }
}

impl FromRequestParts<AppState> for Reviewer {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, st: &AppState) -> Result<Self, Self::Rejection> {
        let given = bearer(parts);
        if st.reviewer_tokens.is_empty() {
            return if token_matches(given, &st.admin_token) {
                Ok(Reviewer(None))
            } else {
                Err(unauthorized("Admin token required."))
            };
        }
        st.reviewer_tokens
            .iter()
            .find(|(_, t)| token_matches(given, t))
            .map(|(n, _)| Reviewer(Some(n.clone())))
            .ok_or_else(|| unauthorized("A reviewer token is required for this decision."))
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

fn request_hash(v: &Value) -> ApiResult<String> {
    serde_json::to_vec(&canonical(v))
        .map(|b| sha256_hex(&b))
        .map_err(|e| ApiError::invalid("invalid_json", e.to_string(), "body"))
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
            "Requests that create something need an Idempotency-Key header (1-255 characters, \
             e.g. a random UUID; never personal data). Reuse the same key when retrying.",
            "Idempotency-Key",
        ));
    }
    Ok(key.to_owned())
}

/// Parse a JSON body into `T`, with errors in the API's error format.
fn parse_json<T: DeserializeOwned>(body: &Bytes) -> ApiResult<T> {
    serde_json::from_slice(body).map_err(|e| {
        ApiError::invalid(
            "invalid_body",
            format!("The request body is not valid: {e}"),
            "body",
        )
    })
}

/// Query parameters for lists, with errors in the API's error format.
fn list_params(q: Result<Query<ListParams>, QueryRejection>) -> ApiResult<ListParams> {
    q.map(|Query(p)| p).map_err(|e| {
        ApiError::invalid(
            "parameter_invalid",
            format!("Invalid query parameters: {}", e.body_text()),
            "query",
        )
    })
}

pub(crate) fn json_body(body: &Bytes) -> ApiResult<Value> {
    serde_json::from_slice(body).map_err(|e| {
        ApiError::invalid(
            "invalid_json",
            format!("Body is not valid JSON: {e}"),
            "body",
        )
    })
}

fn stored_response(s: Stored) -> Response {
    let status = StatusCode::from_u16(s.status).unwrap_or(StatusCode::OK);
    let mut resp = (status, Json(s.body)).into_response();
    if s.replayed {
        resp.headers_mut()
            .insert("idempotent-replayed", HeaderValue::from_static("true"));
    }
    resp
}

fn etag(version: i64) -> String {
    format!("\"{version}\"")
}

/// `If-Match: "7"` (also accepts `W/"7"` and a bare `7`).
fn if_match(headers: &HeaderMap) -> ApiResult<Option<i64>> {
    let Some(v) = headers.get(header::IF_MATCH) else {
        return Ok(None);
    };
    let s = v.to_str().unwrap_or("").trim();
    let s = s.strip_prefix("W/").unwrap_or(s).trim_matches('"');
    s.parse::<i64>().map(Some).map_err(|_| {
        ApiError::invalid(
            "parameter_invalid",
            "If-Match must be an ETag from this API.",
            "If-Match",
        )
    })
}

#[derive(Deserialize, Default)]
pub struct ListParams {
    limit: Option<usize>,
    starting_after: Option<String>,
    ending_before: Option<String>,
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

    fn cursor(&self) -> ApiResult<Option<(Direction, &str)>> {
        match (
            self.starting_after.as_deref(),
            self.ending_before.as_deref(),
        ) {
            (Some(_), Some(_)) => Err(ApiError::invalid(
                "parameter_invalid",
                "Use either starting_after or ending_before, not both.",
                "starting_after",
            )),
            (Some(a), None) => Ok(Some((Direction::Older, a))),
            (None, Some(b)) => Ok(Some((Direction::Newer, b))),
            (None, None) => Ok(None),
        }
    }

    /// The cursor, checked to be an ID of this list's kind (`prefix`, and
    /// digits after it when `numeric`). Every list answers a bad cursor the
    /// same way: 400 with the parameter named.
    fn cursor_for(&self, prefix: &str, numeric: bool) -> ApiResult<Option<(Direction, &str)>> {
        let c = self.cursor()?;
        if let Some((d, id)) = c {
            let rest = id.strip_prefix(prefix).unwrap_or("");
            let ok = !rest.is_empty()
                && id.len() <= 64
                && if numeric {
                    // Fits in an i64 (the store's numeric IDs).
                    rest.len() <= 18 && rest.bytes().all(|b| b.is_ascii_digit())
                } else {
                    rest.bytes().all(|b| b.is_ascii_alphanumeric())
                };
            if !ok {
                let param = match d {
                    Direction::Older => "starting_after",
                    Direction::Newer => "ending_before",
                };
                return Err(ApiError::invalid(
                    "parameter_invalid",
                    format!("{param} must be an ID from this list (starting with {prefix})."),
                    param,
                ));
            }
        }
        Ok(c)
    }
}

/// A list response with `url` set and RFC 8288 `Link` headers for the
/// adjacent pages (`next` = older items, `prev` = newer items).
fn list_response<T: Serialize>(
    path: &str,
    list: List<T>,
    q: &ListParams,
    status: Option<PaymentStatus>,
    id_of: impl Fn(&T) -> String,
) -> ApiResult<Response> {
    let limit = q.limit()?;
    let dir = q.cursor()?.map(|(d, _)| d);
    let first = list.data.first().map(&id_of);
    let last = list.data.last().map(&id_of);
    // Only a validated value is ever reflected into the header.
    let status = status
        .map(|s| format!("&status={}", s.as_str()))
        .unwrap_or_default();
    let mut links = Vec::new();
    // Older items exist if we paged older and saw more, or paged newer from a cursor.
    let older = match dir {
        None | Some(Direction::Older) => list.has_more,
        Some(Direction::Newer) => true,
    };
    let newer = match dir {
        None => false,
        Some(Direction::Older) => true,
        Some(Direction::Newer) => list.has_more,
    };
    if let (true, Some(last)) = (older, &last) {
        links.push(format!(
            "<{path}?limit={limit}&starting_after={last}{status}>; rel=\"next\""
        ));
    }
    if let (true, Some(first)) = (newer, &first) {
        links.push(format!(
            "<{path}?limit={limit}&ending_before={first}{status}>; rel=\"prev\""
        ));
    }
    let mut resp = Json(json!(list.with_url(path))).into_response();
    if !links.is_empty() {
        if let Ok(v) = HeaderValue::from_str(&links.join(", ")) {
            resp.headers_mut().insert(header::LINK, v);
        }
    }
    Ok(resp)
}

/// Text a person will read later (names, descriptions): no control
/// characters, and none of the invisible formatting characters (such as
/// right-to-left overrides or zero-width spaces) that can make a name look
/// like a different one on screen.
fn clean_text(s: &str) -> bool {
    !s.chars().any(|c| {
        c.is_control()
            || matches!(c, '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{2069}' | '\u{FEFF}')
    })
}

/// A 0x address. Mixed case must carry a valid EIP-55 checksum, which
/// catches most mistyped addresses.
fn valid_address(a: &str) -> bool {
    if a.len() != 42 || !a.starts_with("0x") || !a[2..].chars().all(|c| c.is_ascii_hexdigit()) {
        return false;
    }
    let body = &a[2..];
    let mixed = body.chars().any(|c| c.is_ascii_uppercase())
        && body.chars().any(|c| c.is_ascii_lowercase());
    !mixed || alloy::primitives::Address::parse_checksummed(a, None).is_ok()
}

fn str_field<'a>(o: &'a Map<String, Value>, k: &str) -> Option<&'a str> {
    o.get(k).and_then(Value::as_str).map(str::trim)
}

fn parse_metadata(v: Option<&Value>) -> ApiResult<Value> {
    match v {
        None | Some(Value::Null) => Ok(json!({})),
        Some(Value::Object(m))
            if m.len() <= 20
                && m.iter().all(|(k, v)| {
                    !k.is_empty() && k.len() <= 40 && clean_text(k)
                        && v.as_str().is_some_and(|s| s.len() <= 500 && clean_text(s))
                }) =>
        {
            Ok(Value::Object(m.clone()))
        }
        Some(_) => Err(ApiError::invalid(
            "parameter_invalid",
            "metadata must be an object of up to 20 string values (keys up to 40, values up to 500 characters).",
            "metadata",
        )),
    }
}

fn parse_rail(o: &Map<String, Value>) -> ApiResult<RailKind> {
    str_field(o, "rail")
        .and_then(RailKind::parse)
        .ok_or_else(|| {
            ApiError::invalid(
                "parameter_invalid",
                "rail must be \"fedwire\" or \"base_usdc\".",
                "rail",
            )
        })
}

/// Validate a beneficiary for a rail. Errors name the offending parameter.
fn parse_beneficiary(rail: RailKind, v: Option<&Value>) -> ApiResult<Beneficiary> {
    let b = v.and_then(Value::as_object).ok_or_else(|| {
        ApiError::invalid(
            "parameter_missing",
            "beneficiary (or counterparty) is required.",
            "beneficiary",
        )
    })?;
    let name = str_field(b, "name")
        .filter(|n| !n.is_empty() && n.len() <= 140 && clean_text(n))
        .ok_or_else(|| {
            ApiError::invalid(
                "parameter_invalid",
                "beneficiary.name is required (at most 140 characters, no control or invisible formatting characters).",
                "beneficiary.name",
            )
        })?
        .to_owned();
    Ok(match rail {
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
                .filter(|a| valid_address(a))
                .ok_or_else(|| {
                    ApiError::invalid(
                        "parameter_invalid",
                        "beneficiary.address must be a 0x-prefixed 20-byte hex address (mixed case must have a valid EIP-55 checksum).",
                        "beneficiary.address",
                    )
                })?;
            if address[2..].bytes().all(|c| c == b'0') {
                return Err(ApiError::invalid(
                    "parameter_invalid",
                    "beneficiary.address cannot be the zero address.",
                    "beneficiary.address",
                ));
            }
            Beneficiary::Wallet {
                name,
                address: address.to_ascii_lowercase(),
            }
        }
    })
}

/// Validate a create-payment body (beneficiary inline, or a counterparty ID
/// resolved by the caller). Errors name the offending parameter.
pub fn parse_new_payment(v: &Value) -> ApiResult<(NewPayment, Option<String>)> {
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
    let rail = parse_rail(o)?;
    let counterparty = match o.get("counterparty") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.starts_with("cp_") => Some(s.clone()),
        Some(_) => {
            return Err(ApiError::invalid(
                "parameter_invalid",
                "counterparty must be a cp_ ID.",
                "counterparty",
            ))
        }
    };
    if counterparty.is_some() && o.get("beneficiary").is_some_and(|b| !b.is_null()) {
        return Err(ApiError::invalid(
            "parameter_invalid",
            "Give either beneficiary or counterparty, not both.",
            "beneficiary",
        ));
    }
    let beneficiary = match counterparty {
        // Placeholder until the caller resolves the counterparty.
        Some(_) => Beneficiary::Wallet {
            name: String::new(),
            address: String::new(),
        },
        None => parse_beneficiary(rail, o.get("beneficiary"))?,
    };
    let description = match o.get("description") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.len() <= 140 && clean_text(s) => Some(s.clone()),
        Some(_) => {
            return Err(ApiError::invalid(
                "parameter_invalid",
                "description must be at most 140 printable characters (it travels as remittance information).",
                "description",
            ))
        }
    };
    Ok((
        NewPayment {
            amount,
            rail,
            beneficiary,
            counterparty_id: counterparty.clone(),
            description,
            metadata: parse_metadata(o.get("metadata"))?,
        },
        counterparty,
    ))
}

fn payment_id(s: &str) -> ApiResult<PaymentId> {
    PaymentId::parse(s).ok_or_else(|| ApiError::not_found("payment"))
}

fn account_id(s: &str) -> ApiResult<AccountId> {
    AccountId::parse(s).ok_or_else(|| ApiError::not_found("client"))
}

async fn screen_beneficiary(st: &AppState, b: &Beneficiary) -> ScreenResult {
    let mut notes = Vec::new();
    if let screening::Decision::PotentialMatch { hits } = st.screen_name(b.name()).await {
        if hits.is_empty() {
            notes.push("name screening could not complete; review manually".to_owned());
        }
        for h in hits {
            notes.push(format!(
                "name potential match: {} [{}] score {:.2}",
                h.listed_name, h.uid, h.score
            ));
        }
    }
    if let Beneficiary::Wallet { address, .. } = b {
        if !st.sanctions.screen_address(address).is_clear() {
            notes.push(format!("wallet {address} is on the sanctions list"));
        }
    }
    (!notes.is_empty()).then(|| notes.join("; "))
}

// ------------------------------------------------------------ client API

async fn create_payment(
    State(st): State<AppState>,
    Authed(client): Authed,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<Response> {
    let key = idempotency_key(&headers)?;
    let value = json_body(&body)?;
    let hash = request_hash(&value)?;
    let idem = IdemRequest {
        scope: client.id.as_str(),
        key: &key,
        method: "POST",
        path: "/v1/payments",
        hash: &hash,
    };
    // A retry gets its original answer before anything else is checked, even
    // if the answer to those checks has changed since (say, a freeze).
    if let Some(stored) = st.store.idem_peek(idem).await? {
        return Ok(created_response(stored));
    }
    let (mut req, counterparty) = parse_new_payment(&value)?;
    if client.frozen {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "permission_error",
            "account_frozen",
            "This account is frozen. Contact support.",
            None,
        ));
    }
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
    if let Some(cp) = &counterparty {
        let found = st
            .store
            .counterparty(Some(&client.id), cp)
            .await
            .map_err(|e| match e {
                StoreError::NotFound => ApiError::not_found("counterparty"),
                e => e.into(),
            })?;
        let matches_rail = matches!(
            (&found.beneficiary, req.rail),
            (Beneficiary::BankAccount { .. }, RailKind::Fedwire)
                | (Beneficiary::Wallet { .. }, RailKind::BaseUsdc)
        );
        if !matches_rail {
            return Err(ApiError::invalid(
                "parameter_invalid",
                format!("This counterparty cannot be paid on {}.", req.rail.as_str()),
                "rail",
            ));
        }
        req.beneficiary = found.beneficiary;
    }
    let stored = st.store.create_payment(&client, idem, &req).await?;
    Ok(created_response(stored))
}

/// The answer to a create, with the new payment's ETag (version 1, the
/// version the stored body describes) so a client can use If-Match at once.
fn created_response(stored: Stored) -> Response {
    let created = stored.status == 202;
    let mut resp = stored_response(stored);
    if created {
        if let Ok(v) = HeaderValue::from_str(&etag(1)) {
            resp.headers_mut().insert(header::ETAG, v);
        }
    }
    resp
}

async fn get_payment(
    State(st): State<AppState>,
    Authed(client): Authed,
    Path(id): Path<String>,
    Query(params): Query<Vec<(String, String)>>,
) -> ApiResult<Response> {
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
    let mut resp = Json(json!(p)).into_response();
    if let Ok(v) = HeaderValue::from_str(&etag(p.version)) {
        resp.headers_mut().insert(header::ETAG, v);
    }
    Ok(resp)
}

async fn list_payments(
    State(st): State<AppState>,
    Authed(client): Authed,
    q: Result<Query<ListParams>, QueryRejection>,
) -> ApiResult<Response> {
    let q = list_params(q)?;
    // cursor_for has already checked the shape, so this parse succeeds.
    let cursor = q
        .cursor_for("pay_", false)?
        .and_then(|(d, id)| PaymentId::parse(id).map(|p| (d, p)));
    let status =
        match q.status.as_deref() {
            None => None,
            Some(s) => Some(PaymentStatus::parse(s).ok_or_else(|| {
                ApiError::invalid("parameter_invalid", "unknown status", "status")
            })?),
        };
    let list = st
        .store
        .list_payments(
            &client.id,
            q.limit()?,
            cursor.as_ref().map(|(d, id)| (*d, id)),
            status,
        )
        .await?;
    list_response("/v1/payments", list, &q, status, |p| p.id.to_string())
}

async fn cancel_payment(
    State(st): State<AppState>,
    Authed(client): Authed,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let p = st
        .store
        .cancel(&client.id, &payment_id(&id)?, if_match(&headers)?)
        .await
        .map_err(|e| match e {
            StoreError::NotFound => ApiError::not_found("payment"),
            StoreError::Transition(t) => ApiError::conflict(
                "payment_not_cancelable",
                format!(
                    "A {} payment can no longer be canceled: it has been handed to the rail or decided.",
                    t.from.as_str()
                ),
            ),
            e => e.into(),
        })?;
    let mut resp = Json(json!(p)).into_response();
    if let Ok(v) = HeaderValue::from_str(&etag(p.version)) {
        resp.headers_mut().insert(header::ETAG, v);
    }
    Ok(resp)
}

async fn balance(State(st): State<AppState>, Authed(client): Authed) -> ApiResult<Json<Value>> {
    Ok(Json(json!(st.store.balance(&client.id).await?)))
}

async fn balance_transactions(
    State(st): State<AppState>,
    Authed(client): Authed,
    q: Result<Query<ListParams>, QueryRejection>,
) -> ApiResult<Response> {
    let q = list_params(q)?;
    let list = st
        .store
        .balance_transactions(&client.id, q.limit()?, q.cursor_for("txn_", true)?)
        .await?;
    list_response("/v1/balance_transactions", list, &q, None, |t| t.id.clone())
}

async fn events(
    State(st): State<AppState>,
    Authed(client): Authed,
    q: Result<Query<ListParams>, QueryRejection>,
) -> ApiResult<Response> {
    let q = list_params(q)?;
    let list = st
        .store
        .events(&client.id, q.limit()?, q.cursor_for("evt_", true)?)
        .await?;
    list_response("/v1/events", list, &q, None, |e| e.id.clone())
}

async fn account(State(st): State<AppState>, Authed(client): Authed) -> ApiResult<Json<Value>> {
    let deposit: Option<String> =
        sqlx::query_scalar("SELECT address FROM deposit_addresses WHERE client_id = $1")
            .bind(client.id.as_str())
            .fetch_optional(st.store.pool())
            .await
            .map_err(StoreError::from)?;
    Ok(Json(json!({
        "id": client.id,
        "object": "account",
        "name": client.name,
        "account_number": client.account_number,
        "routing_number": st.store.routing_number,
        "usdc_deposit_address": deposit,
        "frozen": client.frozen,
    })))
}

/// Assign (or return) the client's USDC deposit address. Idempotent by
/// meaning: a client has one address, so no key is needed.
async fn deposit_address(
    State(st): State<AppState>,
    Authed(client): Authed,
) -> ApiResult<Json<Value>> {
    if st.rails.base_vault.is_none() {
        return Err(ApiError::invalid(
            "rail_unavailable",
            "USDC deposits are not enabled on this deployment.",
            "rail",
        ));
    }
    let address = st.store.deposit_address(&client.id).await?;
    Ok(Json(json!({
        "object": "deposit_address",
        "address": address,
        "network": "base",
        "token": "usdc",
    })))
}

async fn create_counterparty(
    State(st): State<AppState>,
    Authed(client): Authed,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<Response> {
    let key = idempotency_key(&headers)?;
    let value = json_body(&body)?;
    let o = value.as_object().ok_or_else(|| {
        ApiError::invalid(
            "invalid_body",
            "Request body must be a JSON object.",
            "body",
        )
    })?;
    let rail = parse_rail(o)?;
    let beneficiary = parse_beneficiary(rail, o.get("beneficiary"))?;
    let metadata = parse_metadata(o.get("metadata"))?;
    let screen = screen_beneficiary(&st, &beneficiary).await;
    let hash = request_hash(&value)?;
    let stored = st
        .store
        .create_counterparty(
            &client.id,
            IdemRequest {
                scope: client.id.as_str(),
                key: &key,
                method: "POST",
                path: "/v1/counterparties",
                hash: &hash,
            },
            &beneficiary,
            &metadata,
            screen,
        )
        .await?;
    Ok(stored_response(stored))
}

async fn list_inbound(
    State(st): State<AppState>,
    Authed(client): Authed,
    q: Result<Query<ListParams>, QueryRejection>,
) -> ApiResult<Response> {
    let q = list_params(q)?;
    let list = st
        .store
        .list_inbound(&client.id, q.limit()?, q.cursor_for("inb_", false)?)
        .await?;
    list_response("/v1/inbound_transfers", list, &q, None, |i| i.id.clone())
}

async fn get_counterparty(
    State(st): State<AppState>,
    Authed(client): Authed,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let cp = st
        .store
        .counterparty(Some(&client.id), &id)
        .await
        .map_err(|e| match e {
            StoreError::NotFound => ApiError::not_found("counterparty"),
            e => e.into(),
        })?;
    Ok(Json(json!(cp)))
}

async fn list_counterparties(
    State(st): State<AppState>,
    Authed(client): Authed,
    q: Result<Query<ListParams>, QueryRejection>,
) -> ApiResult<Response> {
    let q = list_params(q)?;
    let list = st
        .store
        .list_counterparties(&client.id, q.limit()?, q.cursor_for("cp_", false)?)
        .await?;
    list_response("/v1/counterparties", list, &q, None, |c| c.id.clone())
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
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<Response> {
    let key = idempotency_key(&headers)?;
    let value = json_body(&body)?;
    let req: NewClientReq = serde_json::from_value(value.clone())
        .map_err(|e| ApiError::invalid("invalid_body", e.to_string(), "body"))?;
    if req.review_threshold.is_some_and(|t| t <= 0) {
        return Err(ApiError::invalid(
            "parameter_invalid",
            "review_threshold must be positive",
            "review_threshold",
        ));
    }
    if let Some(u) = &req.webhook_url {
        if u.len() > 2048 {
            return Err(ApiError::invalid(
                "parameter_invalid",
                "webhook_url is too long",
                "webhook_url",
            ));
        }
        crate::netguard::check_webhook_url(u, st.controls.allow_private_webhooks)
            .await
            .map_err(|m| ApiError::invalid("parameter_invalid", m, "webhook_url"))?;
    }
    let hash = request_hash(&value)?;
    let idem = IdemRequest {
        scope: INTERNAL_SCOPE,
        key: &key,
        method: "POST",
        path: "/internal/clients",
        hash: &hash,
    };
    let mut tx = match st.store.idem_begin(idem).await? {
        store::idempotency::IdemStart::Replay(s) => return Ok(stored_response(s)),
        store::idempotency::IdemStart::Fresh(tx) => tx,
    };
    let c = st
        .store
        .create_client_in(
            &mut tx,
            &req.name,
            req.webhook_url.as_deref(),
            req.review_threshold,
        )
        .await?;
    // The secret key is shown once; the replay must not show it again.
    let replay_body = json!({ "id": c.id, "object": "client", "name": c.name,
        "account_number": c.account_number, "routing_number": c.routing_number,
        "api_key": null, "webhook_secret": null,
        "note": "secrets are shown only in the first response" });
    store::Store::idem_finish(&mut tx, idem, 201, &replay_body).await?;
    tx.commit().await.map_err(StoreError::from)?;
    Ok((
        StatusCode::CREATED,
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!(c)),
    )
        .into_response())
}

/// Replace a client's API key (for example after a leak). The old key stops
/// working immediately.
async fn rotate_key(
    State(st): State<AppState>,
    reviewer: Reviewer,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult<Response> {
    let req: FreezeReq = parse_json(&body)?;
    let actor = reviewer.name(&req.reviewer)?;
    let key = st.store.rotate_api_key(&account_id(&id)?, &actor).await?;
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({ "id": id, "object": "api_key", "api_key": key })),
    )
        .into_response())
}

#[derive(Deserialize)]
struct FreezeReq {
    #[serde(default)]
    reviewer: String,
    reason: Option<String>,
}

async fn freeze(
    State(st): State<AppState>,
    reviewer: Reviewer,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    set_frozen(&st, &id, true, reviewer, parse_json(&body)?).await
}

async fn unfreeze(
    State(st): State<AppState>,
    reviewer: Reviewer,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    set_frozen(&st, &id, false, reviewer, parse_json(&body)?).await
}

async fn set_frozen(
    st: &AppState,
    id: &str,
    frozen: bool,
    reviewer: Reviewer,
    req: FreezeReq,
) -> ApiResult<Json<Value>> {
    let actor = reviewer.name(&req.reviewer)?;
    let c = st
        .store
        .set_frozen(
            &account_id(id)?,
            frozen,
            req.reason.as_deref().unwrap_or("compliance"),
            &actor,
        )
        .await?;
    Ok(Json(
        json!({ "id": c.id, "object": "account", "frozen": c.frozen }),
    ))
}

async fn screen_name(st: &AppState, name: &str) -> ScreenResult {
    match st.screen_name(name).await {
        screening::Decision::Clear => None,
        screening::Decision::PotentialMatch { hits } => Some(format!(
            "originator potential match: {}",
            hits.iter()
                .map(|h| format!("{} ({:.2})", h.listed_name, h.score))
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

fn xml_text(body: &Bytes) -> ApiResult<&str> {
    std::str::from_utf8(body)
        .map_err(|_| ApiError::invalid("invalid_body", "body must be UTF-8 XML", "body"))
}

/// The Fed delivers an inbound customer transfer (pacs.008). The money has
/// already settled into our master account; this records whose it is.
async fn fedwire_inbound(
    State(st): State<AppState>,
    _: FedChannel,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    let text = xml_text(&body)?;
    let msg = Pacs008::from_xml(text)
        .map_err(|e| ApiError::invalid("invalid_message", e.to_string(), "body"))?;
    let amount =
        msg.amount_minor().ok().filter(|a| *a > 0).ok_or_else(|| {
            ApiError::invalid("invalid_message", "invalid amount", "IntrBkSttlmAmt")
        })?;
    let tx = msg.tx();
    if tx.intr_bk_sttlm_amt.ccy != "USD" {
        return Err(ApiError::invalid(
            "invalid_message",
            "only USD transfers are accepted",
            "Ccy",
        ));
    }
    if tx.cdtr_agt.routing() != st.store.routing_number {
        return Err(ApiError::invalid(
            "invalid_message",
            "the creditor agent is not this bank's routing number",
            "CdtrAgt",
        ));
    }
    let imad = &msg.transfer.grp_hdr.msg_id;
    if imad.is_empty()
        || imad.len() > 64
        || tx.dbtr.nm.len() > 140
        || tx.cdtr.nm.len() > 140
        || tx.cdtr_acct.as_str().len() > 34
    {
        return Err(ApiError::invalid(
            "invalid_message",
            "a field is too long",
            "body",
        ));
    }
    let originator = tx.dbtr.nm.clone();
    let screen = screen_name(&st, &originator).await;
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
        json!({ "inbound_transfer": rec.internal_json(), "duplicate": duplicate }),
    ))
}

/// The Fed delivers a return of one of our settled wires (pacs.004 linked to
/// our original message ID).
async fn fedwire_return(
    State(st): State<AppState>,
    _: FedChannel,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    let text = xml_text(&body)?;
    let msg = Pacs004::from_xml(text)
        .map_err(|e| ApiError::invalid("invalid_message", e.to_string(), "body"))?;
    let amount = msg
        .amount_minor()
        .map_err(|e| ApiError::invalid("invalid_message", e.to_string(), "RtrdIntrBkSttlmAmt"))?;
    let tx = &msg.ret.tx_inf;
    if tx.rtrd_intr_bk_sttlm_amt.ccy != "USD" {
        return Err(ApiError::invalid(
            "invalid_message",
            "only USD returns are accepted",
            "Ccy",
        ));
    }
    if tx.rtr_id.is_empty() || tx.rtr_id.len() > 64 || tx.orgnl_instr_id.len() > 64 {
        return Err(ApiError::invalid(
            "invalid_message",
            "a field is too long",
            "body",
        ));
    }
    let reason = format!(
        "{}: {}",
        tx.rtr_rsn_inf.rsn.cd,
        tx.rtr_rsn_inf
            .addtl_inf
            .as_deref()
            .unwrap_or("returned")
            .chars()
            .take(105)
            .filter(|c| !c.is_control())
            .collect::<String>()
    );
    let (p, duplicate) = st
        .store
        .payment_returned(&tx.orgnl_instr_id, &tx.rtr_id, amount, &reason)
        .await?;
    Ok(Json(json!({ "payment": p, "duplicate": duplicate })))
}

async fn review_queue(State(st): State<AppState>, _: Admin) -> ApiResult<Json<Value>> {
    Ok(Json(json!({
        "payments": st.store.review_queue(100).await?,
        "inbound_transfers": st
            .store
            .inbound_needing_action()
            .await?
            .iter()
            .map(|i| i.internal_json())
            .collect::<Vec<_>>(),
    })))
}

#[derive(Deserialize)]
struct ReviewReq {
    decision: String,
    #[serde(default)]
    reviewer: String,
    note: Option<String>,
}

/// A compliance reviewer decides a payment held for manual review. Large
/// approvals need two different reviewers; the decision, reviewer and note
/// go into the audit trail.
async fn review_payment(
    State(st): State<AppState>,
    who: Reviewer,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<Response> {
    let req: ReviewReq = parse_json(&body)?;
    let reviewer_name = who.name(&req.reviewer)?;
    let reviewer = reviewer_name.as_str();
    let decision = match req.decision.as_str() {
        "approve" => ReviewDecision::Approve,
        "block" => ReviewDecision::Block,
        _ => {
            return Err(ApiError::invalid(
                "parameter_invalid",
                "decision must be \"approve\" or \"block\"",
                "decision",
            ))
        }
    };
    let id = payment_id(&id)?;
    let missing = |e: StoreError| match e {
        StoreError::NotFound => ApiError::not_found("payment"),
        e => e.into(),
    };
    let current = st.store.payment(None, &id, false).await.map_err(missing)?;
    let p = st
        .store
        .review(
            &id,
            &Review {
                decision,
                reviewer,
                note: req.note.as_deref(),
                dual_control_threshold: st.controls.dual_control_cents,
                approved_value_date: (current.rail == RailKind::Fedwire)
                    .then(|| calendar::value_date(chrono::Utc::now(), st.hours)),
                if_version: if_match(&headers)?,
            },
        )
        .await
        .map_err(missing)?;
    let mut resp = Json(json!(p)).into_response();
    if let Ok(v) = HeaderValue::from_str(&etag(p.version)) {
        resp.headers_mut().insert(header::ETAG, v);
    }
    Ok(resp)
}

#[derive(Deserialize)]
struct ResolveReq {
    #[serde(default)]
    reviewer: String,
    client: Option<String>,
    reason: Option<String>,
}

async fn release_inbound(
    State(st): State<AppState>,
    who: Reviewer,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    let req: ResolveReq = parse_json(&body)?;
    let reviewer = who.name(&req.reviewer)?;
    Ok(Json(
        st.store
            .release_inbound(&id, &reviewer, st.controls.dual_control_cents)
            .await?
            .internal_json(),
    ))
}

async fn assign_inbound(
    State(st): State<AppState>,
    who: Reviewer,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    let req: ResolveReq = parse_json(&body)?;
    let reviewer = who.name(&req.reviewer)?;
    let client = req
        .client
        .as_deref()
        .and_then(AccountId::parse)
        .ok_or_else(|| ApiError::invalid("parameter_missing", "client is required", "client"))?;
    Ok(Json(
        st.store
            .assign_inbound(&id, &client, &reviewer, st.controls.dual_control_cents)
            .await?
            .internal_json(),
    ))
}

async fn return_inbound(
    State(st): State<AppState>,
    who: Reviewer,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    let req: ResolveReq = parse_json(&body)?;
    let reviewer = who.name(&req.reviewer)?;
    let reason: String = req
        .reason
        .as_deref()
        .unwrap_or("returned to sender")
        .chars()
        .filter(|c| !c.is_control())
        .take(105)
        .collect();
    Ok(Json(
        st.store
            .request_return(&id, &reviewer, &reason)
            .await?
            .internal_json(),
    ))
}

async fn decide_counterparty(
    State(st): State<AppState>,
    who: Reviewer,
    Path((id, action)): Path<(String, String)>,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    let req: FreezeReq = if body.is_empty() {
        FreezeReq {
            reviewer: String::new(),
            reason: None,
        }
    } else {
        parse_json(&body)?
    };
    let reviewer = who.name(&req.reviewer)?;
    Ok(Json(json!(
        st.store
            .decide_counterparty(&id, &action, &reviewer)
            .await?
    )))
}

#[derive(Deserialize)]
struct AddressesReq {
    addresses: Vec<String>,
}

async fn add_deposit_addresses(
    State(st): State<AppState>,
    _: Admin,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    let req: AddressesReq = parse_json(&body)?;
    if req.addresses.len() > 10_000 {
        return Err(ApiError::invalid(
            "parameter_invalid",
            "at most 10,000 addresses per call",
            "addresses",
        ));
    }
    let added = st.store.add_deposit_addresses(&req.addresses).await?;
    Ok(Json(json!({ "added": added })))
}

async fn invariants(State(st): State<AppState>, _: Admin) -> ApiResult<Json<Value>> {
    let v = st.store.check_invariants().await?;
    Ok(Json(json!({ "healthy": v.is_empty(), "violations": v })))
}

async fn reconciliation(State(st): State<AppState>, _: Admin) -> ApiResult<Json<Value>> {
    Ok(Json(json!(reconcile::run(&st).await?)))
}

async fn metrics_endpoint(State(st): State<AppState>, _: MetricsReader) -> ApiResult<Response> {
    let text = metrics::render(&st).await?;
    Ok(([(header::CONTENT_TYPE, "text/plain; version=0.0.4")], text).into_response())
}

#[derive(Deserialize)]
struct TreasuryReq {
    /// USDC base units (6 decimals).
    units: i64,
    note: Option<String>,
}

/// Record USDC placed in the payout vault. Requires an Idempotency-Key: a
/// retried call must not record the float twice.
async fn fund_treasury(
    State(st): State<AppState>,
    _: Admin,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<Response> {
    let key = idempotency_key(&headers)?;
    let value = json_body(&body)?;
    let req: TreasuryReq = serde_json::from_value(value.clone())
        .map_err(|e| ApiError::invalid("invalid_body", e.to_string(), "body"))?;
    let hash = request_hash(&value)?;
    let idem = IdemRequest {
        scope: INTERNAL_SCOPE,
        key: &key,
        method: "POST",
        path: "/internal/treasury/usdc",
        hash: &hash,
    };
    let mut tx = match st.store.idem_begin(idem).await? {
        store::idempotency::IdemStart::Replay(s) => return Ok(stored_response(s)),
        store::idempotency::IdemStart::Fresh(tx) => tx,
    };
    if req.units <= 0 {
        return Err(ApiError::invalid(
            "parameter_invalid",
            "units must be a positive number of USDC base units",
            "units",
        ));
    }
    if let Some(chain) = &st.rails.base_vault {
        let v = chain.vault_state().await.map_err(|e| {
            ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "api_error",
                "chain_unavailable",
                format!("Could not read the vault to record the reconciliation baseline: {e}. Retry with the same Idempotency-Key."),
                None,
            )
        })?;
        st.store
            .record_vault_baseline_in(
                &mut tx,
                &chain.vault_address(),
                &v.total_paid_units.to_string(),
            )
            .await?;
    }
    st.store
        .fund_usdc_treasury_in(
            &mut tx,
            req.units,
            req.note.as_deref().unwrap_or("opening float"),
        )
        .await?;
    let body = json!({ "funded_units": req.units });
    store::Store::idem_finish(&mut tx, idem, 200, &body).await?;
    tx.commit().await.map_err(StoreError::from)?;
    Ok(Json(body).into_response())
}

// ---------------------------------------------------------------- router

/// Every request: version check, rate limit, request ID, standard headers,
/// request ID inside error bodies, metrics.
async fn edge(State(st): State<AppState>, req: axum::extract::Request, next: Next) -> Response {
    let request_id = format!("req_{}", store::new_suffix());
    let method = req.method().clone();
    let path = req.uri().path().to_owned();

    let mut resp = 'resp: {
        if let Some(v) = req.headers().get("tessera-version") {
            let v = v.to_str().unwrap_or("");
            if !SUPPORTED_VERSIONS.contains(&v) {
                break 'resp ApiError::invalid(
                    "api_version_invalid",
                    format!(
                        "Unknown Tessera-Version {v:?}; supported: {}.",
                        SUPPORTED_VERSIONS.join(", ")
                    ),
                    "Tessera-Version",
                )
                .into_response();
            }
        }
        let decision = if path == "/health" {
            None
        } else {
            // Limit by source address, before any authentication work, so
            // invented tokens cannot each get a fresh allowance.
            let caller = req
                .extensions()
                .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
                .map(|c| c.0.ip().to_string())
                .unwrap_or_else(|| "local".into());
            Some(st.limiter.check(&caller))
        };
        let mut r = match decision {
            Some(d) if !d.allowed => {
                let mut e = ApiError::new(
                    StatusCode::TOO_MANY_REQUESTS,
                    "rate_limit_error",
                    "rate_limit_exceeded",
                    "Too many requests. Retry after the time in Retry-After.",
                    None,
                );
                e.headers.push(("retry-after", d.reset_secs.to_string()));
                e.into_response()
            }
            _ => match tokio::time::timeout(std::time::Duration::from_secs(30), next.run(req)).await
            {
                Ok(r) => r,
                Err(_) => ApiError::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "api_error",
                    "request_timeout",
                    "The request took too long. It is safe to retry with the same Idempotency-Key.",
                    None,
                )
                .into_response(),
            },
        };
        if let Some(d) = decision {
            let h = r.headers_mut();
            for (k, v) in [
                ("x-ratelimit-limit", d.limit.to_string()),
                ("x-ratelimit-remaining", d.remaining.to_string()),
                ("x-ratelimit-reset", d.reset_secs.to_string()),
            ] {
                if let Ok(v) = HeaderValue::from_str(&v) {
                    h.insert(k, v);
                }
            }
        }
        r
    };

    let status = resp.status();
    if status.is_client_error() || status.is_server_error() {
        // Put the request ID inside JSON error bodies too, for support tickets.
        let (mut parts, body) = resp.into_parts();
        let bytes = to_bytes(body, 64 * 1024).await.unwrap_or_default();
        let bytes = match serde_json::from_slice::<Value>(&bytes) {
            Ok(mut v) if v.get("error").is_some_and(Value::is_object) => {
                v["error"]["request_id"] = json!(request_id);
                parts.headers.remove(header::CONTENT_LENGTH);
                serde_json::to_vec(&v).map(Bytes::from).unwrap_or(bytes)
            }
            // Errors produced by the framework (unknown path, wrong method,
            // body too large) get the same JSON error format as ours.
            _ => {
                let (kind, code, message) = match status {
                    StatusCode::NOT_FOUND => ("invalid_request_error", "resource_missing", "No such endpoint.".to_owned()),
                    StatusCode::METHOD_NOT_ALLOWED => ("invalid_request_error", "method_not_allowed", "This endpoint does not support that HTTP method.".to_owned()),
                    StatusCode::PAYLOAD_TOO_LARGE => ("invalid_request_error", "body_too_large", "The request body is larger than 256 KiB.".to_owned()),
                    s if s.is_client_error() => ("invalid_request_error", "invalid_request", String::from_utf8_lossy(&bytes).chars().take(300).collect()),
                    _ => ("api_error", "internal_error", "Something went wrong on our side. It is safe to retry with the same Idempotency-Key.".to_owned()),
                };
                parts.headers.remove(header::CONTENT_LENGTH);
                parts.headers.insert(
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("application/json"),
                );
                let body = json!({ "error": { "type": kind, "code": code, "message": message, "request_id": request_id } });
                serde_json::to_vec(&body).map(Bytes::from).unwrap_or(bytes)
            }
        };
        resp = Response::from_parts(parts, Body::from(bytes));
    }
    st.metrics.observe(status.as_u16());
    tracing::info!(%request_id, %method, %path, status = status.as_u16(), "request");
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
        .route("/v1/deposit_address", post(deposit_address))
        .route(
            "/v1/counterparties",
            post(create_counterparty).get(list_counterparties),
        )
        .route("/v1/counterparties/{id}", get(get_counterparty))
        .route("/v1/payments", post(create_payment).get(list_payments))
        .route("/v1/payments/{id}", get(get_payment))
        .route("/v1/payments/{id}/cancel", post(cancel_payment))
        .route("/v1/balance", get(balance))
        .route("/v1/balance_transactions", get(balance_transactions))
        .route("/v1/events", get(events))
        .route("/v1/inbound_transfers", get(list_inbound))
        .route(
            "/internal/demo/chain/deposit",
            post(crate::dashboard::chain_deposit),
        )
        .route(
            "/internal/demo/chain/tx/{hash}",
            get(crate::dashboard::chain_tx),
        )
        .route(
            "/internal/demo/chain/activity",
            get(crate::dashboard::chain_activity),
        )
        .route("/internal/clients", post(create_client))
        .route("/internal/clients/{id}/freeze", post(freeze))
        .route("/internal/clients/{id}/unfreeze", post(unfreeze))
        .route("/internal/clients/{id}/rotate_key", post(rotate_key))
        .route("/internal/fedwire/inbound", post(fedwire_inbound))
        .route("/internal/fedwire/returns", post(fedwire_return))
        .route("/internal/review_queue", get(review_queue))
        .route("/internal/payments/{id}/review", post(review_payment))
        .route("/internal/inbound/{id}/release", post(release_inbound))
        .route("/internal/inbound/{id}/assign", post(assign_inbound))
        .route("/internal/inbound/{id}/return", post(return_inbound))
        .route(
            "/internal/counterparties/{id}/{action}",
            post(decide_counterparty),
        )
        .route("/internal/deposit_addresses", post(add_deposit_addresses))
        .route("/internal/invariants", get(invariants))
        .route("/internal/reconciliation", get(reconciliation))
        .route("/internal/metrics", get(metrics_endpoint))
        .route("/internal/treasury/usdc", post(fund_treasury))
        .route("/internal/status", get(crate::dashboard::status))
        .route(
            "/internal/demo/fed/{action}",
            post(crate::dashboard::fed_action),
        )
        .route("/dashboard", get(crate::dashboard::page))
        .layer(axum::extract::DefaultBodyLimit::max(256 * 1024))
        .layer(middleware::from_fn_with_state(st.clone(), edge))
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
        assert_eq!(request_hash(&a).expect("a"), request_hash(&b).expect("b"));
    }

    #[test]
    fn validates_payment_bodies() {
        let ok = json!({"amount": 1050, "currency": "usd", "rail": "fedwire",
            "beneficiary": {"name": "Acme", "routing_number": "026009593", "account_number": "12345"}});
        assert!(parse_new_payment(&ok).is_ok());
        let by_cp =
            json!({"amount": 1050, "currency": "usd", "rail": "fedwire", "counterparty": "cp_1"});
        assert_eq!(
            parse_new_payment(&by_cp).expect("cp").1.as_deref(),
            Some("cp_1")
        );
        for (bad, param) in [
            (
                json!({"amount": 10.5, "currency": "usd", "rail": "fedwire"}),
                "amount",
            ),
            (
                json!({"amount": -1, "currency": "usd", "rail": "fedwire"}),
                "amount",
            ),
            // Amounts are whole cents as JSON integers. Anything that would
            // need rounding or a float, or a string, is refused.
            (
                json!({"amount": 1e2, "currency": "usd", "rail": "fedwire"}),
                "amount",
            ),
            (
                json!({"amount": 100.0, "currency": "usd", "rail": "fedwire"}),
                "amount",
            ),
            (
                json!({"amount": 0.1, "currency": "usd", "rail": "fedwire"}),
                "amount",
            ),
            (
                json!({"amount": "100", "currency": "usd", "rail": "fedwire"}),
                "amount",
            ),
            (
                json!({"amount": 0, "currency": "usd", "rail": "fedwire"}),
                "amount",
            ),
            (
                json!({"amount": true, "currency": "usd", "rail": "fedwire"}),
                "amount",
            ),
            (
                json!({"amount": null, "currency": "usd", "rail": "fedwire"}),
                "amount",
            ),
            (
                json!({"amount": i64::MAX, "currency": "usd", "rail": "fedwire"}),
                "amount",
            ),
            (
                json!({"amount": u64::MAX, "currency": "usd", "rail": "fedwire"}),
                "amount",
            ),
            (json!({"currency": "usd", "rail": "fedwire"}), "amount"),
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
            (
                json!({"amount": 1, "currency": "usd", "rail": "base_usdc",
                "beneficiary": {"name": "A", "address": "0x0000000000000000000000000000000000000000"}}),
                "beneficiary.address",
            ),
            (
                json!({"amount": 1, "currency": "usd", "rail": "fedwire",
                "beneficiary": {"name": "A\nB", "routing_number": "026009593", "account_number": "1"}}),
                "beneficiary.name",
            ),
            (
                json!({"amount": 1, "currency": "usd", "rail": "fedwire", "counterparty": "cp_1",
                "beneficiary": {"name": "A", "routing_number": "026009593", "account_number": "1"}}),
                "beneficiary",
            ),
        ] {
            let err = parse_new_payment(&bad).expect_err("should fail");
            assert_eq!(err.body["error"]["param"], param, "{bad}");
        }
    }

    #[test]
    fn if_match_parses_etags() {
        let mut h = HeaderMap::new();
        assert_eq!(if_match(&h).expect("none"), None);
        h.insert(header::IF_MATCH, HeaderValue::from_static("\"7\""));
        assert_eq!(if_match(&h).expect("7"), Some(7));
        h.insert(header::IF_MATCH, HeaderValue::from_static("W/\"8\""));
        assert_eq!(if_match(&h).expect("8"), Some(8));
        h.insert(header::IF_MATCH, HeaderValue::from_static("abc"));
        assert!(if_match(&h).is_err());
    }
}
