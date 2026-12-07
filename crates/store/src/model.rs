//! API resources. These are the JSON shapes clients see, and also what the
//! idempotency layer stores, so a replay returns byte-for-byte the same object.

use chrono::{DateTime, NaiveDate, Utc};
use ledger_core::{AccountId, PaymentId, PaymentStatus, Rail};
use rails::Beneficiary;
use serde::Serialize;
use serde_json::Value;

#[derive(Clone)]
pub struct Client {
    pub id: AccountId,
    pub name: String,
    pub account_number: String,
    pub webhook_url: Option<String>,
    pub webhook_secret: String,
    /// Payments above this many cents go to manual review.
    pub review_threshold: i64,
    /// A frozen client cannot send, and inbound funds are held for review.
    pub frozen: bool,
}

impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("frozen", &self.frozen)
            .field("webhook_secret", &"<redacted>")
            .finish()
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Counterparty {
    pub id: String,
    pub object: &'static str,
    pub beneficiary: Beneficiary,
    /// `active`, `pending_review` (needs a compliance decision) or `rejected`.
    pub status: String,
    pub blocked: bool,
    pub metadata: Value,
    pub created: i64,
}

/// Returned once, at creation: the secret key is never stored or shown again.
#[derive(Clone, Serialize)]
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
    /// The saved counterparty this payment was made to, if any.
    pub counterparty: Option<String>,
    /// The Fed's reference for a return of this payment after settlement.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub return_reference: Option<String>,
    pub failure: Option<Failure>,
    pub value_date: Option<NaiveDate>,
    pub created: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub events: Option<Vec<PaymentEvent>>,
    /// Reviewer approvals, when the payment went through manual review.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approvals: Option<Vec<Approval>>,
    #[serde(skip)]
    pub client: AccountId,
    #[serde(skip)]
    pub message_id: String,
    #[serde(skip)]
    pub attempts: i32,
    /// Bumped on every change; exposed as the `ETag`.
    #[serde(skip)]
    pub version: i64,
    #[serde(skip)]
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Approval {
    pub action: String,
    pub round: i32,
    pub reviewer: String,
    pub note: Option<String>,
    pub at: i64,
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
    /// Snapshot of who is paid (copied from the counterparty when one is used).
    pub beneficiary: Beneficiary,
    pub counterparty_id: Option<String>,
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
    /// Compliance reasoning. Never shown to clients (it could tip them off
    /// about a sanctions review); see [`Inbound::internal_json`].
    #[serde(skip)]
    pub screening_note: Option<String>,
    /// The internal reason for a return (it may describe a compliance
    /// concern). Never shown to clients and never sent to the other bank.
    #[serde(skip)]
    pub return_reason: Option<String>,
    /// The Fed's reference for the return, once sent.
    pub return_reference: Option<String>,
    pub created: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approvals: Option<Vec<Approval>>,
}

impl std::fmt::Debug for NewClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NewClient")
            .field("id", &self.id)
            .field("secrets", &"<redacted>")
            .finish()
    }
}

impl Inbound {
    /// The full record for operations staff, including compliance notes.
    pub fn internal_json(&self) -> Value {
        let mut v = serde_json::to_value(self).unwrap_or(Value::Null);
        if let Some(o) = v.as_object_mut() {
            o.insert(
                "screening_note".into(),
                serde_json::json!(self.screening_note),
            );
            o.insert(
                "return_reason".into(),
                serde_json::json!(self.return_reason),
            );
        }
        v
    }
}

/// A list page with cursor pagination (`limit`, `starting_after`,
/// `ending_before`, `has_more`). Items are always newest first.
#[derive(Debug, Clone, Serialize)]
pub struct List<T> {
    pub object: &'static str,
    /// The list's path, e.g. `/v1/payments` (set by the HTTP layer).
    pub url: String,
    pub data: Vec<T>,
    /// Whether more items exist beyond this page in the direction paged.
    pub has_more: bool,
}

/// Which way a page is read from its cursor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    /// Older than the cursor (`starting_after`), or from the newest item.
    Older,
    /// Newer than the cursor (`ending_before`).
    Newer,
}

impl<T> List<T> {
    /// Build a page from up to `limit + 1` rows, fetched newest first for
    /// `Older` and oldest first for `Newer`: the extra row only says whether
    /// there is another page. The result is always newest first.
    pub fn page(mut rows: Vec<T>, limit: usize, dir: Direction) -> Self {
        let has_more = rows.len() > limit;
        rows.truncate(limit);
        if dir == Direction::Newer {
            rows.reverse();
        }
        Self {
            object: "list",
            url: String::new(),
            data: rows,
            has_more,
        }
    }

    pub fn with_url(mut self, url: &str) -> Self {
        self.url = url.to_owned();
        self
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
