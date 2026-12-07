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
use rails::chain::MemoryJournal;
use rails::{message_id_for, Beneficiary, Instruction, Rail, RailError, RailStatus, SubmitOutcome};
use std::collections::BTreeSet;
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

    #[sol(rpc)]
    interface ITransfer {
        function transfer(address to, uint256 amount) external returns (bool);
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

struct Chain {
    _anvil: Anvil,
    url: String,
    owner: DynProvider,
    usdc: Address,
    vault: Address,
}

/// Start anvil, deploy MockUSDC and the vault (1M USDC/day limit), fund the
/// vault with 10,000 USDC. `None` if the toolchain or artifacts are missing.
async fn chain() -> Option<Chain> {
    let (Some(usdc_code), Some(vault_code)) = (artifact("MockUSDC"), artifact("PayoutVault"))
    else {
        skip("contract artifacts missing (run forge build in contracts/)");
        return None;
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
        return None;
    };
    let anvil = Anvil(child);
    let url = format!("http://127.0.0.1:{port}");
    let owner = provider(&url, OWNER_KEY);
    for _ in 0..100 {
        if owner.get_block_number().await.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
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
    ITestAdmin::new(usdc, &owner)
        .mint(vault, U256::from(10_000_000_000u64))
        .send()
        .await
        .expect("mint")
        .get_receipt()
        .await
        .expect("mint receipt");
    Some(Chain {
        _anvil: anvil,
        url,
        owner,
        usdc,
        vault,
    })
}

fn rail(
    c: &Chain,
    confirmations: u64,
    receipt_timeout: Duration,
    journal: Arc<MemoryJournal>,
) -> Arc<BaseUsdcRail> {
    Arc::new(
        BaseUsdcRail::new(
            BaseUsdcConfig {
                rpc_url: c.url.clone(),
                vault: c.vault,
                operator_key: OPERATOR_KEY.into(),
                confirmations,
                receipt_timeout,
                log_lookback_blocks: 1_000,
                log_chunk_blocks: 7,
                finality: rails::base_usdc::Finality::Confirmations,
            },
            journal,
        )
        .expect("rail"),
    )
}

#[tokio::test]
async fn payout_vault_rail_on_anvil() {
    let Some(c) = chain().await else { return };
    let (owner, usdc, vault, url) = (&c.owner, c.usdc, c.vault, c.url.clone());
    let token = ITestAdmin::new(usdc, owner);
    let rail = rail(
        &c,
        3,
        Duration::from_secs(10),
        Arc::new(MemoryJournal::default()),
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

/// A payout that is not mined in time is replaced at the same nonce with
/// higher fees, and only one version is ever mined.
#[tokio::test]
async fn stuck_payout_is_replaced_at_the_same_nonce() {
    let Some(c) = chain().await else { return };
    c.owner
        .raw_request::<_, ()>("evm_setAutomine".into(), (false,))
        .await
        .expect("automine off");
    let journal = Arc::new(MemoryJournal::default());
    let rail = rail(&c, 1, Duration::from_millis(500), journal.clone());
    let bob = Address::repeat_byte(0xB0);
    let i = ix(500, bob, 2_500);

    assert_eq!(
        rail.submit(&i).await.expect("first"),
        SubmitOutcome::Unknown
    );
    // Still waiting in the mempool at a fair fee: a second attempt leaves it alone.
    assert!(
        rail.submit(&i).await.is_err(),
        "must not replace a healthy pending transaction"
    );
    assert_eq!(journal.all().len(), 1);
    // The node drops it (as nodes do under load): now it is replaced, same nonce.
    let first_hash = journal.all()[0].tx_hash.clone();
    c.owner
        .raw_request::<_, serde_json::Value>("anvil_dropTransaction".into(), (first_hash,))
        .await
        .expect("drop");
    assert_eq!(
        rail.submit(&i).await.expect("replacement"),
        SubmitOutcome::Unknown
    );
    let sent = journal.all();
    assert_eq!(sent.len(), 2, "{sent:?}");
    assert_eq!(
        sent[0].nonce, sent[1].nonce,
        "replacement must reuse the nonce"
    );
    assert!(sent[1].max_priority_fee_per_gas > sent[0].max_priority_fee_per_gas);

    c.owner
        .raw_request::<_, String>("evm_mine".into(), ())
        .await
        .expect("mine");
    let status = rail.query(&i.message_id).await.expect("query");
    let RailStatus::Settled { rail_ref } = status else {
        panic!("expected settled, got {status:?}");
    };
    assert_eq!(
        rail_ref, sent[1].tx_hash,
        "the replacement is the one mined"
    );
    let token = ITestAdmin::new(c.usdc, &c.owner);
    assert_eq!(
        token.balanceOf(bob).call().await.expect("bal"),
        U256::from(25_000_000u64)
    );
    // A further resend finds it paid and sends nothing.
    assert!(matches!(
        rail.submit(&i).await.expect("again"),
        SubmitOutcome::Accepted { .. }
    ));
    assert_eq!(journal.all().len(), 2);
}

/// Several attempts at the same payment at once (for example the submitter
/// and the recovery job) send one transaction with one nonce. An attempt
/// that waited for the wallet lock must notice that another attempt already
/// sent or landed the payout, and send nothing itself.
#[tokio::test]
async fn simultaneous_attempts_at_one_payment_use_one_nonce() {
    let Some(c) = chain().await else { return };
    let journal = Arc::new(MemoryJournal::default());
    let rail = rail(&c, 1, Duration::from_secs(10), journal.clone());
    let carol = Address::repeat_byte(0xC0);
    for round in 0..5u64 {
        let i = ix(700 + round, carol, 100);
        let mut tasks = Vec::new();
        for _ in 0..6 {
            let (rail, i) = (rail.clone(), i.clone());
            tasks.push(tokio::spawn(async move { rail.submit(&i).await }));
        }
        for t in tasks {
            // Each attempt either reports the payout or asks to be retried
            // later; none may fail outright or be rejected.
            match t.await.expect("join") {
                Ok(SubmitOutcome::Accepted { .. } | SubmitOutcome::Unknown) => {}
                Err(RailError::Unavailable(_)) => {}
                other => panic!("unexpected outcome {other:?}"),
            }
        }
        let nonces: BTreeSet<u64> = journal
            .all()
            .iter()
            .filter(|t| t.message_id == i.message_id)
            .map(|t| t.nonce)
            .collect();
        assert_eq!(
            nonces.len(),
            1,
            "round {round}: one payment, one nonce: {nonces:?}"
        );
    }
    let token = ITestAdmin::new(c.usdc, &c.owner);
    assert_eq!(
        token.balanceOf(carol).call().await.expect("bal"),
        U256::from(5_000_000u64)
    );
}

/// The deposit scanner finds transfers into watched addresses only.
#[tokio::test]
async fn deposit_scanner_finds_watched_transfers() {
    let Some(c) = chain().await else { return };
    let token = ITestAdmin::new(c.usdc, &c.owner);
    let owner: PrivateKeySigner = OWNER_KEY.parse().expect("key");
    token
        .mint(owner.address(), U256::from(100_000_000u64))
        .send()
        .await
        .expect("mint")
        .get_receipt()
        .await
        .expect("receipt");
    let watched_addr = Address::repeat_byte(0xD1);
    let other = Address::repeat_byte(0xD2);
    for (to, units) in [(watched_addr, 12_345_678u64), (other, 1_000_000u64)] {
        ITransfer::new(c.usdc, &c.owner)
            .transfer(to, U256::from(units))
            .send()
            .await
            .expect("transfer")
            .get_receipt()
            .await
            .expect("receipt");
    }
    let rail = rail(
        &c,
        1,
        Duration::from_secs(5),
        Arc::new(MemoryJournal::default()),
    );
    let latest = rail.block_number().await.expect("block");
    let watched: BTreeSet<String> = [format!("{watched_addr:#x}")].into();
    let found = rail.scan_deposits(0, latest, &watched).await.expect("scan");
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].units, 12_345_678);
    assert_eq!(found[0].from, format!("{:#x}", owner.address()));
    assert_eq!(
        rail.token_balance(watched_addr).await.expect("bal"),
        U256::from(12_345_678u64)
    );
}
