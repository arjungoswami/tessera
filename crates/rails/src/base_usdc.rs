//! USDC on Base, paid out through the `PayoutVault` contract
//! (contracts/src/PayoutVault.sol), and USDC deposits read from the chain.
//!
//! How a payout is kept to exactly once:
//!
//! - The vault itself refuses a message ID it has already paid, so at most
//!   one payout per payment can ever succeed on chain.
//! - Each signed transaction is recorded in the [`TxJournal`] before it is
//!   broadcast. After a crash or a timeout, the next attempt for the same
//!   payment finds the nonce it used.
//! - Nonces are chosen while holding a lock on the wallet that every service
//!   instance shares (a database advisory lock), so two instances never pick
//!   the same nonce. Once it holds the lock, an attempt checks again whether
//!   the payment was already sent or paid, so two overlapping attempts at
//!   one payment never use two nonces.
//! - A transaction that was dropped, or is stuck because fees rose, is
//!   replaced with the same nonce and higher fees, and only if the journal
//!   shows that nonce belongs to the same payment. A transaction that is
//!   still waiting in the mempool at an adequate fee is left alone.
//!
//! How finality is decided:
//!
//! - A payout counts as final once the vault reports the message ID as paid
//!   at the block that is `confirmations` deep (or at the chain's "safe"
//!   block, if configured). This does not depend on finding event logs, so a
//!   lagging log index can never make a payout look final too early.
//! - The payout event is then checked against the instruction: the recipient
//!   and amount must match. If they do not, someone else used the message ID
//!   (for example with a stolen operator key), and the payment is never
//!   reported as settled.
//!
//! Errors that may clear up on their own (vault paused, today's limit used,
//! vault short of funds) are reported as errors, so the payment stays held
//! and is retried. Errors that never will (amount above the daily limit, the
//! token refusing the recipient) are rejections, which return the money to
//! the client.
//!
//! A local private key is only for development and testnets. In production
//! the signer should be an HSM or MPC service that signs `payout` calls to
//! this vault and nothing else.

use crate::chain::{ChainTx, TxJournal};
use crate::{Beneficiary, Instruction, Rail, RailError, RailStatus, SubmitOutcome};
use alloy::network::{EthereumWallet, TransactionBuilder};
use alloy::primitives::{keccak256, Address, Bytes, B256, U256};
use alloy::providers::{DynProvider, Provider, ProviderBuilder};
use alloy::rpc::types::{BlockId, BlockNumberOrTag, Filter, TransactionRequest};
use alloy::signers::local::PrivateKeySigner;
use alloy::sol;
use alloy::sol_types::{SolCall, SolEvent};
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::OnceCell;

/// Base Sepolia chain ID.
pub const BASE_SEPOLIA_CHAIN_ID: u64 = 84_532;

/// Circle-issued USDC on Base Sepolia (testnet, no real value). Check
/// Circle's documentation before relying on it.
pub const BASE_SEPOLIA_USDC: &str = "0x036CbD53842c5426634e7929541eC2318f3dCF7e";

/// Replacement fees are at least this many percent above the previous ones
/// (nodes require a minimum increase before accepting a replacement).
const FEE_BUMP_PERCENT: u128 = 25;

/// A replacement never pays more than this multiple of the current fee estimate.
const MAX_FEE_MULTIPLE: u128 = 10;

sol! {
    #[sol(rpc)]
    interface IPayoutVault {
        function payout(bytes32 messageId, address to, uint256 amount) external;
        function executed(bytes32 messageId) external view returns (bool);
        function totalPaid() external view returns (uint256);
        function token() external view returns (address);
        function dailyLimit() external view returns (uint256);
        function remainingToday() external view returns (uint256);

        event Payout(bytes32 indexed messageId, address indexed to, uint256 amount);

        error NotOperator();
        error IsPaused();
        error AlreadyExecuted(bytes32 messageId);
        error ZeroAddress();
        error ZeroAmount();
        error InvalidRecipient();
        error DailyLimitExceeded(uint256 requested, uint256 remaining);
        error TransferFailed();
    }

    #[sol(rpc)]
    interface IERC20Balance {
        function balanceOf(address account) external view returns (uint256);
        function decimals() external view returns (uint8);
        event Transfer(address indexed from, address indexed to, uint256 value);
    }
}

