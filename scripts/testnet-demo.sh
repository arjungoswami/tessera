#!/usr/bin/env bash
# Run Tessera against a PayoutVault deployed on Base Sepolia and make one
# real USDC payout and one real USDC deposit, then reconcile the ledger with
# the chain.
#
# Before running this, deploy and fund a vault as described in docs/testnet.md.
# The script reads these variables (for example from .env):
#
#   BASE_SEPOLIA_RPC_URL   Base Sepolia RPC endpoint
#   PAYOUT_VAULT_ADDRESS   the deployed PayoutVault
#   OPERATOR_PRIVATE_KEY   the vault's operator key (signs payouts; needs a little ETH)
#   FUNDER_PRIVATE_KEY     a wallet with a little testnet ETH and USDC; it sends the
#                          test deposit and receives the test payout
#
# Each run uses a new database and a new deposit address. The deposit
# address's private key is written to .testnet/deposit-wallets.txt (ignored by
# git) so the testnet USDC sent to it can be recovered.
#
#   ./scripts/testnet-demo.sh             scripted run in the terminal
#   ./scripts/testnet-demo.sh dashboard   keep running and open the dashboard;
#                                         transaction links go to Basescan
set -euo pipefail
mode="${1:-walkthrough}"

root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$root"
[ -f .env ] && { set -a; . ./.env; set +a; }
: "${BASE_SEPOLIA_RPC_URL:?set BASE_SEPOLIA_RPC_URL}"
: "${PAYOUT_VAULT_ADDRESS:?set PAYOUT_VAULT_ADDRESS}"
: "${OPERATOR_PRIVATE_KEY:?set OPERATOR_PRIVATE_KEY}"
: "${FUNDER_PRIVATE_KEY:?set FUNDER_PRIVATE_KEY}"

RPC=$BASE_SEPOLIA_RPC_URL
VAULT=$PAYOUT_VAULT_ADDRESS
API=http://127.0.0.1:8080
FED=http://127.0.0.1:8081
ADMIN=testnet-demo-admin
run_id=$(date +%Y%m%d%H%M%S)
logs="$(mktemp -d)"
pids=()
cleanup() {
  for p in "${pids[@]:-}"; do kill "$p" 2>/dev/null || true; done
  echo
  echo "Service logs are in $logs"
}
trap cleanup EXIT

step() { printf '\n\033[1m%s\033[0m\n' "$*"; }
admin() { curl -s -X "$1" "$API$2" -H "authorization: Bearer $ADMIN" -H 'content-type: application/json' ${4:+-H "idempotency-key: $4"} ${3:+-d "$3"}; }
api() { curl -s -X "$1" "$API$2" -H "authorization: Bearer $KEY" -H 'content-type: application/json' ${4:+-H "idempotency-key: $4"} ${3:+-d "$3"}; }
wait_status() {
  for _ in $(seq 1 150); do
    s=$(api GET "/v1/payments/$1" | jq -r .status)
    [ "$s" = "$2" ] && return 0
    sleep 1
  done
  echo "Payment $1 did not reach $2 (it is $s)." >&2
  return 1
}

TOKEN=$(cast call "$VAULT" 'token()(address)' --rpc-url "$RPC")
FUNDER=$(cast wallet address --private-key "$FUNDER_PRIVATE_KEY")
FLOAT=$(cast call "$TOKEN" 'balanceOf(address)(uint256)' "$VAULT" --rpc-url "$RPC" | awk '{print $1}')
START_BLOCK=$(cast block-number --rpc-url "$RPC")
echo "Vault $VAULT holds $FLOAT USDC base units (6 decimals)."

step "Starting Postgres, the Fedwire simulator and Tessera (new database tessera_testnet_$run_id)"
docker compose up -d --wait >/dev/null
docker compose exec -T postgres psql -U tessera -d tessera -qc "CREATE DATABASE tessera_testnet_$run_id" >/dev/null
cargo build -q --release -p api -p fedsim
TESSERA_ADMIN_TOKEN=$ADMIN FEDSIM_BANK_INBOUND_URL=$API/internal/fedwire/inbound \
  FEDSIM_BANK_RETURNS_URL=$API/internal/fedwire/returns ./target/release/fedsim >"$logs/fedsim.log" 2>&1 &
pids+=($!)
DATABASE_URL=postgres://tessera:tessera@localhost:5432/tessera_testnet_$run_id \
  TESSERA_ADMIN_TOKEN=$ADMIN TESSERA_FEDWIRE_HOURS=always_open TESSERA_RECOVERY_GRACE_SECS=20 \
  FEDWIRE_URL=$FED BASE_RPC_URL=$RPC PAYOUT_VAULT_ADDRESS=$VAULT OPERATOR_PRIVATE_KEY=$OPERATOR_PRIVATE_KEY \
  BASE_CONFIRMATIONS=3 BASE_FINALITY=confirmations BASE_DEPOSIT_START_BLOCK=$START_BLOCK \
  BASE_LOG_CHUNK_BLOCKS="${BASE_LOG_CHUNK_BLOCKS:-10}" \
  TESSERA_DASHBOARD=on TESSERA_DEMO_FUNDER_KEY=$FUNDER_PRIVATE_KEY TESSERA_DEMO_DEPOSIT_CENTS=25 \
  ./target/release/tessera >"$logs/tessera.log" 2>&1 &
