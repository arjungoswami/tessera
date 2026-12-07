#!/usr/bin/env bash
# Entry point of the demo image. Starts a local chain (anvil) with the
# PayoutVault deployed, the Fedwire simulator and Tessera with the dashboard.
# PostgreSQL runs in its own container (see docker-compose.yml).
set -euo pipefail
cd /app

ADMIN=demo-admin-token-0001
API=http://127.0.0.1:8080
RPC=http://127.0.0.1:8545
PORT="${TESSERA_DEMO_PORT:-8080}"
# Well-known anvil test accounts. These keys are public; never use them on a
# real network.
DEPLOYER_KEY=0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80
OPERATOR_KEY=0x59c6995e998f97a5a0044966f0945389dc9e86dae88c7a8412f4603b6b78690d
FUNDER_KEY=0x7c852118294e51e653712a81e05800f419141751be58f605c371e15141b007a6
FUNDER=0x90F79bf6EB2c4f870365E785982E1f101E93b906

trap 'kill $(jobs -p) 2>/dev/null || true' EXIT
trap 'exit 0' INT TERM

echo "Starting a local chain and deploying the vault..."
anvil --host 127.0.0.1 --port 8545 --block-time 1 --silent &
for _ in $(seq 1 50); do cast block-number --rpc-url "$RPC" >/dev/null 2>&1 && break; sleep 0.2; done
deploy=$(cd contracts && forge script script/Deploy.s.sol:DeployLocal \
  --rpc-url "$RPC" --broadcast --private-key "$DEPLOYER_KEY" 2>&1)
VAULT=$(echo "$deploy" | grep -Eo 'PayoutVault 0x[0-9a-fA-F]{40}' | awk '{print $2}' | head -1)
USDC=$(echo "$deploy" | grep -Eo 'MockUSDC 0x[0-9a-fA-F]{40}' | awk '{print $2}' | head -1)
[ -n "$VAULT" ] || { echo "vault deployment failed:"; echo "$deploy" | tail -20; exit 1; }
# A wallet the dashboard uses to send test USDC to deposit addresses.
cast send -q "$USDC" 'mint(address,uint256)' "$FUNDER" 100000000000 --rpc-url "$RPC" --private-key "$DEPLOYER_KEY"
START_BLOCK=$(cast block-number --rpc-url "$RPC")

echo "Starting the Fedwire simulator and Tessera..."
TESSERA_ADMIN_TOKEN=$ADMIN FEDSIM_BANK_INBOUND_URL=$API/internal/fedwire/inbound \
  FEDSIM_BANK_RETURNS_URL=$API/internal/fedwire/returns fedsim >/tmp/fedsim.log 2>&1 &
TESSERA_ADMIN_TOKEN=$ADMIN TESSERA_FEDWIRE_HOURS=always_open TESSERA_RECOVERY_GRACE_SECS=1 \
  TESSERA_DASHBOARD=on TESSERA_DEMO_FUNDER_KEY=$FUNDER_KEY \
  FEDWIRE_URL=http://127.0.0.1:8081 BASE_RPC_URL=$RPC PAYOUT_VAULT_ADDRESS=$VAULT \
  OPERATOR_PRIVATE_KEY=$OPERATOR_KEY BASE_CONFIRMATIONS=2 BASE_FINALITY=confirmations \
  BASE_DEPOSIT_START_BLOCK=$START_BLOCK tessera >/tmp/tessera.log 2>&1 &
up=""
for _ in $(seq 1 150); do curl -sf "$API/health" >/dev/null && { up=1; break; }; sleep 0.2; done
[ -n "$up" ] || { echo "Tessera did not start:"; tail -30 /tmp/tessera.log; exit 1; }

admin() { # method path json idempotency-key
  curl -sf -X "$1" "$API$2" -H "authorization: Bearer $ADMIN" \
    -H 'content-type: application/json' -H "idempotency-key: $4" -d "$3" >/dev/null
}
# Record the vault's USDC float in the ledger, and load a pool of deposit
# addresses for clients (a real deployment derives these from its own keys).
admin POST /internal/treasury/usdc '{"units":1000000000000,"note":"demo vault float"}' treasury-1
addrs=$(for i in $(seq 1 20); do printf '"0x%040x",' $((0xd0000 + i)); done)
admin POST /internal/deposit_addresses "{\"addresses\":[${addrs%,}]}" deposit-addresses-1

cat <<MSG

  Tessera is running.

  Open the dashboard:  http://localhost:$PORT/dashboard#token=$ADMIN
  API base URL:        http://localhost:$PORT   (admin token: $ADMIN)

  Press Ctrl-C to stop. Each start begins with an empty ledger.
  Service logs: docker compose exec demo tail -f /tmp/tessera.log

MSG
wait -n
echo "A process stopped unexpectedly. Last lines of the service log:"
tail -30 /tmp/tessera.log
exit 1