/// On-chain dedupe key for a payment: keccak256 of the core's message ID.
pub fn vault_message_id(message_id: &str) -> B256 {
    keccak256(message_id.as_bytes())
}

/// USD cents to USDC base units (6 decimals): 1 cent = 10_000 units.
pub fn usd_cents_to_usdc_units(cents: i64) -> Option<U256> {
    u64::try_from(cents)
        .ok()
        .and_then(|c| c.checked_mul(10_000))
        .map(U256::from)
}

/// How a payout or deposit becomes final.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Finality {
    /// Final once it is `confirmations` blocks deep.
    Confirmations,
    /// Also wait for the chain's "safe" block (on Base: posted to Ethereum).
    /// Slower, and the right choice for real money.
    Safe,
}

#[derive(Clone)]
pub struct BaseUsdcConfig {
    pub rpc_url: String,
    pub vault: Address,
    /// Development and testnets only.
    pub operator_key: String,
    /// Blocks a payout or deposit must be under before it counts as final.
    pub confirmations: u64,
    pub finality: Finality,
    /// How long `submit` waits for the transaction to be mined.
    pub receipt_timeout: Duration,
    /// How far back to search for a payout event when none of our journaled
    /// transactions has a receipt (fallback only).
    pub log_lookback_blocks: u64,
    /// Largest block range per `eth_getLogs` call. Providers differ: some
    /// free tiers allow only 10 blocks.
    pub log_chunk_blocks: u64,
}

impl std::fmt::Debug for BaseUsdcConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BaseUsdcConfig")
            .field("rpc_url", &"<redacted>")
            .field("vault", &self.vault)
            .field("operator_key", &"<redacted>")
            .field("confirmations", &self.confirmations)
            .field("finality", &self.finality)
            .finish()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VaultState {
    pub balance_units: U256,
    pub total_paid_units: U256,
}

/// A USDC transfer into a watched address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenTransfer {
    pub tx_hash: String,
    /// The transfer's log index in its block. Only final blocks are scanned,
    /// so it never changes, and with the transaction hash it identifies the
    /// transfer whatever else a scan saw.
    pub ordinal: u32,
    pub block: u64,
    /// Lowercase 0x addresses.
    pub from: String,
    pub to: String,
    pub units: u128,
}

/// Where and how a payout for a message was mined.
#[derive(Debug, Clone)]
struct PayoutSeen {
    tx_hash: String,
    to: Address,
    amount: U256,
}

pub struct BaseUsdcRail {
    cfg: BaseUsdcConfig,
    provider: DynProvider,
    wallet: EthereumWallet,
    operator: Address,
    operator_hex: String,
    journal: Arc<dyn TxJournal>,
    chain_id: OnceCell<u64>,
    token: OnceCell<Address>,
}

fn unavailable(e: impl std::fmt::Display) -> RailError {
    RailError::Unavailable(e.to_string())
}

fn bump(previous: u128, current: u128) -> u128 {
    let bumped = previous.saturating_mul(100 + FEE_BUMP_PERCENT) / 100 + 1;
    bumped.max(current)
}

fn expected(ix: &Instruction) -> Result<(Address, U256), RailError> {
    let Beneficiary::Wallet { address, .. } = &ix.beneficiary else {
        return Err(RailError::Invalid("USDC payouts need a wallet".into()));
    };
    let to: Address = address
        .parse()
        .map_err(|e| RailError::Invalid(format!("address: {e}")))?;
    let amount = usd_cents_to_usdc_units(ix.amount.minor())
        .ok_or_else(|| RailError::Invalid("amount".into()))?;
    Ok((to, amount))
}

