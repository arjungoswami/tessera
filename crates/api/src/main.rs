//! `cargo run -p api` (binary: `tessera`). See `config.rs` for settings.

use api::config::Config;
use api::{http, workers, AppState, Rails};
use rails::base_usdc::{BaseUsdcConfig, BaseUsdcRail, Finality};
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
    cfg.validate()?;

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
            let rail = Arc::new(BaseUsdcRail::new(
                BaseUsdcConfig {
                    rpc_url: b.rpc_url.clone(),
                    vault: b.vault_address.parse()?,
                    operator_key: b.operator_key.clone(),
                    confirmations: b.confirmations,
                    finality: if b.finality_safe {
                        Finality::Safe
                    } else {
                        Finality::Confirmations
                    },
                    receipt_timeout: Duration::from_secs(30),
                    log_lookback_blocks: b.log_lookback_blocks,
                    log_chunk_blocks: b.log_chunk_blocks,
                },
                // Signed transactions are journaled in Postgres before broadcast.
                Arc::new(store.clone()),
            )?);
            rail.check_setup().await?;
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

    let mut st = AppState::new(
        store,
        Rails {
            fedwire: fedwire.clone() as Arc<dyn Rail>,
            base_usdc: base.clone().map(|b| b as Arc<dyn Rail>),
            fedwire_http: Some(fedwire),
            base_vault: base,
        },
        Arc::new(sanctions),
        &cfg.admin_token,
        cfg.fedwire_hours,
        cfg.workers.clone(),
        cfg.controls.clone(),
    );
    st.deposit_start_block = cfg.base.as_ref().and_then(|b| b.deposit_start_block);
    st.fed_token = cfg.fed_token.as_deref().map(Into::into);
    st.metrics_token = cfg.metrics_token.as_deref().map(Into::into);
    st.reviewer_tokens = Arc::new(cfg.reviewer_tokens.clone());
    if st.fed_token.is_none() {
        tracing::warn!("TESSERA_FED_TOKEN is not set; the Fed connection uses the admin token");
    }
    if st.reviewer_tokens.is_empty() {
        tracing::warn!("TESSERA_REVIEWER_TOKENS is not set; reviewers are named in the request body (demo mode)");
    }
    st.explorer_url = match std::env::var("TESSERA_EXPLORER_URL")
        .ok()
        .filter(|u| !u.is_empty())
    {
        Some(u) => Some(u),
        // Pick the public explorer from the chain ID when there is one.
        None => match &cfg.base {
            Some(b) => api::dashboard::explorer_for_chain(&b.rpc_url).await,
            None => None,
        },
    };
    if let Some(u) = &st.explorer_url {
        tracing::info!(explorer = %u, "transaction links go to this block explorer");
    }
    if cfg.dashboard {
        st.dashboard_fed_url = Some(cfg.fedwire_url.clone());
        st.chain_rpc_url = cfg.base.as_ref().map(|b| b.rpc_url.clone());
        if let (Some(b), Ok(key)) = (&cfg.base, std::env::var("TESSERA_DEMO_FUNDER_KEY")) {
            let address = match key.parse::<alloy::signers::local::PrivateKeySigner>() {
                Ok(s) => format!("{:#x}", s.address()),
                Err(_) => return Err("TESSERA_DEMO_FUNDER_KEY is not a valid private key".into()),
            };
            st.demo_funder = Some(api::DemoFunder {
                rpc_url: b.rpc_url.clone(),
                private_key: key,
                address,
                deposit_cents: std::env::var("TESSERA_DEMO_DEPOSIT_CENTS")
                    .ok()
                    .and_then(|v| v.parse().ok())
                    .filter(|c| (1..=100_000).contains(c))
                    .unwrap_or(2_500),
            });
        }
        tracing::info!(url = %format!("http://{}/dashboard", cfg.addr), "demo dashboard enabled");
    }

    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let handles = if cfg.workers.enabled {
        workers::spawn_all(st.clone(), stop_rx)
    } else {
        Vec::new()
    };

    let listener = tokio::net::TcpListener::bind(&cfg.addr).await?;
    tracing::info!(addr = %cfg.addr, hours = ?cfg.fedwire_hours, "tessera listening");
    axum::serve(
        listener,
        http::router(st).into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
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
