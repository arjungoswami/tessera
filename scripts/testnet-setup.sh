#!/usr/bin/env bash
# Deploy a PayoutVault on Base Sepolia and make a 2-of-3 Safe multisig its
# owner, so that no single key can change the operator, the guardian or the
# daily limit, or unpause the vault.
#
#   ./scripts/testnet-setup.sh
#
# Reads from the environment (for example .env, which git ignores):
#   BASE_SEPOLIA_RPC_URL   Base Sepolia RPC endpoint
#   DEPLOYER_PRIVATE_KEY   pays for the deployment (needs a little testnet ETH)
#   OPERATOR_ADDRESS       signs payouts (the service holds this key)
#   GUARDIAN_ADDRESS       can pause the vault in an emergency
#   SAFE_OWNER1_KEY, SAFE_OWNER2_KEY, SAFE_OWNER3_KEY
#                          the three Safe owners. Two of them must sign every
#                          owner action. On a real network these would be
#                          held by different people on hardware wallets.
#   ETHERSCAN_API_KEY      optional: verify the vault's source on Basescan
#
# It uses the canonical Safe v1.4.1 contracts, which are deployed at the same
# addresses on Base Sepolia as on other chains.
set -euo pipefail
root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$root"
[ -f .env ] && { set -a; . ./.env; set +a; }
: "${BASE_SEPOLIA_RPC_URL:?}" "${DEPLOYER_PRIVATE_KEY:?}" "${OPERATOR_ADDRESS:?}" "${GUARDIAN_ADDRESS:?}"
: "${SAFE_OWNER1_KEY:?}" "${SAFE_OWNER2_KEY:?}" "${SAFE_OWNER3_KEY:?}"
RPC=$BASE_SEPOLIA_RPC_URL
USDC=0x036CbD53842c5426634e7929541eC2318f3dCF7e   # Circle's USDC on Base Sepolia
SAFE_FACTORY=0x4e1DCf7AD4e460CfD30791CCC4F9c8a4f820ec67
SAFE_SINGLETON=0x29fcB43b46531BcA003ddC8FCB67FFE91900C762   # SafeL2 v1.4.1
SAFE_FALLBACK=0xfd0732Dc9E303f09fCEf3a7388Ad10A83459Ec99
ZERO=0x0000000000000000000000000000000000000000
DAILY_LIMIT=${DAILY_LIMIT:-1000000000}   # 1,000 USDC a day
send() { cast send -q --rpc-url "$RPC" --private-key "$DEPLOYER_PRIVATE_KEY" "$@"; }

[ "$(cast chain-id --rpc-url "$RPC")" = 84532 ] || { echo "not Base Sepolia"; exit 1; }
for a in $SAFE_FACTORY $SAFE_SINGLETON $SAFE_FALLBACK; do
  [ "$(cast codesize "$a" --rpc-url "$RPC")" -gt 0 ] || { echo "no Safe contract at $a"; exit 1; }
done
DEPLOYER=$(cast wallet address --private-key "$DEPLOYER_PRIVATE_KEY")
owners=()
for k in "$SAFE_OWNER1_KEY" "$SAFE_OWNER2_KEY" "$SAFE_OWNER3_KEY"; do owners+=("$(cast wallet address --private-key "$k")"); done

echo "1. Deploying the vault (owned by the deployer until the Safe accepts)"
out=$(cd contracts && USDC=$USDC OWNER=$DEPLOYER OPERATOR=$OPERATOR_ADDRESS GUARDIAN=$GUARDIAN_ADDRESS \
  DAILY_LIMIT=$DAILY_LIMIT forge script script/Deploy.s.sol:Deploy --rpc-url "$RPC" --broadcast \
  --private-key "$DEPLOYER_PRIVATE_KEY" 2>&1)