impl BaseUsdcRail {
    pub fn new(cfg: BaseUsdcConfig, journal: Arc<dyn TxJournal>) -> Result<Self, RailError> {
        let signer: PrivateKeySigner = cfg
            .operator_key
            .parse()
            .map_err(|_| RailError::Invalid("operator key is not a valid private key".into()))?;
        let operator = signer.address();
        let wallet = EthereumWallet::from(signer);
        let url = cfg
            .rpc_url
            .parse()
            .map_err(|_| RailError::Invalid("rpc url is not a valid URL".into()))?;
        // Public and free-tier RPC providers rate limit (HTTP 429). Retry
        // those with backoff instead of failing the pass.
        let client = alloy::rpc::client::ClientBuilder::default()
            .layer(alloy::transports::layers::RetryBackoffLayer::new(
                8, 400, 300,
            ))
            .http(url);
        let provider = ProviderBuilder::new()
            .wallet(wallet.clone())
            .connect_client(client)
            .erased();
        Ok(Self {
            cfg,
            provider,
            wallet,
            operator,
            operator_hex: format!("{operator:#x}"),
            journal,
            chain_id: OnceCell::new(),
            token: OnceCell::new(),
        })
    }

    pub fn operator(&self) -> Address {
        self.operator
    }

    pub fn vault_address(&self) -> String {
        format!("{:#x}", self.cfg.vault)
    }

    pub fn confirmations(&self) -> u64 {
        self.cfg.confirmations
    }

    pub fn log_chunk_blocks(&self) -> u64 {
        self.cfg.log_chunk_blocks.max(1)
    }

    fn vault(&self) -> IPayoutVault::IPayoutVaultInstance<&DynProvider> {
        IPayoutVault::new(self.cfg.vault, &self.provider)
    }

    /// The token the vault pays out (USDC).
    pub async fn token(&self) -> Result<Address, RailError> {
        self.token
            .get_or_try_init(|| async { self.vault().token().call().await.map_err(unavailable) })
            .await
            .copied()
    }

    async fn chain_id(&self) -> Result<u64, RailError> {
        self.chain_id
            .get_or_try_init(|| async { self.provider.get_chain_id().await.map_err(unavailable) })
            .await
            .copied()
    }

    pub async fn block_number(&self) -> Result<u64, RailError> {
        self.provider.get_block_number().await.map_err(unavailable)
    }

    /// The newest block whose contents count as final under the configured
    /// rule. `None` if the chain is not that long yet.
    pub async fn final_block(&self) -> Result<Option<u64>, RailError> {
        let latest = self.block_number().await?;
        let Some(deep) = (latest + 1).checked_sub(self.cfg.confirmations.max(1)) else {
            return Ok(None);
        };
        if self.cfg.finality == Finality::Confirmations {
            return Ok(Some(deep));
        }
        let safe = self
            .provider
            .get_block_by_number(BlockNumberOrTag::Safe)
            .await
            .map_err(unavailable)?
            .map(|b| b.header.number);
        Ok(safe.map(|s| s.min(deep)))
    }

    /// Check at startup that the vault and token are what we expect, so a
    /// wrong address fails loudly instead of paying the wrong thing.
    pub async fn check_setup(&self) -> Result<(), RailError> {
        let code = self
            .provider
            .get_code_at(self.cfg.vault)
            .await
            .map_err(unavailable)?;
        if code.is_empty() {
            return Err(RailError::Invalid(
                "no contract at the vault address".into(),
            ));
        }
        let token = self.token().await?;
        let decimals = IERC20Balance::new(token, &self.provider)
            .decimals()
            .call()
            .await
            .map_err(unavailable)?;
        if decimals != 6 {
            return Err(RailError::Invalid(format!(
                "the vault's token has {decimals} decimals; USDC has 6"
            )));
        }
        Ok(())
    }

