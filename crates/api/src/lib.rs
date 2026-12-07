//! The payment service: HTTP API, background workers and reconciliation,
//! over the Postgres store.
//!
//! One process, one database. The API and the workers are stateless: all
//! durable state is in Postgres, work is claimed with leases, and every step
//! is idempotent, so any instance can die mid-step and another finishes it.

pub mod config;
pub mod http;
pub mod reconcile;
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
    /// Concrete clients for reconciliation reads (statements, vault state).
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
    pub hours: HoursMode,
    pub workers: config::WorkerConfig,
    pub chaos: Option<Arc<Chaos>>,
}
