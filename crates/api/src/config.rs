//! Service configuration, from the environment.

use rails::calendar::HoursMode;
use std::time::Duration;

#[derive(Clone)]
pub struct Config {
    pub addr: String,
    pub database_url: String,
    /// Operations token. Required, at least 16 characters.
    pub admin_token: String,
    /// Token the Fed connection uses for /internal/fedwire/*. If unset, the
    /// admin token is accepted there too (fine for demos, not for production).
    pub fed_token: Option<String>,
    /// Read-only token for /internal/metrics. If unset, the admin token.
    pub metrics_token: Option<String>,
    /// Per-reviewer tokens, `name=token,name=token`. When set, review and
    /// release decisions must use one of these, and the reviewer's name comes
    /// from the token, never from the request body. When unset (demos), the
    /// admin token is used and the name is taken from the body.
    pub reviewer_tokens: Vec<(String, String)>,
    /// Allow running without reviewer tokens (local demos only).
    pub demo_reviewers: bool,
    /// Our ABA routing number.
    pub routing_number: String,
    pub fedwire_url: String,
    pub fedwire_hours: HoursMode,
    pub sanctions_list: String,
    pub base: Option<BaseConfig>,
    pub workers: WorkerConfig,
    pub controls: Controls,
    /// Serve the demo dashboard at /dashboard and its helper endpoints.
    /// For local demos only; off by default.
    pub dashboard: bool,
}

impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Config")
            .field("addr", &self.addr)
            .field("fedwire_hours", &self.fedwire_hours)
            .field("usdc_rail", &self.base.is_some())
            .field("secrets", &"<redacted>")
            .finish()
    }
}

/// Operational controls.
#[derive(Debug, Clone)]
pub struct Controls {
    /// Approvals (and releases of held funds) at or above this many cents
    /// need two different reviewers.
    pub dual_control_cents: i64,
    /// Requests allowed per source IP address per window.
    pub rate_limit: u32,
    pub rate_window: Duration,
    /// Allow webhook URLs that are plain http or point at private, loopback
    /// or link-local addresses. Only for local demos and tests.
    pub allow_private_webhooks: bool,
}

impl Default for Controls {
    fn default() -> Self {
        Self {
            dual_control_cents: 5_000_000, // $50,000.00
            rate_limit: 1_000,
            rate_window: Duration::from_secs(60),
            allow_private_webhooks: false,
        }
    }
}

#[derive(Clone)]
pub struct BaseConfig {
    pub rpc_url: String,
    pub vault_address: String,
    /// Testnet/devnet only. Production signs through an HSM or MPC service.
    pub operator_key: String,
    pub confirmations: u64,
    /// First block the deposit scanner reads when it has no cursor yet.
    pub deposit_start_block: Option<u64>,
    /// Largest block range per eth_getLogs call (some free tiers allow 10).
    pub log_chunk_blocks: u64,
    /// "safe" (default): also wait for the chain's safe block. "confirmations":
    /// only count blocks (faster; for demos and testnets).
    pub finality_safe: bool,
    /// Fallback search window for payout events.
    pub log_lookback_blocks: u64,
}

#[derive(Debug, Clone)]
pub struct WorkerConfig {
    pub poll: Duration,
    pub batch: i64,
    /// How long a worker owns a leased payment before others may retry it.
    pub lease: Duration,
    /// How long a payment must sit in `submitting` before recovery queries
    /// the rail (gives the submitter time to record its own result).
    pub recovery_grace: Duration,
    /// Unit of retry backoff (attempt n waits about 2^n units). Tests use zero.
    pub backoff_unit: Duration,
    /// Whether to run the background workers in this process.
    pub enabled: bool,
}

impl Default for WorkerConfig {
    fn default() -> Self {
        Self {
            poll: Duration::from_millis(250),
            batch: 50,
            lease: Duration::from_secs(30),
            recovery_grace: Duration::from_secs(30),
            backoff_unit: Duration::from_secs(1),
            enabled: true,
        }
    }
}

fn env(key: &str, default: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| default.to_owned())
}