    /// Whether the operator account has code attached. A plain key account
    /// has none; code here (for example an EIP-7702 delegation) means someone
    /// with the operator key has changed what the account does, and the vault
    /// should be paused while it is investigated.
    pub async fn operator_has_code(&self) -> Result<bool, RailError> {
        let code: Bytes = self
            .provider
            .get_code_at(self.operator)
            .await
            .map_err(unavailable)?;
        Ok(!code.is_empty())
    }

    /// The vault's token balance and lifetime payouts, for reconciliation.
    pub async fn vault_state(&self) -> Result<VaultState, RailError> {
        let token = self.token().await?;
        let balance_units = IERC20Balance::new(token, &self.provider)
            .balanceOf(self.cfg.vault)
            .call()
            .await
            .map_err(unavailable)?;
        let total_paid_units = self.vault().totalPaid().call().await.map_err(unavailable)?;
        Ok(VaultState {
            balance_units,
            total_paid_units,
        })
    }

    /// Token balance of an address (deposit address reconciliation).
    pub async fn token_balance(&self, owner: Address) -> Result<U256, RailError> {
        let token = self.token().await?;
        IERC20Balance::new(token, &self.provider)
            .balanceOf(owner)
            .call()
            .await
            .map_err(unavailable)
    }

    /// USDC transfers into any of `watched` (lowercase 0x addresses) in
    /// blocks `[from, to]`, read in ranges the provider accepts.
    pub async fn scan_deposits(
        &self,
        from: u64,
        to: u64,
        watched: &BTreeSet<String>,
    ) -> Result<Vec<TokenTransfer>, RailError> {
        if watched.is_empty() || from > to {
            return Ok(Vec::new());
        }
        let mut raw = Vec::new();
        let mut start = from;
        while start <= to {
            let end = to.min(start + self.log_chunk_blocks() - 1);
            raw.extend(self.scan_chunk(start, end, watched).await?);
            start = end + 1;
        }
        // Identify each transfer by its log index in the block. That is fixed
        // once the block is final, unlike a count of the transfers this scan
        // happened to see, which changes with the watched set or with logs a
        // lagging provider has not returned yet.
        raw.sort_by_key(|(t, log_index)| (t.block, *log_index));
        Ok(raw
            .into_iter()
            .map(|(mut t, log_index)| {
                t.ordinal = u32::try_from(log_index).unwrap_or(u32::MAX);
                t
            })
            .collect())
    }

    async fn scan_chunk(
        &self,
        from: u64,
        to: u64,
        watched: &BTreeSet<String>,
    ) -> Result<Vec<(TokenTransfer, u64)>, RailError> {
        let token = self.token().await?;
        let mut out = Vec::new();
        // Keep each request's topic list bounded.
        let addresses: Vec<B256> = watched
            .iter()
            .filter_map(|a| a.parse::<Address>().ok())
            .map(|a| a.into_word())
            .collect();
        for group in addresses.chunks(200) {
            let filter = Filter::new()
                .address(token)
                .event_signature(IERC20Balance::Transfer::SIGNATURE_HASH)
                .topic2(group.to_vec())
                .from_block(from)
                .to_block(to);
            let logs = self.provider.get_logs(&filter).await.map_err(unavailable)?;
            for log in logs {
                let (Some(tx), Some(idx), Some(block)) =
                    (log.transaction_hash, log.log_index, log.block_number)
                else {
                    continue;
                };
                let Ok(ev) = log.log_decode::<IERC20Balance::Transfer>() else {
                    continue;
                };
                let t = ev.inner.data;
                let to_addr = format!("{:#x}", t.to);
                if !watched.contains(&to_addr) {
                    continue;
                }
                out.push((
                    TokenTransfer {
                        tx_hash: format!("{tx:#x}"),
                        ordinal: 0,
                        block,
                        from: format!("{:#x}", t.from),
                        to: to_addr,
                        units: u128::try_from(t.value).unwrap_or(u128::MAX),
                    },
                    idx,
                ));
            }
        }
        Ok(out)
    }

