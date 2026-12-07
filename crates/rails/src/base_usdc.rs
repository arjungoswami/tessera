//! USDC on Base, through the `PayoutVault` contract (contracts/src/PayoutVault.sol).
//!
//! Exactly-once is enforced twice: the core never resends with a new message
//! ID, and the vault itself refuses a `messageId` it has already paid. So the
//! recovery path can always resend safely: at most one payout per ID can ever
//! succeed on chain, whatever the core does.
//!
//! - **Single writer per wallet.** Nonces are assigned under one async lock,
//!   in order, so concurrent payouts can't race for the same nonce. On a
//!   nonce error the counter is resynced from the chain.
//! - **Finality.** `submit` returns `Accepted` once the payout is mined;
//!   `query` reports `Pending` until the configured confirmation depth and
//!   `Settled` after it. The core marks a payment `completed` only on `Settled`.
//! - **Transient refusals** (vault paused, daily limit reached, vault
//!   underfunded) are reported as errors, not rejections: the payment stays
//!   held and is retried, rather than bounced back to the client.
//! - **Keys.** A local private key is for devnets and testnets only. In
//!   production the signer is an HSM/MPC service behind the same interface.

use crate::{Beneficiary, Instruction, Rail, RailError, RailStatus, SubmitOutcome};
use alloy::network::EthereumWallet;
use alloy::primitives::{keccak256, Address, B256, U256};
use alloy::providers::{DynProvider, Provider, ProviderBuilder};
use alloy::rpc::types::Filter;
use alloy::signers::local::PrivateKeySigner;
use alloy::sol;
use alloy::sol_types::SolEvent;
use std::time::Duration;
use tokio::sync::Mutex;

/// Base Sepolia chain ID.
pub const BASE_SEPOLIA_CHAIN_ID: u64 = 84_532;

/// Circle-issued USDC on Base Sepolia (testnet, no real value). Check
/// Circle's documentation before relying on it.
pub const BASE_SEPOLIA_USDC: &str = "0x036CbD53842c5426634e7929541eC2318f3dCF7e";