VAULT=$(echo "$out" | grep -Eo 'PayoutVault 0x[0-9a-fA-F]{40}' | awk '{print $2}' | head -1)
[ -n "$VAULT" ] || { echo "$out" | tail -20; exit 1; }
echo "   vault: $VAULT"

echo "2. Creating the 2-of-3 Safe"
init=$(cast calldata 'setup(address[],uint256,address,bytes,address,address,uint256,address)' \
  "[${owners[0]},${owners[1]},${owners[2]}]" 2 $ZERO 0x $SAFE_FALLBACK $ZERO 0 $ZERO)
salt=$(cast to-dec "$(cast keccak "$VAULT")")
SAFE=$(cast call --rpc-url "$RPC" --from "$DEPLOYER" $SAFE_FACTORY 'createProxyWithNonce(address,bytes,uint256)(address)' \
  $SAFE_SINGLETON "$init" "$salt")
send $SAFE_FACTORY 'createProxyWithNonce(address,bytes,uint256)' $SAFE_SINGLETON "$init" "$salt"
[ "$(cast call "$SAFE" 'getThreshold()(uint256)' --rpc-url "$RPC")" = 2 ] || { echo "Safe setup failed"; exit 1; }
echo "   safe: $SAFE (owners ${owners[*]}, threshold 2)"

echo "3. Handing vault ownership to the Safe (two-step: propose, then the Safe accepts)"
send "$VAULT" 'transferOwnership(address)' "$SAFE"
data=$(cast calldata 'acceptOwnership()')
nonce=$(cast call "$SAFE" 'nonce()(uint256)' --rpc-url "$RPC")
hash=$(cast call "$SAFE" 'getTransactionHash(address,uint256,bytes,uint8,uint256,uint256,uint256,address,address,uint256)(bytes32)' \
  "$VAULT" 0 "$data" 0 0 0 0 $ZERO $ZERO "$nonce" --rpc-url "$RPC")
# Two owners sign the Safe transaction hash; the Safe wants signatures
# ordered by signer address.
sigs=$(for k in "$SAFE_OWNER1_KEY" "$SAFE_OWNER2_KEY"; do
  echo "$(cast wallet address --private-key "$k" | tr 'A-F' 'a-f') $(cast wallet sign --no-hash "$hash" --private-key "$k")"
done | sort | awk '{printf "%s", substr($2, 3)}')
send "$SAFE" 'execTransaction(address,uint256,bytes,uint8,uint256,uint256,uint256,address,address,bytes)' \
  "$VAULT" 0 "$data" 0 0 0 0 $ZERO $ZERO "0x$sigs"
owner=$(cast call "$VAULT" 'owner()(address)' --rpc-url "$RPC")
[ "$(echo "$owner" | tr 'A-F' 'a-f')" = "$(echo "$SAFE" | tr 'A-F' 'a-f')" ] || { echo "ownership not transferred (owner is $owner)"; exit 1; }
echo "   vault owner is now the Safe"

if [ -n "${ETHERSCAN_API_KEY:-}" ]; then
  echo "4. Verifying the vault's source on Basescan"
  (cd contracts && forge verify-contract "$VAULT" src/PayoutVault.sol:PayoutVault --chain 84532 --watch \
    --constructor-args "$(cast abi-encode 'constructor(address,address,address,address,uint256)' \
      $USDC "$DEPLOYER" "$OPERATOR_ADDRESS" "$GUARDIAN_ADDRESS" "$DAILY_LIMIT")" >/dev/null 2>&1) \
    && echo "   verified" || echo "   verification did not finish; retry later with forge verify-contract"
fi

echo
echo "PAYOUT_VAULT_ADDRESS=$VAULT"
echo "SAFE_ADDRESS=$SAFE"
echo "Vault: https://sepolia.basescan.org/address/$VAULT"
echo "Safe:  https://sepolia.basescan.org/address/$SAFE"
echo "Next: send testnet USDC to the vault, then run ./scripts/testnet-demo.sh"