impl Config {
    /// Refuse to start with a missing or weak admin token: without one, the
    /// operations endpoints would be open to anyone who guesses the default.
    pub fn validate(&self) -> Result<(), String> {
        if self.admin_token.len() < 16 {
            return Err("TESSERA_ADMIN_TOKEN must be set to at least 16 characters".into());
        }
        for (name, t) in [
            ("TESSERA_FED_TOKEN", &self.fed_token),
            ("TESSERA_METRICS_TOKEN", &self.metrics_token),
        ] {
            if t.as_ref()
                .is_some_and(|t| t.len() < 16 || *t == self.admin_token)
            {
                return Err(format!(
                    "{name} must be at least 16 characters and differ from the admin token"
                ));
            }
        }
        // Without reviewer tokens, one person holding the admin token could
        // approve under two names. Allow that only when asked for, for demos.
        if self.reviewer_tokens.is_empty() && !self.dashboard && !self.demo_reviewers {
            return Err(
                "TESSERA_REVIEWER_TOKENS is not set. Give each reviewer a token, or set \
                 TESSERA_DEMO_REVIEWERS=on for a local demo (reviewers then name themselves)"
                    .into(),
            );
        }
        // A bad reviewer token must stop startup: silently dropping it could
        // leave the service in demo mode, where one person can act as two
        // reviewers.
        let mut seen = std::collections::BTreeSet::new();
        let mut names = std::collections::BTreeSet::new();
        for (name, token) in &self.reviewer_tokens {
            if name.is_empty() || token.len() < 16 {
                return Err(format!(
                    "TESSERA_REVIEWER_TOKENS: each entry must be name=token with a token of at least 16 characters (problem with {name:?})"
                ));
            }
            if *token == self.admin_token
                || self.fed_token.as_deref() == Some(token)
                || self.metrics_token.as_deref() == Some(token)
                || !seen.insert(token.clone())
            {
                return Err(format!(
                    "TESSERA_REVIEWER_TOKENS: the token for {name} is reused; every reviewer needs their own token"
                ));
            }
            if !names.insert(name.clone()) {
                return Err(format!(
                    "TESSERA_REVIEWER_TOKENS: reviewer {name} appears twice"
                ));
            }
        }
        Ok(())
    }

    pub fn from_env() -> Self {
        // An empty value (as in a copied .env.example) means "not set".
        let set = |k: &str| {
            std::env::var(k)
                .ok()
                .filter(|v| !v.trim().is_empty())
                .ok_or(())
        };
        let base = match (
            set("BASE_RPC_URL"),
            set("PAYOUT_VAULT_ADDRESS"),
            set("OPERATOR_PRIVATE_KEY"),
        ) {
            (Ok(rpc_url), Ok(vault_address), Ok(operator_key)) => Some(BaseConfig {
                rpc_url,
                vault_address,
                operator_key,
                confirmations: env("BASE_CONFIRMATIONS", "3").parse().unwrap_or(3),
                deposit_start_block: std::env::var("BASE_DEPOSIT_START_BLOCK")
                    .ok()
                    .and_then(|v| v.parse().ok()),
                log_chunk_blocks: env("BASE_LOG_CHUNK_BLOCKS", "500").parse().unwrap_or(500),
                finality_safe: env("BASE_FINALITY", "safe") != "confirmations",
                log_lookback_blocks: env("BASE_LOG_LOOKBACK_BLOCKS", "9000")
                    .parse()
                    .unwrap_or(9_000),
            }),
            _ => None,
        };
        let secs = |key: &str, default: u64| {
            Duration::from_secs(env(key, &default.to_string()).parse().unwrap_or(default))
        };
        Self {
            addr: env("TESSERA_ADDR", "127.0.0.1:8080"),
            database_url: env(
                "DATABASE_URL",
                "postgres://tessera:tessera@localhost:5432/tessera",
            ),
            admin_token: std::env::var("TESSERA_ADMIN_TOKEN").unwrap_or_default(),
            fed_token: std::env::var("TESSERA_FED_TOKEN")
                .ok()
                .filter(|t| !t.is_empty()),
            metrics_token: std::env::var("TESSERA_METRICS_TOKEN")
                .ok()
                .filter(|t| !t.is_empty()),
            demo_reviewers: env("TESSERA_DEMO_REVIEWERS", "off") == "on",
            reviewer_tokens: std::env::var("TESSERA_REVIEWER_TOKENS")
                .unwrap_or_default()
                .split(',')
                .filter(|pair| !pair.trim().is_empty())
                .map(|pair| match pair.split_once('=') {
                    Some((n, t)) => (n.trim().to_owned(), t.trim().to_owned()),
                    // Kept so that validate() reports it instead of dropping it.
                    None => (pair.trim().to_owned(), String::new()),
                })
                .collect(),
            routing_number: env("TESSERA_ROUTING", "021000021"),
            fedwire_url: env("FEDWIRE_URL", "http://127.0.0.1:8081"),
            fedwire_hours: match env("TESSERA_FEDWIRE_HOURS", "enforce").as_str() {
                "always_open" => HoursMode::AlwaysOpen,
                _ => HoursMode::Enforce,
            },
            sanctions_list: env("SANCTIONS_LIST", "data/sanctions-sample.csv"),
            base,
            workers: WorkerConfig {
                recovery_grace: secs("TESSERA_RECOVERY_GRACE_SECS", 30),
                enabled: env("TESSERA_WORKERS", "on") != "off",
                ..WorkerConfig::default()
            },
            dashboard: env("TESSERA_DASHBOARD", "off") == "on",
            controls: Controls {
                dual_control_cents: env("TESSERA_DUAL_CONTROL_CENTS", "5000000")
                    .parse()
                    .unwrap_or(5_000_000),
                rate_limit: env("TESSERA_RATE_LIMIT", "1000").parse().unwrap_or(1_000),
                rate_window: secs("TESSERA_RATE_WINDOW_SECS", 60),
                allow_private_webhooks: env("TESSERA_ALLOW_PRIVATE_WEBHOOKS", "off") == "on",
            },
        }
    }
}
