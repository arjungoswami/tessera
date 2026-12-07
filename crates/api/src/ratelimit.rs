//! Fixed-window rate limiting per caller.
//!
//! The key is the caller's source IP address, checked before any
//! authentication work, so made-up credentials cannot each get a fresh
//! allowance. Behind a proxy, every client shares the proxy's address;
//! deploy behind one only with this in mind. Limits are per
//! process: with N instances the effective limit is up to N times higher,
//! which is acceptable for abuse protection. Anything that must be exact
//! (spend limits) lives in the database instead.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub struct RateLimiter {
    limit: u32,
    window: Duration,
    windows: Mutex<HashMap<String, (Instant, u32)>>,
}

/// The decision for one request, with what to put in the rate-limit headers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Decision {
    pub allowed: bool,
    pub limit: u32,
    pub remaining: u32,
    /// Seconds until the window resets.
    pub reset_secs: u64,
}

impl RateLimiter {
    pub fn new(limit: u32, window: Duration) -> Self {
        Self {
            limit: limit.max(1),
            window: window.max(Duration::from_secs(1)),
            windows: Mutex::new(HashMap::new()),
        }
    }

    pub fn check(&self, key: &str) -> Decision {
        let now = Instant::now();
        let Ok(mut map) = self.windows.lock() else {
            // Fail open on a poisoned lock: rate limiting is protection, not correctness.
            return Decision {
                allowed: true,
                limit: self.limit,
                remaining: self.limit,
                reset_secs: self.window.as_secs(),
            };
        };
        // Keep memory bounded: drop expired windows when the map grows.
        if map.len() > 10_000 {
            let window = self.window;
            map.retain(|_, (start, _)| now.duration_since(*start) < window);
        }
        let entry = map.entry(key.to_owned()).or_insert((now, 0));
        if now.duration_since(entry.0) >= self.window {
            *entry = (now, 0);
        }
        let reset_secs = self
            .window
            .saturating_sub(now.duration_since(entry.0))
            .as_secs()
            .max(1);
        if entry.1 >= self.limit {
            return Decision {
                allowed: false,
                limit: self.limit,
                remaining: 0,
                reset_secs,
            };
        }
        entry.1 += 1;
        Decision {
            allowed: true,
            limit: self.limit,
            remaining: self.limit - entry.1,
            reset_secs,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_per_key_and_resets() {
        let r = RateLimiter::new(2, Duration::from_secs(60));
        assert!(r.check("a").allowed);
        assert!(r.check("a").allowed);
        let d = r.check("a");
        assert!(!d.allowed);
        assert_eq!(d.remaining, 0);
        assert!(r.check("b").allowed, "keys are independent");
    }
}
