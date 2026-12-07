//! USDC end to end: Postgres, the real workers, and the compiled
//! PayoutVault on a local EVM (anvil). A client gets a deposit address,
//! receives USDC, is credited after confirmations, pays out USDC through the
//! vault, and reconciliation agrees with the chain. Needs `anvil` and
//! `forge build` artifacts; skipped otherwise unless TESSERA_REQUIRE_CHAIN=1.

mod common;

use alloy::network::{EthereumWallet, TransactionBuilder};
use alloy::primitives::{Address, Bytes, U256};
use alloy::providers::{DynProvider, Provider, ProviderBuilder};
use alloy::rpc::types::TransactionRequest;
use alloy::signers::local::PrivateKeySigner;
use alloy::sol;
use alloy::sol_types::SolValue;
use common::{fresh_store, state};
use ledger_core::{PaymentStatus, Rail};
use rails::base_usdc::{BaseUsdcConfig, BaseUsdcRail};
use rails::fedwire_sim::{FaultConfig, FedwireSim};
use rails::{Beneficiary, SharedSim};
use serde_json::json;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};
use store::idempotency::IdemRequest;
use store::model::NewPayment;

// anvil's well-known development keys (public; never use outside a devnet).
const OWNER_KEY: &str = "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";
const OPERATOR_KEY: &str = "0x59c6995e998f97a5a0044966f0945389dc9e86dae88c7a8412f4603b6b78690d";
const GUARDIAN: &str = "0x3C44CdDdB6a900fa2b585dd299e03d12FA4293BC";

sol! {
    #[sol(rpc)]
    interface IToken {
        function mint(address to, uint256 amount) external;
        function transfer(address to, uint256 amount) external returns (bool);
        function balanceOf(address a) external view returns (uint256);
    }
}

struct Anvil(Child);
impl Drop for Anvil {
    fn drop(&mut self) {
        let _ = self.0.kill();
    }
}

fn artifact(name: &str) -> Option<Bytes> {
    let path = format!(
        "{}/../../contracts/out/{name}.sol/{name}.json",
        env!("CARGO_MANIFEST_DIR")
    );
    let json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    alloy::primitives::hex::decode(json["bytecode"]["object"].as_str()?)
        .ok()
        .map(Bytes::from)
}

