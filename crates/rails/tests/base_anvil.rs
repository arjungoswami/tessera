//! The USDC rail against a real EVM: anvil (from Foundry) with the compiled
//! PayoutVault. Needs `anvil` on PATH and `forge build` artifacts in
//! `contracts/out`; skipped otherwise unless `TESSERA_REQUIRE_CHAIN=1`.

#![cfg(feature = "base")]

use alloy::network::{EthereumWallet, TransactionBuilder};
use alloy::primitives::{Address, Bytes, U256};
use alloy::providers::{DynProvider, Provider, ProviderBuilder};
use alloy::rpc::types::TransactionRequest;
use alloy::signers::local::PrivateKeySigner;
use alloy::sol;
use alloy::sol_types::SolValue;
use ledger_core::{Currency, Money, PaymentId};
use rails::base_usdc::{BaseUsdcConfig, BaseUsdcRail};
use rails::{message_id_for, Beneficiary, Instruction, Rail, RailError, RailStatus, SubmitOutcome};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

// anvil's well-known development keys (public; never use outside a devnet).
const OWNER_KEY: &str = "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";
const OPERATOR_KEY: &str = "0x59c6995e998f97a5a0044966f0945389dc9e86dae88c7a8412f4603b6b78690d";
const GUARDIAN_KEY: &str = "0x5de4111afa1a4b94908f83103eb1f1706367c2e68ca870fc3fb9a804cdab365a";

sol! {
    #[sol(rpc)]
    interface ITestAdmin {
        function mint(address to, uint256 amount) external;
        function balanceOf(address a) external view returns (uint256);
        function pause() external;
    }
}

struct Anvil(Child);
impl Drop for Anvil {
    fn drop(&mut self) {
        let _ = self.0.kill();
    }
}

fn skip(why: &str) -> bool {
    assert!(std::env::var("TESSERA_REQUIRE_CHAIN").is_err(), "{why}");
    eprintln!("skipping: {why}");
    true
}

fn artifact(name: &str) -> Option<Bytes> {
    let path = format!(
        "{}/../../contracts/out/{name}.sol/{name}.json",
        env!("CARGO_MANIFEST_DIR")
    );
    let json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    let hex = json["bytecode"]["object"].as_str()?;
    alloy::primitives::hex::decode(hex).ok().map(Bytes::from)
}

fn provider(url: &str, key: &str) -> DynProvider {
    let signer: PrivateKeySigner = key.parse().expect("key");
    ProviderBuilder::new()
        .wallet(EthereumWallet::from(signer))
        .connect_http(url.parse().expect("url"))
        .erased()
}

async fn deploy(p: &DynProvider, code: Bytes) -> Address {
    let tx = TransactionRequest::default().with_deploy_code(code);
    p.send_transaction(tx)
        .await
        .expect("send deploy")
        .get_receipt()
        .await
        .expect("receipt")
        .contract_address
        .expect("contract address")
}

fn ix(n: u64, to: Address, cents: i64) -> Instruction {
    let p = PaymentId::from_suffix(format!("anvil{n}"));
    Instruction {
        message_id: message_id_for(&p),
        payment: p,
        amount: Money::new(cents, Currency::Usd),
        beneficiary: Beneficiary::Wallet {
            name: "Wallet Owner".into(),
            address: format!("{to:#x}"),
        },
        originator_name: "Client".into(),
        value_date: None,
        remittance: None,
    }
}