pids+=($!)
up=""
for _ in $(seq 1 100); do curl -sf "$API/health" >/dev/null && { up=1; break; }; sleep 0.2; done
[ -n "$up" ] || { echo "Tessera did not start:"; tail -20 "$logs/tessera.log"; exit 1; }

step "Recording the vault's USDC in the ledger"
admin POST /internal/treasury/usdc "{\"units\":$FLOAT,\"note\":\"vault balance at start of run $run_id\"}" "float-$run_id" | jq -c .

if [ "$mode" = "dashboard" ]; then
  # Fresh deposit addresses for the dashboard's clients. Their keys are kept
  # in .testnet/ (ignored by git) so the test USDC can be recovered.
  mkdir -p .testnet
  addrs=""
  for i in 1 2 3; do
    w=$(cast wallet new --json | jq -c '.data | if type=="array" then .[0] else . end')
    a=$(echo "$w" | jq -r .address | tr 'A-F' 'a-f')
    echo "$run_id $a $(echo "$w" | jq -r .private_key)" >> .testnet/deposit-wallets.txt
    addrs="$addrs\"$a\","
  done
  admin POST /internal/deposit_addresses "{\"addresses\":[${addrs%,}]}" >/dev/null
  url="$API/dashboard#token=$ADMIN"
  step "Tessera is running against Base Sepolia"
  echo "Dashboard: $url"
  echo "Vault: https://sepolia.basescan.org/address/$VAULT"
  echo "Press Ctrl-C to stop."
  command -v open >/dev/null && open "$url" || true
  wait
  exit 0
fi

step "Onboarding a client"
client=$(admin POST /internal/clients '{"name":"Testnet Client"}' "client-$run_id")
KEY=$(echo "$client" | jq -r .api_key)
ACCT=$(echo "$client" | jq -r .account_number)

step "Giving the client a USDC deposit address"
mkdir -p .testnet
wallet=$(cast wallet new --json | jq -c '.data | if type=="array" then .[0] else . end')
DEPOSIT=$(echo "$wallet" | jq -r .address | tr 'A-F' 'a-f')
echo "$run_id $DEPOSIT $(echo "$wallet" | jq -r .private_key)" >> .testnet/deposit-wallets.txt
admin POST /internal/deposit_addresses "{\"addresses\":[\"$DEPOSIT\"]}" >/dev/null
api POST /v1/deposit_address | jq -c .

step "Another bank wires \$5.00 to the client through the (simulated) Fed"
curl -s -X POST "$FED/fedwire/admin/inbound" -H 'content-type: application/json' \
  -d "{\"amount\":500,\"beneficiary_account_number\":\"$ACCT\",\"beneficiary_name\":\"Testnet Client\",\"originator_name\":\"Contoso Ltd\"}" | jq -c .

step "Paying \$0.50 out as USDC on Base Sepolia (to the funder wallet $FUNDER)"
P=$(api POST /v1/payments "{\"amount\":50,\"currency\":\"usd\",\"rail\":\"base_usdc\",\"beneficiary\":{\"name\":\"Funder\",\"address\":\"$FUNDER\"}}" "payout-$run_id" | jq -r .id)
echo "Payment $P created. Waiting until it has 3 confirmations on chain."
wait_status "$P" completed
TX=$(api GET "/v1/payments/$P" | jq -r .rail_reference)
echo "Completed. Transaction: https://sepolia.basescan.org/tx/$TX"

step "The funder sends 0.25 USDC to the client's deposit address"
cast send "$TOKEN" 'transfer(address,uint256)(bool)' "$DEPOSIT" 250000 \
  --private-key "$FUNDER_PRIVATE_KEY" --rpc-url "$RPC" >/dev/null
echo "Sent. Waiting until the deposit has 3 confirmations and the indexer credits it."
credited=""
for _ in $(seq 1 150); do
  avail=$(api GET /v1/balance | jq -r '.available[0].amount')
  [ "$avail" = "475" ] && { credited=1; break; }
  sleep 1
done
[ -n "$credited" ] || { echo "The deposit was not credited within 150 seconds (available: $avail cents)." >&2; exit 1; }
api GET /v1/balance | jq -c '{available: .available[0].amount, held: .held[0].amount}'
echo "(\$5.00 wired in, \$0.50 paid out, \$0.25 deposited: 475 cents available.)"

step "Checking the ledger's invariants and reconciling with the chain"
admin GET /internal/invariants | jq -c .
admin GET /internal/reconciliation | jq '{healthy, breaks, timing_items, usdc}'
