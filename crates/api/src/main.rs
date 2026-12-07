//! `cargo run -p api` (binary: `tessera`). See `config.rs` for settings.

use api::config::Config;
use api::{http, workers, AppState, Rails};
use rails::base_usdc::{BaseUsdcConfig, BaseUsdcRail};
use rails::fedwire_http::{FedwireConfig, FedwireHttp};
use rails::Rail;
use screening::SanctionsList;
use std::sync::Arc;
use std::time::Duration;
use store::Store;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let cfg = Config::from_env();

    let mut store = Store::connect(&cfg.database_url, 20).await?;
    store.routing_number = cfg.routing_number.clone();
    store.migrate().await?;

    let sanctions = SanctionsList::from_sdn_csv(std::fs::File::open(&cfg.sanctions_list)?)?;
    tracing::info!(
        entries = sanctions.len(),
        addresses = sanctions.address_count(),
        list = %cfg.sanctions_list,
        "sanctions list loaded"
    );

    let fedwire = Arc::new(FedwireHttp::new(FedwireConfig {
        base_url: cfg.fedwire_url.clone(),
        our_routing: cfg.routing_number.clone(),
        timeout: Duration::from_secs(5),
    })?);
    let base = match &cfg.base {
        Some(b) => {
            let rail = Arc::new(BaseUsdcRail::new(BaseUsdcConfig {
                rpc_url: b.rpc_url.clone(),
                vault: b.vault_address.parse()?,
                operator_key: b.operator_key.clone(),
                confirmations: b.confirmations,
                receipt_timeout: Duration::from_secs(30),
                log_lookback_blocks: 9_000,
            })?);
            tracing::info!(vault = %b.vault_address, operator = %rail.operator(), "USDC rail enabled");
            Some(rail)
        }
        None => {
            tracing::info!(
                "USDC rail disabled (set BASE_RPC_URL, PAYOUT_VAULT_ADDRESS, OPERATOR_PRIVATE_KEY)"
            );
            None
        }
    };

    let st = AppState {
        store,
        rails: Rails {
            fedwire: fedwire.clone() as Arc<dyn Rail>,
            base_usdc: base.clone().map(|b| b as Arc<dyn Rail>),
            fedwire_http: Some(fedwire),
            base_vault: base,
        },
        sanctions: Arc::new(sanctions),
        admin_token: cfg.admin_token.clone().into(),
        hours: cfg.fedwire_hours,
        workers: cfg.workers.clone(),
        chaos: None,
    };

    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let handles = if cfg.workers.enabled {
        workers::spawn_all(st.clone(), stop_rx)
    } else {
        Vec::new()
    };

    let listener = tokio::net::TcpListener::bind(&cfg.addr).await?;
    tracing::info!(addr = %cfg.addr, hours = ?cfg.fedwire_hours, "tessera listening");
    axum::serve(listener, http::router(st))
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;

    let _ = stop_tx.send(true);
    for h in handles {
        let _ = h.await;
    }
    Ok(())
}