sol! {
    #[sol(rpc)]
    interface IPayoutVault {
        function payout(bytes32 messageId, address to, uint256 amount) external;
        function executed(bytes32 messageId) external view returns (bool);
        function totalPaid() external view returns (uint256);
        function token() external view returns (address);
        function remainingToday() external view returns (uint256);

        event Payout(bytes32 indexed messageId, address indexed to, uint256 amount);

        error NotOperator();
        error IsPaused();
        error AlreadyExecuted(bytes32 messageId);
        error ZeroAddress();
        error ZeroAmount();
        error DailyLimitExceeded(uint256 requested, uint256 remaining);
        error TransferFailed();
    }

    #[sol(rpc)]
    interface IERC20Balance {
        function balanceOf(address account) external view returns (uint256);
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

#[derive(Debug, Clone)]
pub struct BaseUsdcConfig {
    pub rpc_url: String,
    pub vault: Address,
    /// Testnet/devnet only.
    pub operator_key: String,
    /// Blocks to wait before treating a payout as final.
    pub confirmations: u64,
    /// How long `submit` waits for the transaction to be mined.
    pub receipt_timeout: Duration,
    /// How far back `query` searches for the payout event.
    pub log_lookback_blocks: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VaultState {
    pub balance_units: U256,
    pub total_paid_units: U256,
}

pub struct BaseUsdcRail {
    cfg: BaseUsdcConfig,
    provider: DynProvider,
    operator: Address,
    /// Next nonce for the operator wallet; `None` means "read from chain".
    nonce: Mutex<Option<u64>>,
}

fn unavailable(e: impl std::fmt::Display) -> RailError {
    RailError::Unavailable(e.to_string())
}

impl BaseUsdcRail {
    pub fn new(cfg: BaseUsdcConfig) -> Result<Self, RailError> {
        let signer: PrivateKeySigner = cfg
            .operator_key
            .parse()
            .map_err(|e| RailError::Invalid(format!("operator key: {e}")))?;
        let operator = signer.address();
        let url = cfg
            .rpc_url
            .parse()
            .map_err(|e| RailError::Invalid(format!("rpc url: {e}")))?;
        let provider = ProviderBuilder::new()
            .wallet(EthereumWallet::from(signer))
            .connect_http(url)
            .erased();
        Ok(Self {
            cfg,
            provider,
            operator,
            nonce: Mutex::new(None),
        })
    }

    pub fn operator(&self) -> Address {
        self.operator
    }

    fn vault(&self) -> IPayoutVault::IPayoutVaultInstance<&DynProvider> {
        IPayoutVault::new(self.cfg.vault, &self.provider)
    }

    /// The vault's token balance and lifetime payouts, for reconciliation.
    pub async fn vault_state(&self) -> Result<VaultState, RailError> {
        let vault = self.vault();
        let token = vault.token().call().await.map_err(unavailable)?;
        let balance_units = IERC20Balance::new(token, &self.provider)
            .balanceOf(self.cfg.vault)
            .call()
            .await
            .map_err(unavailable)?;
        let total_paid_units = vault.totalPaid().call().await.map_err(unavailable)?;
        Ok(VaultState {
            balance_units,
            total_paid_units,
        })
    }

    /// Find the payout event for an ID: (tx hash, block number).
    async fn find_payout(&self, id: B256) -> Result<Option<(String, u64)>, RailError> {
        let latest = self
            .provider
            .get_block_number()
            .await
            .map_err(unavailable)?;
        let filter = Filter::new()
            .address(self.cfg.vault)
            .event_signature(IPayoutVault::Payout::SIGNATURE_HASH)
            .topic1(id)
            .from_block(latest.saturating_sub(self.cfg.log_lookback_blocks))
            .to_block(latest);
        let logs = self.provider.get_logs(&filter).await.map_err(unavailable)?;
        Ok(logs
            .first()
            .and_then(|l| Some((format!("{:#x}", l.transaction_hash?), l.block_number?))))
    }

    async fn status_of(&self, id: B256) -> Result<RailStatus, RailError> {
        let paid = self
            .vault()
            .executed(id)
            .call()
            .await
            .map_err(unavailable)?;
        if !paid {
            return Ok(RailStatus::NotFound);
        }
        let latest = self
            .provider
            .get_block_number()
            .await
            .map_err(unavailable)?;
        match self.find_payout(id).await? {
            Some((tx, block)) if latest + 1 >= block + self.cfg.confirmations => {
                Ok(RailStatus::Settled { rail_ref: tx })
            }
            Some((tx, _)) => Ok(RailStatus::Pending { rail_ref: tx }),
            // Paid, but older than the lookback window: long since final.
            None => Ok(RailStatus::Settled {
                rail_ref: format!("vault:{id:#x}"),
            }),
        }
    }

    async fn next_nonce(&self, guard: &mut Option<u64>) -> Result<u64, RailError> {
        if let Some(n) = *guard {
            return Ok(n);
        }
        let n = self
            .provider
            .get_transaction_count(self.operator)
            .pending()
            .await
            .map_err(unavailable)?;
        *guard = Some(n);
        Ok(n)
    }
}

#[async_trait::async_trait]
impl Rail for BaseUsdcRail {
    async fn submit(&self, ix: &Instruction) -> Result<SubmitOutcome, RailError> {
        let Beneficiary::Wallet { address, .. } = &ix.beneficiary else {
            return Err(RailError::Invalid("USDC payouts need a wallet".into()));
        };
        let to: Address = address
            .parse()
            .map_err(|e| RailError::Invalid(format!("address: {e}")))?;
        let amount = usd_cents_to_usdc_units(ix.amount.minor())
            .ok_or_else(|| RailError::Invalid("amount".into()))?;
        let id = vault_message_id(&ix.message_id);

        // Already paid (an earlier attempt landed): report it, send nothing.
        match self.status_of(id).await? {
            RailStatus::NotFound => {}
            RailStatus::Settled { rail_ref } | RailStatus::Pending { rail_ref } => {
                return Ok(SubmitOutcome::Accepted { rail_ref })
            }
            RailStatus::Rejected { reason } => return Ok(SubmitOutcome::Rejected { reason }),
        }

        // Single writer: one nonce at a time for this wallet.
        let pending = {
            let mut guard = self.nonce.lock().await;
            let nonce = self.next_nonce(&mut guard).await?;
            match self
                .vault()
                .payout(id, to, amount)
                .nonce(nonce)
                .send()
                .await
            {
                Ok(p) => {
                    *guard = Some(nonce + 1);
                    p
                }
                Err(e) => {
                    use IPayoutVault::IPayoutVaultErrors as E;
                    // Resync the nonce on any send failure.
                    *guard = None;
                    return match e.as_decoded_interface_error::<E>() {
                        Some(E::AlreadyExecuted(_)) => match self.status_of(id).await? {
                            RailStatus::Settled { rail_ref } | RailStatus::Pending { rail_ref } => {
                                Ok(SubmitOutcome::Accepted { rail_ref })
                            }
                            _ => Ok(SubmitOutcome::Unknown),
                        },
                        Some(E::ZeroAddress(_)) | Some(E::ZeroAmount(_)) => {
                            Ok(SubmitOutcome::Rejected {
                                reason: "invalid payout (zero address or amount)".into(),
                            })
                        }
                        Some(E::IsPaused(_)) => Err(unavailable("vault is paused")),
                        Some(E::DailyLimitExceeded(x)) => Err(unavailable(format!(
                            "vault daily limit: requested {}, remaining {}",
                            x.requested, x.remaining
                        ))),
                        Some(E::TransferFailed(_)) => {
                            Err(unavailable("vault transfer failed (underfunded?)"))
                        }
                        Some(E::NotOperator(_)) => {
                            Err(unavailable("signer is not the vault operator"))
                        }
                        None => Err(unavailable(e)),
                    };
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
            // Reverted on chain (e.g. lost a race with an earlier attempt):
            // ask the vault what actually happened.
            Ok(_) => match self.status_of(id).await? {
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
        self.status_of(vault_message_id(message_id)).await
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
}
