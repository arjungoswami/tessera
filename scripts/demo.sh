#!/usr/bin/env bash
# Runs Tessera locally: Postgres, a local EVM chain with the PayoutVault, the
# Fedwire simulator and the Tessera service.
#
#   ./scripts/demo.sh             scripted walkthrough of the API in the terminal
#   ./scripts/demo.sh dashboard   start everything and open the demo dashboard
#
# Needs: docker, cargo, foundry (forge, anvil, cast), curl, jq. Ports 5432,
# 8080, 8081 and 8545 must be free. Each run uses a fresh database
# (tessera_demo). Everything it starts is stopped on exit (Ctrl-C).
set -euo pipefail
mode="${1:-walkthrough}"

root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$root"
logs="$(mktemp -d)"
pids=()
cleanup() {
  for p in "${pids[@]:-}"; do kill "$p" 2>/dev/null || true; done
  echo
  echo "logs: $logs"
}
trap cleanup EXIT

API=http://127.0.0.1:8080
FED=http://127.0.0.1:8081
ADMIN=demo-admin-token-0001
RPC=http://127.0.0.1:8545
# Well-known anvil test accounts. These keys are public; never use them on a
# real network.
DEPLOYER_KEY=0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80
OPERATOR_KEY=0x59c6995e998f97a5a0044966f0945389dc9e86dae88c7a8412f4603b6b78690d
FUNDER_KEY=0x7c852118294e51e653712a81e05800f419141751be58f605c371e15141b007a6
FUNDER=0x90F79bf6EB2c4f870365E785982E1f101E93b906
bold() { printf '\n\033[1m== %s\033[0m\n' "$*"; }
api() { # method path [json] [idempotency-key]
  local args=(-s -X "$1" "$API$2" -H "authorization: Bearer $KEY" -H 'content-type: application/json')
  [ -n "${3:-}" ] && args+=(-d "$3")
  [ -n "${4:-}" ] && args+=(-H "idempotency-key: $4")
  curl "${args[@]}"
}
admin() { # method path [json] [idempotency-key]
  local args=(-s -X "$1" "$API$2" -H "authorization: Bearer $ADMIN" -H 'content-type: application/json')
  [ -n "${3:-}" ] && args+=(-d "$3")
  [ -n "${4:-}" ] && args+=(-H "idempotency-key: $4")
  curl "${args[@]}"
}
wait_status() { # payment-id status
  for _ in $(seq 1 100); do
    s=$(api GET "/v1/payments/$1" | jq -r .status)
    [ "$s" = "$2" ] && return 0
    sleep 0.2
  done
  echo "payment $1 did not reach $2 (is $s)" >&2
  return 1
}

bold "Starting Postgres, anvil, the Fedwire simulator and Tessera"
docker compose up -d --wait >/dev/null
docker compose exec -T postgres psql -q -U tessera -d tessera \
  -c 'DROP DATABASE IF EXISTS tessera_demo' -c 'CREATE DATABASE tessera_demo' >/dev/null
(cd contracts && forge build >/dev/null 2>&1)
anvil --port 8545 --block-time 1 --silent >"$logs/anvil.log" 2>&1 &
pids+=($!)
sleep 1
deploy=$(cd contracts && forge script script/Deploy.s.sol:DeployLocal \
  --rpc-url "$RPC" --broadcast --private-key "$DEPLOYER_KEY" 2>&1)
VAULT=$(echo "$deploy" | grep -Eo 'PayoutVault 0x[0-9a-fA-F]{40}' | awk '{print $2}' | head -1)
USDC=$(echo "$deploy" | grep -Eo 'MockUSDC 0x[0-9a-fA-F]{40}' | awk '{print $2}' | head -1)
[ -n "$VAULT" ] || { echo "vault deployment failed:"; echo "$deploy" | tail -20; exit 1; }
echo "PayoutVault deployed at $VAULT (holding 1,000,000 mock USDC)"
# A wallet the dashboard can use to send test USDC to deposit addresses.
cast send -q "$USDC" 'mint(address,uint256)' "$FUNDER" 100000000000 --rpc-url "$RPC" --private-key "$DEPLOYER_KEY"
START_BLOCK=$(cast block-number --rpc-url "$RPC")

