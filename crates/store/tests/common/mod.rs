//! Test helpers: a fresh, migrated database per test.

#![allow(dead_code)]

use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::Executor;
use store::inbound::InboundWire;
use store::model::NewClient;
use store::Store;

/// A store on a brand-new database, or `None` when no database is configured
/// (set `TESSERA_REQUIRE_DB=1` to make that a failure, as CI does).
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
        .expect("connect to DATABASE_URL");
    let name = format!("tessera_test_{}", store::new_suffix());
    admin
        .execute(format!("CREATE DATABASE {name}").as_str())
        .await
        .expect("create test database");
    let opts: PgConnectOptions = url.parse().expect("parse DATABASE_URL");
    let pool = PgPoolOptions::new()
        .max_connections(30)
        .connect_with(opts.database(&name))
        .await
        .expect("connect to test database");
    let store = Store::from_pool(pool);
    store.migrate().await.expect("migrate");
    Some(store)
}

pub async fn client(store: &Store, name: &str) -> (NewClient, store::model::Client) {
    let nc = store
        .create_client(name, None, None)
        .await
        .expect("create client");
    let c = store
        .authenticate(&nc.api_key)
        .await
        .expect("auth")
        .expect("client exists");
    (nc, c)
}

/// Fund a client with an inbound wire.
pub async fn fund(store: &Store, account_number: &str, cents: i64) {
    let (_, dup) = store
        .receive_inbound_wire(
            &InboundWire {
                imad: format!("IMAD{}", store::new_suffix()),
                amount: cents,
                beneficiary_account_number: account_number.to_owned(),
                beneficiary_name: "Client".into(),
                originator_name: "Funding Bank Customer".into(),
                raw: serde_json::json!({}),
            },
            None,
        )
        .await
        .expect("inbound wire");
    assert!(!dup);
}

pub async fn assert_healthy(store: &Store) {
    let v = store.check_invariants().await.expect("invariants");
    assert!(v.is_empty(), "invariant violations: {v:#?}");
}