async fn deploy(p: &DynProvider, code: Bytes) -> Address {
    p.send_transaction(TransactionRequest::default().with_deploy_code(code))
        .await
        .expect("deploy")
        .get_receipt()
        .await
        .expect("receipt")
        .contract_address
        .expect("address")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn usdc_deposit_and_payout_reconcile_with_the_chain() {
    let required = std::env::var("TESSERA_REQUIRE_CHAIN").is_ok();
    let (Some(usdc_code), Some(vault_code)) = (artifact("MockUSDC"), artifact("PayoutVault"))
    else {
        assert!(!required, "contract artifacts missing");
        return;
    };
    let Some(store) = fresh_store().await else {
        return;
    };
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|l| l.local_addr())
        .expect("port")
        .port();
    let Ok(child) = Command::new("anvil")
        .args(["--port", &port.to_string(), "--silent"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        assert!(!required, "anvil not found");
        return;
    };
    let _anvil = Anvil(child);
    let url = format!("http://127.0.0.1:{port}");
    let owner_signer: PrivateKeySigner = OWNER_KEY.parse().expect("key");
    let operator: PrivateKeySigner = OPERATOR_KEY.parse().expect("key");
    let owner = ProviderBuilder::new()
        .wallet(EthereumWallet::from(owner_signer.clone()))
        .connect_http(url.parse().expect("url"))
        .erased();
    for _ in 0..100 {
        if owner.get_block_number().await.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // Chain: mock USDC, the vault with a 10,000 USDC float, and a customer
    // wallet holding 1,000 USDC.
    let usdc = deploy(&owner, usdc_code).await;
    let args = (
        usdc,
        owner_signer.address(),
        operator.address(),
        GUARDIAN.parse::<Address>().expect("guardian"),
        U256::from(1_000_000_000_000u64),
    )
        .abi_encode_params();
    let mut code = vault_code.to_vec();
    code.extend_from_slice(&args);
    let vault = deploy(&owner, Bytes::from(code)).await;
    let token = IToken::new(usdc, &owner);
    for (to, units) in [
        (vault, 10_000_000_000u64),
        (owner_signer.address(), 1_000_000_000u64),
    ] {
        token
            .mint(to, U256::from(units))
            .send()
            .await
            .expect("mint")
            .get_receipt()
            .await
            .expect("r");
    }

    // Service: Postgres store, USDC rail journaling to Postgres, real workers.
    let chain = Arc::new(
        BaseUsdcRail::new(
            BaseUsdcConfig {
                rpc_url: url.clone(),
                vault,
                operator_key: OPERATOR_KEY.into(),
                confirmations: 2,
                receipt_timeout: Duration::from_secs(10),
                log_lookback_blocks: 10_000,
                log_chunk_blocks: 7,
                finality: rails::base_usdc::Finality::Confirmations,
            },
            Arc::new(store.clone()),
        )
        .expect("rail"),
    );
    let mut st = state(
        store.clone(),
        Arc::new(SharedSim::new(FedwireSim::new(1, FaultConfig::NONE))),
        None,
    );
    st.rails.base_usdc = Some(chain.clone());
    st.rails.base_vault = Some(chain.clone());
    st.deposit_start_block = Some(0);
    store
        .fund_usdc_treasury(10_000_000_000, "vault float")
        .await
        .expect("float");
    let (_stop, rx) = tokio::sync::watch::channel(false);
    api::workers::spawn_all(st.clone(), rx);

    // A client and its deposit address.
    let nc = store
        .create_client("Chain Co", None, None)
        .await
        .expect("client");
    let client = store
        .authenticate(&nc.api_key)
        .await
        .expect("auth")
        .expect("client");
    store
        .add_deposit_addresses(&["0x00000000000000000000000000000000000d3e05".into()])
        .await
        .expect("pool");
    let deposit = store.deposit_address(&client.id).await.expect("assign");

    // The customer sends 250.123456 USDC to it.
    token
        .transfer(deposit.parse().expect("addr"), U256::from(250_123_456u64))
        .send()
        .await
        .expect("send")
        .get_receipt()
        .await
        .expect("receipt");
    // Mine past the confirmation depth.
    for _ in 0..3 {
        owner
            .raw_request::<_, String>("evm_mine".into(), ())
            .await
            .expect("mine");
    }
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if store.balance(&client.id).await.expect("b").available[0].amount == 25_012 {
            break;
        }
        assert!(Instant::now() < deadline, "deposit never credited");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // Pay $100.00 out as USDC through the vault.
    let scope = client.id.to_string();
    let to = Address::repeat_byte(0xEE);
    let created = store
        .create_payment(
            &client,
            IdemRequest {
                scope: &scope,
                key: "usdc-1",
                method: "POST",
                path: "/v1/payments",
                hash: "h",
            },
            &NewPayment {
                amount: 10_000,
                rail: Rail::BaseUsdc,
                beneficiary: Beneficiary::Wallet {
                    name: "Fabrikam Labs".into(),
                    address: format!("{to:#x}"),
                },
                counterparty_id: None,
                description: None,
                metadata: json!({}),
            },
        )
        .await
        .expect("create");
    let id = ledger_core::PaymentId::parse(created.body["id"].as_str().expect("id")).expect("pid");
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let p = store.payment(None, &id, false).await.expect("payment");
        if p.status == PaymentStatus::Completed {
            break;
        }
        assert!(Instant::now() < deadline, "payout stuck in {:?}", p.status);
        owner
            .raw_request::<_, String>("evm_mine".into(), ())
            .await
            .expect("mine");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(
        token.balanceOf(to).call().await.expect("bal"),
        U256::from(100_000_000u64)
    );

    // The books agree with the chain: vault float, payouts and deposits.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let v = store.check_invariants().await.expect("invariants");
    assert!(v.is_empty(), "{v:#?}");
    let rec = api::reconcile::run(&st).await.expect("reconcile");
    assert!(rec.healthy, "{rec:#?}");
    let usdc_rec = rec.usdc.expect("usdc summary");
    assert_eq!(usdc_rec.vault_total_paid_units, "100000000");
    assert_eq!(usdc_rec.ledger_deposit_units, 250_123_456);
    // Every signed transaction was journaled before broadcast. Recovery runs
    // with no grace period in tests, so it may have raced the submitter and
    // tried a replacement; that replacement must reuse the same nonce, so the
    // payment can only ever consume one nonce and be paid once.
    let nonces: Vec<i64> =
        sqlx::query_scalar("SELECT DISTINCT nonce FROM chain_txs WHERE message_id = $1")
            .bind(rails::message_id_for(&id))
            .fetch_all(store.pool())
            .await
            .expect("nonces");
    assert_eq!(nonces.len(), 1, "one payment, one nonce: {nonces:?}");
}