#[tokio::test]
async fn payout_vault_rail_on_anvil() {
    let (Some(usdc_code), Some(vault_code)) = (artifact("MockUSDC"), artifact("PayoutVault"))
    else {
        skip("contract artifacts missing (run forge build in contracts/)");
        return;
    };
    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").expect("port");
        l.local_addr().expect("addr").port()
    };
    let Ok(child) = Command::new("anvil")
        .args(["--port", &port.to_string(), "--silent"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        skip("anvil not found");
        return;
    };
    let _anvil = Anvil(child);
    let url = format!("http://127.0.0.1:{port}");
    let owner = provider(&url, OWNER_KEY);
    for _ in 0..100 {
        if owner.get_block_number().await.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // Deploy: mock USDC, then the vault (owner, operator, guardian, 1M USDC/day).
    let operator: PrivateKeySigner = OPERATOR_KEY.parse().expect("key");
    let guardian: PrivateKeySigner = GUARDIAN_KEY.parse().expect("key");
    let owner_addr: PrivateKeySigner = OWNER_KEY.parse().expect("key");
    let usdc = deploy(&owner, usdc_code).await;
    let args = (
        usdc,
        owner_addr.address(),
        operator.address(),
        guardian.address(),
        U256::from(1_000_000_000_000u64),
    )
        .abi_encode_params();
    let mut code = vault_code.to_vec();
    code.extend_from_slice(&args);
    let vault = deploy(&owner, Bytes::from(code)).await;
    let token = ITestAdmin::new(usdc, &owner);
    token
        .mint(vault, U256::from(10_000_000_000u64)) // 10,000 USDC
        .send()
        .await
        .expect("mint")
        .get_receipt()
        .await
        .expect("mint receipt");

    let rail = Arc::new(
        BaseUsdcRail::new(BaseUsdcConfig {
            rpc_url: url.clone(),
            vault,
            operator_key: OPERATOR_KEY.into(),
            confirmations: 3,
            receipt_timeout: Duration::from_secs(10),
            log_lookback_blocks: 1_000,
        })
        .expect("rail"),
    );
    let alice = Address::repeat_byte(0xA1);

    // Pay $10.50: mined, then final after the confirmation depth.
    let first = ix(1, alice, 1_050);
    let SubmitOutcome::Accepted { rail_ref } = rail.submit(&first).await.expect("submit") else {
        panic!("not accepted");
    };
    assert!(matches!(
        rail.query(&first.message_id).await.expect("query"),
        RailStatus::Pending { .. }
    ));
    owner
        .raw_request::<_, ()>("anvil_mine".into(), (U256::from(3),))
        .await
        .expect("mine");
    assert_eq!(
        rail.query(&first.message_id).await.expect("query"),
        RailStatus::Settled {
            rail_ref: rail_ref.clone()
        }
    );

    // Resending the same message pays nothing more: the vault refuses the ID.
    assert_eq!(
        rail.submit(&first).await.expect("resubmit"),
        SubmitOutcome::Accepted { rail_ref }
    );
    assert_eq!(
        token.balanceOf(alice).call().await.expect("bal"),
        U256::from(10_500_000u64)
    );

    // Concurrent payouts: the single-writer nonce manager orders them.
    let mut tasks = Vec::new();
    for n in 2..12 {
        let rail = rail.clone();
        tasks.push(tokio::spawn(async move {
            rail.submit(&ix(n, alice, 100)).await
        }));
    }
    for t in tasks {
        assert!(matches!(
            t.await.expect("join").expect("submit"),
            SubmitOutcome::Accepted { .. }
        ));
    }
    let state = rail.vault_state().await.expect("vault state");
    assert_eq!(
        state.total_paid_units,
        U256::from(10_500_000u64 + 10 * 1_000_000)
    );
    assert_eq!(
        state.balance_units,
        U256::from(10_000_000_000u64 - 10_500_000 - 10 * 1_000_000)
    );

    // Guardian pauses the vault: payouts are refused as "try later", not rejected.
    let g = provider(&url, GUARDIAN_KEY);
    ITestAdmin::new(vault, &g)
        .pause()
        .send()
        .await
        .expect("pause")
        .get_receipt()
        .await
        .expect("pause receipt");
    assert!(matches!(
        rail.submit(&ix(99, alice, 100)).await,
        Err(RailError::Unavailable(_))
    ));
    assert_eq!(
        rail.query(&ix(99, alice, 100).message_id)
            .await
            .expect("query"),
        RailStatus::NotFound
    );
}