    /// Our journaled transactions for a message, from this operator wallet only.
    async fn our_txs(&self, message_id: &str) -> Result<Vec<ChainTx>, RailError> {
        Ok(self
            .journal
            .all(message_id)
            .await?
            .into_iter()
            .filter(|t| t.wallet == self.operator_hex)
            .collect())
    }

    fn decode_payout(&self, id: B256, logs: &[alloy::rpc::types::Log]) -> Option<(Address, U256)> {
        logs.iter()
            .filter(|l| l.address() == self.cfg.vault)
            .filter_map(|l| l.log_decode::<IPayoutVault::Payout>().ok())
            .map(|l| l.inner.data)
            .find(|p| p.messageId == id)
            .map(|p| (p.to, p.amount))
    }

    /// Find the transaction that paid a message, with its recipient and
    /// amount. First from the receipts of our own journaled transactions (no
    /// log queries needed, so it works with any provider); otherwise by
    /// searching the vault's events in chunks the provider accepts.
    async fn find_payout(
        &self,
        id: B256,
        message_id: &str,
    ) -> Result<Option<PayoutSeen>, RailError> {
        for tx in self.our_txs(message_id).await? {
            let Ok(hash) = tx.tx_hash.parse::<B256>() else {
                continue;
            };
            let receipt = self
                .provider
                .get_transaction_receipt(hash)
                .await
                .map_err(unavailable)?;
            if let Some(r) = receipt.filter(|r| r.status()) {
                if let Some((to, amount)) = self.decode_payout(id, r.inner.logs()) {
                    return Ok(Some(PayoutSeen {
                        tx_hash: tx.tx_hash,
                        to,
                        amount,
                    }));
                }
            }
        }
        let latest = self.block_number().await?;
        let floor = latest.saturating_sub(self.cfg.log_lookback_blocks);
        let chunk = self.log_chunk_blocks();
        let mut to = latest;
        loop {
            let from = to.saturating_sub(chunk - 1).max(floor);
            let filter = Filter::new()
                .address(self.cfg.vault)
                .event_signature(IPayoutVault::Payout::SIGNATURE_HASH)
                .topic1(id)
                .from_block(from)
                .to_block(to);
            let logs = self.provider.get_logs(&filter).await.map_err(unavailable)?;
            if let Some(l) = logs.first() {
                if let (Some(tx), Some((to_addr, amount))) = (
                    l.transaction_hash,
                    self.decode_payout(id, std::slice::from_ref(l)),
                ) {
                    return Ok(Some(PayoutSeen {
                        tx_hash: format!("{tx:#x}"),
                        to: to_addr,
                        amount,
                    }));
                }
            }
            if from <= floor {
                return Ok(None);
            }
            to = from - 1;
        }
    }

    /// A journaled transaction for this message that is still waiting in the
    /// mempool, and whether its fee is still enough to be mined. A
    /// transaction mined after block `seen` also counts as waiting (with an
    /// adequate fee): the caller judged the vault at `seen`, so it has not
    /// yet seen what that transaction did.
    async fn waiting_in_mempool(
        &self,
        message_id: &str,
        seen: u64,
    ) -> Result<Option<(ChainTx, bool)>, RailError> {
        for tx in self.our_txs(message_id).await? {
            let Ok(hash) = tx.tx_hash.parse::<B256>() else {
                continue;
            };
            let Some(t) = self
                .provider
                .get_transaction_by_hash(hash)
                .await
                .map_err(unavailable)?
            else {
                continue;
            };
            match t.block_number {
                Some(b) if b > seen => return Ok(Some((tx, true))),
                Some(_) => continue,
                None => {}
            }
            let base = self
                .provider
                .get_block_by_number(BlockNumberOrTag::Latest)
                .await
                .map_err(unavailable)?
                .and_then(|b| b.header.base_fee_per_gas)
                .map(u128::from)
                .unwrap_or(0);
            let adequate = tx.max_fee_per_gas >= base;
            return Ok(Some((tx, adequate)));
        }
        Ok(None)
    }

