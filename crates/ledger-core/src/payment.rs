//! Payment state machine. Transitions only move forward; every allowed edge is
//! listed explicitly in `PaymentStatus::can_transition_to`.
//!
//! ```text
//! created -> screening -> approved -> submitting -> submitted -> completed
//!                |                        |              \-> rejected
//!                v                        \-> unknown (crash or timeout after send)
//!          manual_review -> approved | blocked      unknown -> submitted | completed | rejected
//! created | screening | approved -> canceled      (a payment under review cannot be canceled)
//! approved -> manual_review                        (its counterparty was blocked after approval)
//! completed -> returned (the beneficiary's bank sends the money back later)
//! ```
//!
//! `unknown` is the important one: after a timeout or a crash between sending
//! to a rail and recording the result, we do not know whether money moved.
//! The only way out is to *ask the rail*, never to resend.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Rail {
    /// USD wire over (simulated) Fedwire. Final once accepted.
    Fedwire,
    /// USDC on Base. Final after the configured confirmation depth.
    BaseUsdc,
}

impl Rail {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Fedwire => "fedwire",
            Self::BaseUsdc => "base_usdc",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "fedwire" => Some(Self::Fedwire),
            "base_usdc" => Some(Self::BaseUsdc),
            _ => None,
        }
    }

    /// Whether the rail's acknowledgement is already final settlement.
    /// Fedwire is final on acceptance; a chain needs confirmations first.
    pub const fn final_on_accept(self) -> bool {
        matches!(self, Self::Fedwire)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PaymentStatus {
    Created,
    Screening,
    ManualReview,
    Blocked,
    Approved,
    Canceled,
    /// Intent to send is durably recorded; the send may or may not have happened.
    Submitting,
    /// The rail acknowledged receipt.
    Submitted,
    /// Outcome at the rail is unknown; must be resolved by querying the rail.
    Unknown,
    Completed,
    Rejected,
    /// Settled, then sent back by the beneficiary's bank (pacs.004). Only the
    /// rail can cause this; the core never moves a payment here by itself.
    Returned,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("illegal payment transition {from:?} -> {to:?}")]
pub struct TransitionError {
    pub from: PaymentStatus,
    pub to: PaymentStatus,
}

impl PaymentStatus {
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Rejected | Self::Blocked | Self::Canceled | Self::Returned
        )
    }

    /// Funds are still reserved in the client's `held` bucket.
    pub fn holds_funds(self) -> bool {
        !self.is_terminal() && !self.is_in_flight()
    }

    /// The rail acknowledged the payment but it is not final yet. Its funds sit
    /// in the rail's in-flight clearing account rather than with the client.
    pub fn is_in_flight(self) -> bool {
        self == Self::Submitted
    }

    pub const ALL: [PaymentStatus; 12] = [
        Self::Created,
        Self::Screening,
        Self::ManualReview,
        Self::Blocked,
        Self::Approved,
        Self::Canceled,
        Self::Submitting,
        Self::Submitted,
        Self::Unknown,
        Self::Completed,
        Self::Rejected,
        Self::Returned,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Created => "created",
            Self::Screening => "screening",
            Self::ManualReview => "manual_review",
            Self::Blocked => "blocked",
            Self::Approved => "approved",
            Self::Canceled => "canceled",
            Self::Submitting => "submitting",
            Self::Submitted => "submitted",
            Self::Unknown => "unknown",
            Self::Completed => "completed",
            Self::Rejected => "rejected",
            Self::Returned => "returned",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|v| v.as_str() == s)
    }

    pub fn can_transition_to(self, to: PaymentStatus) -> bool {
        use PaymentStatus::*;
        matches!(
            (self, to),
            (Created, Screening)
                | (Screening, Approved)
                | (Screening, ManualReview)
                | (ManualReview, Approved)
                | (ManualReview, Blocked)
                | (Created | Screening | Approved, Canceled)
                | (Approved, ManualReview)
                | (Approved, Submitting)
                | (Submitting, Submitted)
                | (Submitting, Rejected)
                | (Submitting, Unknown)
                | (Submitted, Completed)
                | (Submitted, Rejected)
                | (Unknown, Submitted)
                | (Unknown, Completed)
                | (Unknown, Rejected)
                | (Completed, Returned)
        )
    }

    pub fn transition(self, to: PaymentStatus) -> Result<PaymentStatus, TransitionError> {
        if self.can_transition_to(to) {
            Ok(to)
        } else {
            Err(TransitionError { from: self, to })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::PaymentStatus::*;

    #[test]
    fn happy_path() {
        let s = Created
            .transition(Screening)
            .and_then(|s| s.transition(Approved))
            .and_then(|s| s.transition(Submitting))
            .and_then(|s| s.transition(Submitted))
            .and_then(|s| s.transition(Completed));
        assert_eq!(s, Ok(Completed));
    }

    #[test]
    fn a_payment_under_review_cannot_be_canceled() {
        // Otherwise a client could pull a payment out of a sanctions review.
        assert!(ManualReview.transition(Canceled).is_err());
        assert!(ManualReview.transition(Blocked).is_ok());
    }

    #[test]
    fn cannot_cancel_after_submit() {
        assert!(Submitting.transition(Canceled).is_err());
        assert!(Submitted.transition(Canceled).is_err());
    }

    #[test]
    fn unknown_can_only_be_resolved_not_resent() {
        assert!(Unknown.transition(Submitting).is_err());
        assert!(Unknown.transition(Completed).is_ok());
    }

    /// Final states admit no further moves by the core. The one exception is
    /// a settled payment that the rail later returns.
    #[test]
    fn terminal_states_are_final() {
        let all = super::PaymentStatus::ALL;
        for from in all.iter().filter(|s| s.is_terminal()) {
            for to in all {
                let allowed = *from == Completed && to == Returned;
                assert_eq!(from.can_transition_to(to), allowed, "{from:?} -> {to:?}");
            }
        }
    }

    #[test]
    fn string_round_trip() {
        for s in super::PaymentStatus::ALL {
            assert_eq!(super::PaymentStatus::parse(s.as_str()), Some(s));
        }
        assert_eq!(super::PaymentStatus::parse("paid"), None);
    }

    #[test]
    fn funds_are_held_or_in_flight_until_terminal() {
        for s in super::PaymentStatus::ALL {
            let open = s.holds_funds() || s.is_in_flight();
            assert_eq!(open, !s.is_terminal(), "{s:?}");
            assert!(!(s.holds_funds() && s.is_in_flight()), "{s:?}");
        }
    }
}
