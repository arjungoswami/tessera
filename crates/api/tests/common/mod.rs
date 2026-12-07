//! Shared helpers for the service tests.

#![allow(dead_code)]

use api::config::{Controls, WorkerConfig};
use api::{AppState, Chaos, Rails};
use rails::calendar::HoursMode;
use rails::Rail;
use screening::SanctionsList;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::Executor;
use std::sync::Arc;
use std::time::Duration;
use store::Store;

pub const ADMIN: &str = "test-admin-token";

pub async fn fresh_store() -> Option<Store> {
    let Ok(url) = std::env::var("DATABASE_URL") else {
        assert!(
            std::env::var("TESSERA_REQUIRE_DB").is_err(),
            "DATABASE_URL is required"
        );
        eprintln!("DATABASE_URL not set; skipping database test");
        return None;
    };
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await
        .expect("connect");
    let name = format!("tessera_test_{}", store::new_suffix());
    admin
        .execute(format!("CREATE DATABASE {name}").as_str())
        .await
        .expect("create database");
    let opts: PgConnectOptions = url.parse().expect("url");
    let pool = PgPoolOptions::new()
        .max_connections(40)
        .connect_with(opts.database(&name))
        .await
        .expect("connect test db");
    let store = Store::from_pool(pool);
    store.migrate().await.expect("migrate");
    Some(store)
}

pub fn sanctions() -> Arc<SanctionsList> {
    let csv = include_str!("../../../../data/sanctions-sample.csv");
    Arc::new(SanctionsList::from_sdn_csv(csv.as_bytes()).expect("list"))
}

/// Workers tuned for tests: no grace period, no backoff, short leases.
pub fn fast_workers() -> WorkerConfig {
    WorkerConfig {
        poll: Duration::from_millis(20),
        batch: 25,
        lease: Duration::from_secs(5),
        recovery_grace: Duration::ZERO,
        backoff_unit: Duration::ZERO,
        enabled: true,
    }
}

pub fn state(store: Store, fedwire: Arc<dyn Rail>, chaos: Option<Chaos>) -> AppState {
    let mut st = AppState::new(
        store,
        Rails {
            fedwire,
            base_usdc: None,
            fedwire_http: None,
            base_vault: None,
        },
        sanctions(),
        ADMIN,
        HoursMode::AlwaysOpen,
        fast_workers(),
        Controls {
            // The tests' webhook receiver runs on 127.0.0.1.
            allow_private_webhooks: true,
            ..Controls::default()
        },
    );
    st.chaos = chaos.map(Arc::new);
    st
}
