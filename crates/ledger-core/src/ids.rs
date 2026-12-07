//! Typed, prefixed identifiers. A `PaymentId` can never be passed where an
//! `AccountId` is expected, and the prefix makes IDs readable in logs.

use serde::{Deserialize, Serialize};
use std::fmt;

macro_rules! typed_id {
    ($name:ident, $prefix:literal) => {
        #[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        pub struct $name(String);

        impl $name {
            pub const PREFIX: &'static str = $prefix;

            /// Build from a unique suffix (e.g. a ULID or a sequence number).
            pub fn from_suffix(suffix: impl fmt::Display) -> Self {
                Self(format!("{}_{}", $prefix, suffix))
            }

            /// Parse an ID received from outside, checking the prefix.
            pub fn parse(s: &str) -> Option<Self> {
                let rest = s.strip_prefix(concat!($prefix, "_"))?;
                (!rest.is_empty()).then(|| Self(s.to_owned()))
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}

typed_id!(AccountId, "acct");
typed_id!(PaymentId, "pay");
typed_id!(JournalId, "jrnl");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_only_matching_prefix() {
        assert!(PaymentId::parse("pay_01H").is_some());
        assert!(PaymentId::parse("acct_01H").is_none());
        assert!(PaymentId::parse("pay_").is_none());
    }
}
