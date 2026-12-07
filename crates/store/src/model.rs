//! API resources. These are the JSON shapes clients see, and also what the
//! idempotency layer stores, so a replay returns byte-for-byte the same object.

use chrono::{DateTime, NaiveDate, Utc};
use ledger_core::{AccountId, PaymentId, PaymentStatus, Rail};
use rails::Beneficiary;
use serde::Serialize;
use serde_json::Value;

#[derive(Debug, Clone)]
pub struct Client {
    pub id: AccountId,
    pub name: String,
    pub account_number: String,
    pub webhook_url: Option<String>,
    pub webhook_secret: String,
    /// Payments above this many cents go to manual review.
    pub review_threshold: i64,
}

/// Returned once, at creation: the secret key is never stored or shown again.
#[derive(Debug, Clone, Serialize)]
pub struct NewClient {
    pub id: String,
    pub object: &'static str,
    pub name: String,
    pub account_number: String,
    pub routing_number: String,
    pub api_key: String,
    pub webhook_secret: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Failure {
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Payment {
    pub id: PaymentId,
    pub object: &'static str,
    pub amount: i64,
    pub currency: &'static str,
    pub rail: Rail,
    pub status: PaymentStatus,
    pub beneficiary: Beneficiary,
    pub description: Option<String>,
    pub metadata: Value,
    /// IMAD for Fedwire, transaction hash for USDC.
    pub rail_reference: Option<String>,
    pub failure: Option<Failure>,
    pub value_date: Option<NaiveDate>,
    pub created: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub events: Option<Vec<PaymentEvent>>,
    #[serde(skip)]
    pub client: AccountId,
    #[serde(skip)]
    pub message_id: String,
    #[serde(skip)]
    pub attempts: i32,
    #[serde(skip)]
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PaymentEvent {
    pub from: Option<String>,
    pub to: String,
    pub actor: String,
    pub note: Option<String>,
    pub at: i64,
}

#[derive(Debug, Clone)]
pub struct NewPayment {
    /// USD cents.
    pub amount: i64,
    pub rail: Rail,
    pub beneficiary: Beneficiary,
    pub description: Option<String>,
    pub metadata: Value,
}

#[derive(Debug, Clone, Serialize)]
pub struct BalanceAmount {
    pub amount: i64,
    pub currency: &'static str,
}

#[derive(Debug, Clone, Serialize)]
pub struct Balance {
    pub object: &'static str,
    pub available: Vec<BalanceAmount>,
    /// Reserved for payments in progress (and inbound funds under review).
    pub held: Vec<BalanceAmount>,
}

/// One ledger entry on the client's account, from the client's point of
/// view: positive means the client's balance went up.
#[derive(Debug, Clone, Serialize)]
pub struct BalanceTransaction {
    pub id: String,
    pub object: &'static str,
    pub amount: i64,
    pub currency: &'static str,
    pub bucket: String,
    pub description: String,
    pub journal: String,
    pub payment: Option<String>,
    pub created: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct Event {
    pub id: String,
    pub object: &'static str,
    #[serde(rename = "type")]
    pub kind: String,
    pub created: i64,
    pub data: EventData,
}

#[derive(Debug, Clone, Serialize)]
pub struct EventData {
    pub object: Value,
}

#[derive(Debug, Clone, Serialize)]
pub struct Inbound {
    pub id: String,
    pub object: &'static str,
    pub rail: String,
    pub rail_message_id: String,
    pub amount: i64,
    pub currency: &'static str,
    pub client: Option<String>,
    pub status: String,
    pub originator_name: Option<String>,
    pub beneficiary_ref: String,
    pub screening_note: Option<String>,
    pub created: i64,
}

/// A list page with cursor pagination (`limit`, `starting_after`, `has_more`).
#[derive(Debug, Clone, Serialize)]
pub struct List<T> {
    pub object: &'static str,
    pub data: Vec<T>,
    pub has_more: bool,
}

impl<T> List<T> {
    /// Build a page from up to `limit + 1` rows: the extra row only tells us
    /// whether there is a next page.
    pub fn page(mut rows: Vec<T>, limit: usize) -> Self {
        let has_more = rows.len() > limit;
        rows.truncate(limit);
        Self {
            object: "list",
            data: rows,
            has_more,
        }
    }
}

/// Error body, also stored for idempotent replays of business failures.
#[derive(Debug, Clone, Serialize)]
pub struct ErrorBody {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub code: &'static str,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub param: Option<&'static str>,
}

pub fn error_json(
    kind: &'static str,
    code: &'static str,
    message: impl Into<String>,
    param: Option<&'static str>,
) -> Value {
    serde_json::json!({ "error": ErrorBody { kind, code, message: message.into(), param } })
}
