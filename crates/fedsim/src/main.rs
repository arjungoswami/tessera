//! `cargo run -p fedsim`
//!
//! Environment:
//! - `FEDSIM_ADDR` (default `127.0.0.1:8081`)
//! - `FEDSIM_BANK_ROUTING` our bank's ABA routing number (default `021000021`)
//! - `FEDSIM_BANK_INBOUND_URL` where inbound wires are delivered
//!   (default `http://127.0.0.1:8080/internal/fedwire/inbound`)
//! - `FEDSIM_BANK_RETURNS_URL` where returns of our wires are delivered
//!   (default `http://127.0.0.1:8080/internal/fedwire/returns`)
//! - `TESSERA_ADMIN_TOKEN` bearer token for those endpoints
//! - `FEDSIM_HOURS` `enforce` or `always_open` (default `always_open`)
//! - `FEDSIM_SEED`, `FEDSIM_FAIL_BEFORE`, `FEDSIM_DROP_RESPONSE`, `FEDSIM_REJECT`

use fedsim::{app, Config, Faults, Sim};
use rails::calendar::HoursMode;

fn env(key: &str, default: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| default.to_owned())
}

fn rate(key: &str) -> f64 {
    std::env::var(key)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0.0)
}

#[tokio::main]
async fn main() -> std::io::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let cfg = Config {
        bank_routing: env("FEDSIM_BANK_ROUTING", "021000021"),
        bank_inbound_url: env(
            "FEDSIM_BANK_INBOUND_URL",
            "http://127.0.0.1:8080/internal/fedwire/inbound",
        ),
        bank_returns_url: env(
            "FEDSIM_BANK_RETURNS_URL",
            "http://127.0.0.1:8080/internal/fedwire/returns",
        ),
        bank_token: env("TESSERA_ADMIN_TOKEN", "dev-admin-token"),
        hours: match env("FEDSIM_HOURS", "always_open").as_str() {
            "enforce" => HoursMode::Enforce,
            _ => HoursMode::AlwaysOpen,
        },
        seed: env("FEDSIM_SEED", "7").parse().unwrap_or(7),
        faults: Faults {
            fail_before: rate("FEDSIM_FAIL_BEFORE"),
            drop_response: rate("FEDSIM_DROP_RESPONSE"),
            reject: rate("FEDSIM_REJECT"),
        },
    };
    let addr = env("FEDSIM_ADDR", "127.0.0.1:8081");
    tracing::info!(%addr, hours = ?cfg.hours, faults = ?cfg.faults, "fedwire simulator listening");
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    axum::serve(listener, app(Sim::new(cfg))).await
}