cargo build -q --release -p api -p fedsim
TESSERA_ADMIN_TOKEN=$ADMIN FEDSIM_BANK_INBOUND_URL=$API/internal/fedwire/inbound \
  ./target/release/fedsim >"$logs/fedsim.log" 2>&1 &
pids+=($!)
DATABASE_URL=postgres://tessera:tessera@localhost:5432/tessera_demo \
  TESSERA_ADMIN_TOKEN=$ADMIN TESSERA_FEDWIRE_HOURS=always_open TESSERA_RECOVERY_GRACE_SECS=1 \
  TESSERA_DASHBOARD=on TESSERA_DEMO_FUNDER_KEY=$FUNDER_KEY \
  FEDWIRE_URL=$FED BASE_RPC_URL=$RPC PAYOUT_VAULT_ADDRESS=$VAULT OPERATOR_PRIVATE_KEY=$OPERATOR_KEY \
  BASE_CONFIRMATIONS=2 BASE_FINALITY=confirmations BASE_DEPOSIT_START_BLOCK=$START_BLOCK \
  ./target/release/tessera >"$logs/tessera.log" 2>&1 &
pids+=($!)
up=""
for _ in $(seq 1 100); do curl -sf "$API/health" >/dev/null && { up=1; break; }; sleep 0.2; done
[ -n "$up" ] || { echo "tessera did not start:"; tail -20 "$logs/tessera.log"; exit 1; }

# Record the vault's USDC float in the ledger, and load a pool of deposit
# addresses for clients (a real deployment derives these from its own keys).
admin POST /internal/treasury/usdc '{"units":1000000000000,"note":"demo vault float"}' treasury-1 >/dev/null
addrs=$(for i in $(seq 1 20); do printf '"0x%040x",' $((0xd0000 + i)); done)
admin POST /internal/deposit_addresses "{\"addresses\":[${addrs%,}]}" >/dev/null

if [ "$mode" = "dashboard" ]; then
  url="$API/dashboard#token=$ADMIN"
  bold "Tessera is running"
  echo "Dashboard: $url"
  echo "Admin token: $ADMIN"
  echo "Logs: $logs. Press Ctrl-C to stop everything."
  command -v open >/dev/null && open "$url" || true
  wait
  exit 0
fi

bold "Ops onboards a client"
client=$(admin POST /internal/clients '{"name":"Northwind Treasury","review_threshold":5000000}' client-1)
echo "$client" | jq '{id, account_number, routing_number}'
KEY=$(echo "$client" | jq -r .api_key)
ACCT=$(echo "$client" | jq -r .account_number)

bold "Another bank wires \$25,000.00 in through the Fed"
curl -s -X POST "$FED/fedwire/admin/inbound" -H 'content-type: application/json' \
  -d "{\"amount\":2500000,\"beneficiary_account_number\":\"$ACCT\",\"beneficiary_name\":\"Northwind Treasury\",\"originator_name\":\"Contoso Ltd\"}" | jq -c .
api GET /v1/balance | jq -c '{available: .available[0].amount, held: .held[0].amount}'

bold "Send a \$1,250.00 wire; the client retries the same request (same Idempotency-Key)"
wire='{"amount":125000,"currency":"usd","rail":"fedwire","beneficiary":{"name":"Acme Supplies","routing_number":"026009593","account_number":"123456789"},"description":"invoice 1042"}'
P1=$(api POST /v1/payments "$wire" order-1042 | jq -r .id)
P1b=$(api POST /v1/payments "$wire" order-1042 | jq -r .id)
echo "first: $P1   retry: $P1b   (same payment, nothing sent twice)"
api POST /v1/payments '{"amount":1,"currency":"usd","rail":"fedwire","beneficiary":{"name":"X","routing_number":"026009593","account_number":"1"}}' order-1042 | jq -c .error
wait_status "$P1" completed
api GET "/v1/payments/$P1?expand[]=events" | jq -c '{status, rail_reference, trail: [.events[].to]}'

