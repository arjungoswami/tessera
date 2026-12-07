//! The payment service: HTTP API, background workers and reconciliation,
//! over the Postgres store.
//!
//! One process, one database. The API and the workers are stateless: all
//! durable state is in Postgres, work is claimed with leases, and every step
//! is idempotent, so any instance can die mid-step and another finishes it.
//! (The rate limiter and request counters are per process and approximate by
//! design.)

pub mod config;
pub mod dashboard;
pub mod http;
pub mod metrics;
pub mod netguard;
pub mod ratelimit;
pub mod reconcile;
pub mod webhooks;
pub mod workers;

use ledger_core::Rail as RailKind;
use rails::calendar::HoursMode;
use rails::Rail;
use screening::SanctionsList;
use std::sync::Arc;
use store::Store;

/// The rails this instance can pay out on.
#[derive(Clone)]
pub struct Rails {
    pub fedwire: Arc<dyn Rail>,
    pub base_usdc: Option<Arc<dyn Rail>>,
    /// Concrete clients for reconciliation reads, returns and deposit scans.
    pub fedwire_http: Option<Arc<rails::fedwire_http::FedwireHttp>>,
    pub base_vault: Option<Arc<rails::base_usdc::BaseUsdcRail>>,
}

impl Rails {
    pub fn get(&self, rail: RailKind) -> Option<&Arc<dyn Rail>> {
        match rail {
            RailKind::Fedwire => Some(&self.fedwire),
            RailKind::BaseUsdc => self.base_usdc.as_ref(),
        }
    }
}

/// A test wallet for the dashboard's "send me test USDC" button.
#[derive(Clone)]
pub struct DemoFunder {
    pub rpc_url: String,
    pub private_key: String,
    /// The wallet's address (shown on the dashboard as a payout target, so
    /// test USDC goes back where it came from).
    pub address: String,
    /// How much the "send me test USDC" button sends, in cents.
    pub deposit_cents: i64,
}

impl std::fmt::Debug for DemoFunder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DemoFunder(<redacted>)")
    }
}

/// Test-only fault injection inside the service's own code paths. Never set
/// in production configuration.
#[derive(Debug, Default)]
pub struct Chaos {
    /// Probability that the submitting worker "crashes" right after handing a
    /// payment to the rail, before recording the outcome.
    pub crash_after_send: f64,
}

#[derive(Clone)]
pub struct AppState {
    pub store: Store,
    pub rails: Rails,
    pub sanctions: Arc<SanctionsList>,
    pub admin_token: Arc<str>,
    /// Token for the Fed connection's endpoints (falls back to the admin token).
    pub fed_token: Option<Arc<str>>,
    /// Read-only token for metrics (falls back to the admin token).
    pub metrics_token: Option<Arc<str>>,
    /// `(reviewer name, token)`. Empty means demo mode: reviewers use the
    /// admin token and give their name in the request body.
    pub reviewer_tokens: Arc<Vec<(String, String)>>,
    pub hours: HoursMode,
    pub workers: config::WorkerConfig,
    pub controls: config::Controls,
    pub limiter: Arc<ratelimit::RateLimiter>,
    pub metrics: Arc<metrics::Metrics>,
    /// First block for the deposit scanner when it has no cursor yet.
    pub deposit_start_block: Option<u64>,
    /// When set, the demo dashboard is served and can drive the Fedwire
    /// simulator at this base URL.
    pub dashboard_fed_url: Option<String>,
    /// Block explorer base URL (e.g. https://sepolia.basescan.org), for links.
    pub explorer_url: Option<String>,
    /// The chain's JSON-RPC URL, for the dashboard's local transaction view
    /// (used when the chain has no public explorer, such as a local anvil).
    pub chain_rpc_url: Option<String>,
    /// Demo only: a wallet the dashboard may use to send test USDC to a
    /// client's deposit address. Never set this in production.
    pub demo_funder: Option<DemoFunder>,
    pub chaos: Option<Arc<Chaos>>,
}

impl AppState {
    /// Screen a name against the sanctions list on a blocking thread: fuzzy
    /// matching a full list is CPU work and must not stall request handling.
    pub async fn screen_name(&self, name: &str) -> screening::Decision {
        let list = self.sanctions.clone();
        let name = name.to_owned();
        tokio::task::spawn_blocking(move || list.screen_name(&name))
            .await
            .unwrap_or_else(|_| screening::Decision::PotentialMatch { hits: Vec::new() })
    }

    /// A state with default controls; callers fill in the rest.
    pub fn new(
        store: Store,
        rails: Rails,
        sanctions: Arc<SanctionsList>,
        admin_token: &str,
        hours: HoursMode,
        workers: config::WorkerConfig,
        controls: config::Controls,
    ) -> Self {
        Self {
            limiter: Arc::new(ratelimit::RateLimiter::new(
                controls.rate_limit,
                controls.rate_window,
            )),
            store,
            rails,
            sanctions,
            admin_token: admin_token.into(),
            fed_token: None,
            metrics_token: None,
            reviewer_tokens: Arc::new(Vec::new()),
            hours,
            workers,
            controls,
            metrics: Arc::new(metrics::Metrics::default()),
            deposit_start_block: None,
            dashboard_fed_url: None,
            explorer_url: None,
            chain_rpc_url: None,
            demo_funder: None,
            chaos: None,
        }
    }
}
