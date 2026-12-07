//! Webhook signing, following the Standard Webhooks specification.
//!
//! Headers on every delivery:
//! - `webhook-id`: the event ID (`evt_...`), stable across retries; dedupe on it.
//! - `webhook-timestamp`: Unix seconds when this attempt was signed.
//! - `webhook-signature`: `v1,<base64(HMAC-SHA256(key, "{id}.{timestamp}.{body}"))>`.
//!
//! The secret is `whsec_` followed by base64 key material. Receivers should
//! reject timestamps more than [`TOLERANCE_SECS`] from their clock (replay
//! protection) and compare signatures in constant time; [`verify`] does both.

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use hmac::{Hmac, Mac};
use sha2::Sha256;

pub const TOLERANCE_SECS: i64 = 300;

fn key(secret: &str) -> Option<Vec<u8>> {
    STANDARD.decode(secret.strip_prefix("whsec_")?).ok()
}

fn mac(secret: &str, id: &str, timestamp: i64, body: &[u8]) -> Option<Hmac<Sha256>> {
    let mut m = Hmac::<Sha256>::new_from_slice(&key(secret)?).ok()?;
    m.update(id.as_bytes());
    m.update(b".");
    m.update(timestamp.to_string().as_bytes());
    m.update(b".");
    m.update(body);
    Some(m)
}

/// The `webhook-signature` header value for one delivery attempt.
pub fn sign(secret: &str, id: &str, timestamp: i64, body: &[u8]) -> Option<String> {
    let m = mac(secret, id, timestamp, body)?;
    Some(format!("v1,{}", STANDARD.encode(m.finalize().into_bytes())))
}

/// Verify a delivery as a receiver would. `signature_header` may hold several
/// space-separated signatures (during secret rotation); any valid one passes.
pub fn verify(
    secret: &str,
    id: &str,
    timestamp: i64,
    body: &[u8],
    signature_header: &str,
    now: i64,
) -> bool {
    if now.abs_diff(timestamp) > TOLERANCE_SECS.unsigned_abs() {
        return false;
    }
    signature_header.split(' ').any(|sig| {
        let Some(b64) = sig.strip_prefix("v1,") else {
            return false;
        };
        let (Ok(given), Some(m)) = (STANDARD.decode(b64), mac(secret, id, timestamp, body)) else {
            return false;
        };
        m.verify_slice(&given).is_ok()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Example key from the Standard Webhooks specification. It is public and
    /// signs nothing real.
    const SECRET: &str = "whsec_MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw";

    #[test]
    fn round_trip_and_tamper_detection() {
        let sig = sign(SECRET, "evt_1", 1_700_000_000, b"{\"a\":1}").expect("sign");
        assert!(sig.starts_with("v1,"));
        assert!(verify(
            SECRET,
            "evt_1",
            1_700_000_000,
            b"{\"a\":1}",
            &sig,
            1_700_000_010
        ));
        assert!(!verify(
            SECRET,
            "evt_1",
            1_700_000_000,
            b"{\"a\":2}",
            &sig,
            1_700_000_010
        ));
        assert!(!verify(
            SECRET,
            "evt_2",
            1_700_000_000,
            b"{\"a\":1}",
            &sig,
            1_700_000_010
        ));
        // Replay outside the tolerance window.
        assert!(!verify(
            SECRET,
            "evt_1",
            1_700_000_000,
            b"{\"a\":1}",
            &sig,
            1_700_001_000
        ));
        // Rotation: any of several signatures may match.
        let multi = format!("v1,AAAA {sig}");
        assert!(verify(
            SECRET,
            "evt_1",
            1_700_000_000,
            b"{\"a\":1}",
            &multi,
            1_700_000_000
        ));
    }

    /// Test vector from the Standard Webhooks specification.
    #[test]
    fn matches_the_specification_vector() {
        let body = br#"{"test": 2432232314}"#;
        let sig = sign(SECRET, "msg_p5jXN8AQM9LWM0D4loKWxJek", 1_614_265_330, body).expect("sign");
        assert_eq!(sig, "v1,g0hM9SsE+OTPJTGt/tmIKtSyZlE3uFJELVlNIOLJ1OE=");
    }
}