bold "Pay \$500.00 out as USDC on chain; completed only after 2 confirmations"
P2=$(api POST /v1/payments '{"amount":50000,"currency":"usd","rail":"base_usdc","beneficiary":{"name":"Fabrikam Labs","address":"0x000000000000000000000000000000000000bEEF"}}' usdc-1 | jq -r .id)
wait_status "$P2" completed
api GET "/v1/payments/$P2" | jq -c '{status, rail_reference}'
echo "on-chain balance of 0x...bEEF: $(cast call "$USDC" 'balanceOf(address)(uint256)' 0x000000000000000000000000000000000000bEEF --rpc-url "$RPC") units"

bold "The Fed loses every response: the wire goes out but we never hear back"
curl -s -X POST "$FED/fedwire/admin/faults" -H 'content-type: application/json' -d '{"fail_before":0,"drop_response":1.0,"reject":0}' >/dev/null
P3=$(api POST /v1/payments '{"amount":300000,"currency":"usd","rail":"fedwire","beneficiary":{"name":"Acme Supplies","routing_number":"026009593","account_number":"123456789"}}' order-1043 | jq -r .id)
wait_status "$P3" unknown
echo "$P3 is 'unknown': money may have moved. Tessera does not resend; it asks the Fed (pacs.028)."
curl -s -X POST "$FED/fedwire/admin/faults" -H 'content-type: application/json' -d '{"fail_before":0,"drop_response":0,"reject":0}' >/dev/null
wait_status "$P3" completed
api GET "/v1/payments/$P3?expand[]=events" | jq -c '[.events[] | {to, actor}]'
echo "Fed statement debits for $P3: $(curl -s "$FED/fedwire/statement" | jq --arg m "msg_$P3" '[.lines[] | select(.message_id == $m)] | length')"

bold "The beneficiary bank rejects an unknown account: the hold is released"
P4=$(api POST /v1/payments '{"amount":40000,"currency":"usd","rail":"fedwire","beneficiary":{"name":"Acme Supplies","routing_number":"026009593","account_number":"0000999"}}' order-1044 | jq -r .id)
wait_status "$P4" rejected
api GET "/v1/payments/$P4" | jq -c '{status, failure}'

bold "Sanctions screening: a potential match waits for a human, who blocks it"
P5=$(api POST /v1/payments '{"amount":10000,"currency":"usd","rail":"fedwire","beneficiary":{"name":"Testland Maritime Front Co.","routing_number":"026009593","account_number":"55555"}}' order-1045 | jq -r .id)
wait_status "$P5" manual_review
admin GET /internal/review_queue | jq -c '.payments[0].events[-1].note'
admin POST "/internal/payments/$P5/review" '{"decision":"block","reviewer":"compliance@ops","note":"confirmed match"}' | jq -c '{status, failure}'

bold "Spend more than the balance: a 402, stored and replayed like any response"
api POST /v1/payments '{"amount":99000000,"currency":"usd","rail":"fedwire","beneficiary":{"name":"A","routing_number":"026009593","account_number":"1"}}' too-big | jq -c .error

bold "Ledger history (cursor-paginated) and balance"
api GET '/v1/balance_transactions?limit=5' | jq -c '.data[] | {id, amount, bucket, description}'
api GET /v1/balance | jq -c '{available: .available[0].amount, held: .held[0].amount}'

bold "Invariants and reconciliation against the Fed statement and the vault"
sleep 3
admin GET /internal/invariants | jq -c .
admin GET /internal/reconciliation | jq '{healthy, breaks, timing_items, fedwire, usdc}'
