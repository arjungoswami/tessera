#!/usr/bin/env bash
# Checks a running demo (`docker compose up demo`): the dashboard loads, a
# wire comes in, a wire and a USDC payment go out, a USDC deposit is credited,
# and the ledger checks and reconciliation are clean.
#
#   ./scripts/docker-smoke.sh [base-url]     default http://127.0.0.1:8080
set -euo pipefail
API="${1:-http://127.0.0.1:8080}"
ADMIN=demo-admin-token-0001

up=""
for _ in $(seq 1 180); do
  curl -sf "$API/internal/status" -H "authorization: Bearer $ADMIN" >/dev/null && { up=1; break; }
  sleep 1
done
[ -n "$up" ] || { echo "the demo did not start"; exit 1; }
page=$(curl -sf "$API/dashboard") && [[ "$page" == *"<title>"* ]] || { echo "the dashboard did not load"; exit 1; }
echo "dashboard loads"

admin() { # method path [json] [idempotency-key]
  local args=(-sf -X "$1" "$API$2" -H "authorization: Bearer $ADMIN" -H 'content-type: application/json')
  [ -n "${3:-}" ] && args+=(-d "$3")
  [ -n "${4:-}" ] && args+=(-H "idempotency-key: $4")
  curl "${args[@]}"
}
client=$(admin POST /internal/clients '{"name":"Smoke Test Co"}' "smoke-$RANDOM$RANDOM")
KEY=$(echo "$client" | jq -r .api_key)
ID=$(echo "$client" | jq -r .id)
ACCT=$(echo "$client" | jq -r .account_number)
api() { # method path [json] [idempotency-key]
  local args=(-sf -X "$1" "$API$2" -H "authorization: Bearer $KEY" -H 'content-type: application/json')
  [ -n "${3:-}" ] && args+=(-d "$3")
  [ -n "${4:-}" ] && args+=(-H "idempotency-key: $4")
  curl "${args[@]}"
}
available() { api GET /v1/balance | jq -r '.available[0].amount // 0'; }
wait_for() { # description command...
  local what="$1"; shift
  for _ in $(seq 1 120); do "$@" && { echo "$what"; return 0; }; sleep 0.5; done
  echo "timed out: $what"; exit 1
}
status_is() { [ "$(api GET "/v1/payments/$1" | jq -r .status)" = "$2" ]; }
balance_is() { [ "$(available)" = "$1" ]; }

admin POST /internal/demo/fed/inbound "{\"amount\":2500000,\"beneficiary_account_number\":\"$ACCT\",\"beneficiary_name\":\"Smoke Test Co\",\"originator_name\":\"Contoso Ltd\"}" >/dev/null
wait_for "incoming wire of \$25,000.00 credited" balance_is 2500000

wire=$(api POST /v1/payments '{"amount":125000,"currency":"usd","rail":"fedwire","beneficiary":{"name":"Acme Supplies","routing_number":"026009593","account_number":"123456789"}}' smoke-wire | jq -r .id)
wait_for "outgoing wire $wire completed" status_is "$wire" completed

usdc=$(api POST /v1/payments '{"amount":50000,"currency":"usd","rail":"base_usdc","beneficiary":{"name":"Fabrikam Labs","address":"0x000000000000000000000000000000000000bEEF"}}' smoke-usdc | jq -r .id)
wait_for "USDC payment $usdc completed on chain" status_is "$usdc" completed

api POST /v1/deposit_address >/dev/null
admin POST /internal/demo/chain/deposit "{\"client\":\"$ID\",\"cents\":10000}" >/dev/null
wait_for "USDC deposit of \$100.00 credited" balance_is $((2500000 - 125000 - 50000 + 10000))

[ "$(admin GET /internal/invariants | jq -r .healthy)" = "true" ] || { admin GET /internal/invariants; exit 1; }
echo "ledger invariants hold"
[ "$(admin GET /internal/reconciliation | jq '.breaks | length')" = "0" ] || { admin GET /internal/reconciliation; exit 1; }
echo "reconciliation has no breaks"
echo "smoke test passed"