    async fn executed_at(&self, id: B256, block: u64) -> Result<bool, RailError> {
        self.vault()
            .executed(id)
            .block(BlockId::number(block))
            .call()
            .await
            .map_err(unavailable)
    }

    /// The payout's status, judged at the final block.
    ///
    /// - Not paid even at the latest block: if one of our transactions is
    ///   waiting in the mempool at an adequate fee, this is an error (so
    ///   recovery waits instead of sending again); otherwise `NotFound`.
    /// - Paid at the final block: `Settled`. Paid only at a newer block:
    ///   `Pending`.
    /// - When `expect` is given, the payout event must match it; a mismatch
    ///   is an error and is never reported as settled.
    async fn status_of(
        &self,
        id: B256,
        message_id: &str,
        expect: Option<(Address, U256)>,
    ) -> Result<RailStatus, RailError> {
        let latest = self.block_number().await?;
        if !self.executed_at(id, latest).await? {
            if let Some((tx, true)) = self.waiting_in_mempool(message_id, latest).await? {
                return Err(RailError::Unavailable(format!(
                    "payout transaction {} is waiting in the mempool",
                    tx.tx_hash
                )));
            }
            return Ok(RailStatus::NotFound);
        }
        let seen = self.find_payout(id, message_id).await?;
        if let (Some(s), Some((to, amount))) = (&seen, expect) {
            if s.to != to || s.amount != amount {
                let msg = format!(
                    "PAYOUT MISMATCH for {message_id}: the vault paid {} units to {:#x} in {}, \
                     but the payment is for {amount} units to {to:#x}. The operator key may be \
                     compromised; pause the vault.",
                    s.amount, s.to, s.tx_hash
                );
                eprintln!("base_usdc: {msg}");
                return Err(RailError::Invalid(msg));
            }
        }
        // When we know what the payout should be, it counts only once its
        // event has been found and checked. If the event cannot be found yet
        // (a lagging log index, or older than the lookback window), keep
        // asking rather than settle unchecked.
        let rail_ref = match (seen, expect) {
            (Some(s), _) => s.tx_hash,
            (None, Some(_)) => {
                return Err(RailError::Unavailable(format!(
                    "the vault executed {message_id} but its Payout event was not found yet; \
                     waiting to check the recipient and amount"
                )))
            }
            (None, None) => format!("vault:{id:#x}"),
        };
        let is_final = match self.final_block().await? {
            Some(b) => self.executed_at(id, b).await?,
            None => false,
        };
        Ok(if is_final {
            RailStatus::Settled { rail_ref }
        } else {
            RailStatus::Pending { rail_ref }
        })
    }

    /// Map a revert from the vault to an outcome (or a retryable error).
    async fn revert_outcome(
        &self,
        id: B256,
        ix: &Instruction,
        amount: U256,
        e: alloy::contract::Error,
    ) -> Result<SubmitOutcome, RailError> {
        use IPayoutVault::IPayoutVaultErrors as E;
        match e.as_decoded_interface_error::<E>() {
            Some(E::AlreadyExecuted(_)) => {
                match self
                    .status_of(id, &ix.message_id, Some(expected(ix)?))
                    .await?
                {
                    RailStatus::Settled { rail_ref } | RailStatus::Pending { rail_ref } => {
                        Ok(SubmitOutcome::Accepted { rail_ref })
                    }
                    _ => Ok(SubmitOutcome::Unknown),
                }
            }
            Some(E::ZeroAddress(_)) | Some(E::ZeroAmount(_)) | Some(E::InvalidRecipient(_)) => {
                Ok(SubmitOutcome::Rejected {
                    reason: "invalid payout: the recipient or amount is not allowed".into(),
                })
            }
            Some(E::IsPaused(_)) => Err(unavailable("vault is paused")),
            Some(E::DailyLimitExceeded(x)) => {
                let limit = self
                    .vault()
                    .dailyLimit()
                    .call()
                    .await
                    .map_err(unavailable)?;
                if x.requested > limit {
                    Ok(SubmitOutcome::Rejected {
                        reason: format!(
                            "the amount is larger than the vault's whole daily limit ({limit} units)"
                        ),
                    })
                } else {
                    Err(unavailable(format!(
                        "vault daily limit: requested {}, remaining today {}",
                        x.requested, x.remaining
                    )))
                }
            }
            Some(E::TransferFailed(_)) => {
                let state = self.vault_state().await?;
                if state.balance_units >= amount {
                    Ok(SubmitOutcome::Rejected {
                        reason: "the token refused the transfer; the recipient may be blocked by the issuer"
                            .into(),
                    })
                } else {
                    Err(unavailable("the vault does not hold enough USDC"))
                }
            }
            Some(E::NotOperator(_)) => Err(unavailable("signer is not the vault operator")),
            None => Err(unavailable(e)),
        }
    }
}

