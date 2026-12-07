//! Service configuration, from the environment.

use rails::calendar::HoursMode;
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct Config {
    pub addr: String,
    pub database_url: String,
    pub admin_token: String,
    /// Our ABA routing number.
    pub routing_number: String,
    pub fedwire_url: String,
    pub fedwire_hours: HoursMode,
    pub sanctions_list: String,
    pub base: Option<BaseConfig>,
    pub workers: WorkerConfig,
}

#[derive(Debug, Clone)]
pub struct BaseConfig {
    pub rpc_url: String,
    pub vault_address: String,
    /// Testnet/devnet only. Production signs through an HSM or MPC service.
    pub operator_key: String,
    pub confirmations: u64,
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
    pub fn from_env() -> Self {
        let base = match (
            std::env::var("BASE_RPC_URL"),
            std::env::var("PAYOUT_VAULT_ADDRESS"),
            std::env::var("OPERATOR_PRIVATE_KEY"),
        ) {
            (Ok(rpc_url), Ok(vault_address), Ok(operator_key)) => Some(BaseConfig {
                rpc_url,
                vault_address,
                operator_key,
                confirmations: env("BASE_CONFIRMATIONS", "3").parse().unwrap_or(3),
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
            admin_token: env("TESSERA_ADMIN_TOKEN", "dev-admin-token"),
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
        }
    }
}