#[async_trait::async_trait]
impl Rail for BaseUsdcRail {
    async fn submit(&self, ix: &Instruction) -> Result<SubmitOutcome, RailError> {
        let (to, amount) = expected(ix)?;
        let id = vault_message_id(&ix.message_id);

        // Already paid (an earlier attempt landed): report it, send nothing.
        match self
            .status_of(id, &ix.message_id, Some((to, amount)))
            .await?
        {
            RailStatus::NotFound => {}
            RailStatus::Settled { rail_ref } | RailStatus::Pending { rail_ref } => {
                return Ok(SubmitOutcome::Accepted { rail_ref })
            }
            RailStatus::Rejected { reason } => return Ok(SubmitOutcome::Rejected { reason }),
        }

        // Simulate first: a revert here (paused, limit, already paid) costs nothing.
        let gas = match self
            .vault()
            .payout(id, to, amount)
            .from(self.operator)
            .estimate_gas()
            .await
        {
            Ok(g) => g,
            Err(e) => return self.revert_outcome(id, ix, amount, e).await,
        };

        let pending = {
            // One writer per wallet, across every service instance.
            let _lock = self.journal.lock_wallet(&self.operator_hex).await?;
            // Another attempt at this payment (the submitter and the recovery
            // job can overlap) may have sent or landed the payout while this
            // one waited for the lock. Ask again now that no other attempt
            // can send: a transaction still in the mempool makes this an
            // error, so nothing new is sent.
            match self
                .status_of(id, &ix.message_id, Some((to, amount)))
                .await?
            {
                RailStatus::NotFound => {}
                RailStatus::Settled { rail_ref } | RailStatus::Pending { rail_ref } => {
                    return Ok(SubmitOutcome::Accepted { rail_ref })
                }
                RailStatus::Rejected { reason } => return Ok(SubmitOutcome::Rejected { reason }),
            }
            let mined = self
                .provider
                .get_transaction_count(self.operator)
                .latest()
                .await
                .map_err(unavailable)?;
            let fees = self
                .provider
                .estimate_eip1559_fees()
                .await
                .map_err(unavailable)?;
            let previous = self.our_txs(&ix.message_id).await?.into_iter().next();
            let owns = |p: &ChainTx| {
                let journal = self.journal.clone();
                let (w, n, m) = (p.wallet.clone(), p.nonce, p.message_id.clone());
                async move {
                    Ok::<bool, RailError>(
                        journal.nonce_owner(&w, n).await?.as_deref() == Some(m.as_str()),
                    )
                }
            };
            let (nonce, max_fee, priority) = match previous {
                // Our earlier transaction was dropped or is underpriced, and
                // its nonce is unused and still ours: replace it.
                Some(p) if p.nonce >= mined && owns(&p).await? => {
                    let cap_fee = fees.max_fee_per_gas.saturating_mul(MAX_FEE_MULTIPLE);
                    let max_fee = bump(p.max_fee_per_gas, fees.max_fee_per_gas);
                    let priority = bump(p.max_priority_fee_per_gas, fees.max_priority_fee_per_gas);
                    if max_fee > cap_fee {
                        return Err(unavailable(format!(
                            "replacing {} would exceed the fee cap; waiting",
                            p.tx_hash
                        )));
                    }
                    (p.nonce, max_fee, priority.min(max_fee))
                }
                _ => {
                    let pending_count = self
                        .provider
                        .get_transaction_count(self.operator)
                        .pending()
                        .await
                        .map_err(unavailable)?;
                    let journaled_next = self
                        .journal
                        .max_nonce(&self.operator_hex)
                        .await?
                        .map(|n| n + 1)
                        .unwrap_or(0);
                    (
                        pending_count.max(journaled_next),
                        fees.max_fee_per_gas,
                        fees.max_priority_fee_per_gas,
                    )
                }
            };
            let req = TransactionRequest::default()
                .with_from(self.operator)
                .with_to(self.cfg.vault)
                .with_input(
                    IPayoutVault::payoutCall {
                        messageId: id,
                        to,
                        amount,
                    }
                    .abi_encode(),
                )
                .with_nonce(nonce)
                .with_chain_id(self.chain_id().await?)
                .with_gas_limit(gas.saturating_mul(12) / 10)
                .with_max_fee_per_gas(max_fee)
                .with_max_priority_fee_per_gas(priority);
            let envelope = req.build(&self.wallet).await.map_err(unavailable)?;
            let tx_hash = format!("{:#x}", envelope.tx_hash());

            // Write before broadcast.
            self.journal
                .record(&ChainTx {
                    message_id: ix.message_id.clone(),
                    wallet: self.operator_hex.clone(),
                    nonce,
                    tx_hash: tx_hash.clone(),
                    max_fee_per_gas: max_fee,
                    max_priority_fee_per_gas: priority,
                })
                .await?;

            match self.provider.send_tx_envelope(envelope).await {
                Ok(p) => p,
                Err(e) => {
                    // The node may still have taken it ("already known").
                    // Recovery will ask before doing anything else.
                    eprintln!("base_usdc: broadcast of {tx_hash} failed: {e}");
                    return Ok(SubmitOutcome::Unknown);
                }
            }
        };

        let tx_hash = format!("{:#x}", pending.tx_hash());
        match pending
            .with_timeout(Some(self.cfg.receipt_timeout))
            .get_receipt()
            .await
        {
            Ok(r) if r.status() => Ok(SubmitOutcome::Accepted { rail_ref: tx_hash }),
            // Reverted on chain (for example it lost a race with an earlier
            // attempt): ask the vault what actually happened.
            Ok(_) => match self
                .status_of(id, &ix.message_id, Some((to, amount)))
                .await?
            {
                RailStatus::Settled { rail_ref } | RailStatus::Pending { rail_ref } => {
                    Ok(SubmitOutcome::Accepted { rail_ref })
                }
                _ => Ok(SubmitOutcome::Unknown),
            },
            // Not mined in time: it may still land. Recovery will ask.
            Err(_) => Ok(SubmitOutcome::Unknown),
        }
    }

    async fn query(&self, message_id: &str) -> Result<RailStatus, RailError> {
        self.status_of(vault_message_id(message_id), message_id, None)
            .await
    }

    async fn query_for(&self, ix: &Instruction) -> Result<RailStatus, RailError> {
        let expect = expected(ix)?;
        self.status_of(
            vault_message_id(&ix.message_id),
            &ix.message_id,
            Some(expect),
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cents_to_units() {
        assert_eq!(
            usd_cents_to_usdc_units(1050),
            Some(U256::from(10_500_000u64))
        );
        assert_eq!(usd_cents_to_usdc_units(-1), None);
    }

    #[test]
    fn message_id_hash_is_stable() {
        assert_eq!(vault_message_id("msg_pay_1"), keccak256(b"msg_pay_1"));
    }

    #[test]
    fn replacement_fees_always_rise_enough() {
        assert_eq!(bump(100, 0), 126);
        assert_eq!(bump(100, 500), 500);
        assert!(bump(u128::MAX, 0) > 0);
    }
}
