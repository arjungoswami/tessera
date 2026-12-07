# Tessera

A small, correctness-first core banking engine in Rust. Clients hold USD
balances in a double-entry ledger and pay out over two rails: **Fedwire**
(ISO 20022 messages to a Fedwire simulator) and **USDC on Base** (through a
`PayoutVault` contract that is fuzzed, symbolically checked and formally
specified). Inbound wires are matched, screened and credited, or held in
suspense.

The point is not the happy path. It is that a payment is never sent twice
and money is never created or lost, even when processes crash between sending
and recording, rails time out, responses are lost and clients retry, and that
this is *checked*, not assumed:

```
$ cargo run --release -p sim -- --payments 50000
payments attempted   50000
  accepted           30895
  completed          30014
  rejected by rail   881
faults injected      6115
  unknown outcomes   2128
  crashes after send 928
  client API retries 3059
recovered by query   3017
journals posted      116631
invariant violations 0
```

Switch the retry policy to the tempting wrong one (resend after a timeout
instead of asking the rail) and the same harness catches the double payments:

```
$ cargo run --release -p sim -- --naive-retry
invariant violations 3
  ✗ rail settled 6336 payments, ledger completed 6064 (double or lost payment)
  ✗ rail settled 661080860 cents, ledger completed 631425331 cents
  ✗ reconciliation break: ledger reserves outflow 631425331 != rail settled 661080860
```

## Quickstart

```bash
docker compose up -d --wait                 # Postgres
./scripts/demo.sh                           # everything below, end to end
```

The demo starts Postgres, a local EVM chain (anvil) with the vault deployed,
the Fedwire simulator and the service, then drives the public API:

```
== Send a $1,250.00 wire; the client retries the same request (same Idempotency-Key)
first: pay_01m97rdr4m1grd011vtmmqnyxv   retry: pay_01m97rdr4m1grd011vtmmqnyxv
{"code":"idempotency_key_reused", ...}                     # same key, different body: 409
{"status":"completed","rail_reference":"20261207TSRASIM1000002",
 "trail":["created","screening","approved","submitting","submitted","completed"]}

== The Fed loses every response: the wire goes out but we never hear back
pay_01m97rdwaz6sxthchjbzb06v1e is 'unknown': money may have moved. Tessera does not resend; it asks the Fed (pacs.028).
[... {"to":"unknown","actor":"submitter"},{"to":"submitted","actor":"recovery"},{"to":"completed","actor":"recovery"}]
Fed statement debits for pay_01m97rdwaz6sxthchjbzb06v1e: 1

== Invariants and reconciliation against the Fed statement and the vault
{"healthy":true,"violations":[]}
{ "healthy": true, "breaks": [], "fedwire": { "matched_debits": 2, "matched_credits": 1, ... },
  "usdc": { "vault_balance_units": "999500000000", "ledger_treasury_units": 999500000000, ... } }
```

Run the service on its own:

```bash
cargo run -p fedsim &                                       # Fedwire simulator on :8081
TESSERA_FEDWIRE_HOURS=always_open cargo run -p api          # API + workers on :8080
curl -s -XPOST localhost:8080/internal/clients -H 'authorization: Bearer dev-admin-token' \
  -H 'content-type: application/json' -d '{"name":"Northwind"}'
```

## API

Resource-oriented JSON, integer minor units, prefixed IDs (`acct_`, `pay_`,
`txn_`, `evt_`, `inb_`), structured errors that name the bad parameter,
cursor pagination, a `Tessera-Version` header and a `Request-Id` on every
response.

| Endpoint | |
|---|---|
| `POST /v1/payments` | Requires `Idempotency-Key`. `202` with the payment; replays return the stored response with `Idempotent-Replayed: true`; same key with a different body is `409`; insufficient funds is a stored `402`. |
| `GET /v1/payments/{id}?expand[]=events` | With the full audit trail (who moved it to which state, and why). |
| `GET /v1/payments`, `POST /v1/payments/{id}/cancel` | Cancel works only before the payment reaches a rail. |
| `GET /v1/balance`, `GET /v1/balance_transactions` | Available and held; the ledger entries behind them. |
| `GET /v1/events` | Every state change as an event; also pushed to the client's webhook, signed (`Tessera-Signature: t=...,v1=<hmac-sha256>`), at least once. |
| `POST /internal/fedwire/inbound` | The Fed delivers an inbound pacs.008. Matched and clear: credited. Matched with a screening hit: held. Unmatched: suspense. Deduped by IMAD. |
| `GET /internal/review_queue`, `POST /internal/payments/{id}/review` | Compliance decisions, recorded with the reviewer's name. |
| `GET /internal/invariants`, `GET /internal/reconciliation` | The checks below, on demand. |

## How it stays correct

| Guarantee | How |
|---|---|
| Money is conserved | Every movement is a journal that nets to zero per currency: refused by the Rust builder, and again by a deferred Postgres constraint at commit. |
| History is immutable | Ledger and audit tables are append-only (triggers refuse `UPDATE`, `DELETE`, `TRUNCATE`). Corrections are compensating journals. |
| No overdrafts | The funds check locks the balance row and places the hold in the same transaction. 50 parallel payments against $1,000 accept exactly 33 of $30. |
| A request runs once | The idempotency key is claimed in the same transaction as the work and stores the response. 20 concurrent retries create one payment. |
| A payment is sent once | `submitting` is committed before the rail call. A timeout or crash leaves the payment `unknown`, and recovery *asks the rail* by its deterministic message ID. It resends only if the rail never saw it, and only with the same ID. |
| Exactly once on chain too | `PayoutVault.payout(keccak256(message_id), ...)` refuses any ID it has paid, whatever the off-chain code does. |
| Each rail's finality | Fedwire is final on acceptance; a USDC payout is `completed` only after the configured confirmations. In between, the money sits in an in-flight clearing account. |
| Fedwire calendar | Business days, Fed holidays, the 6pm ET customer cutoff and value dates. Late wires wait for the next window instead of failing. |
| Compliance inline | Fuzzy sanctions screening (SDN format; reordered names, misspellings, corporate suffixes) and wallet address checks. Any hit or an amount over the client's threshold goes to a human. |
| The books agree with reality | Continuous invariant checks (8 of them), plus reconciliation line by line against the Fed statement and against the vault's on-chain balance and `totalPaid`. |

## Verification

| Layer | What it shows |
|---|---|
| Unit and property tests (`proptest`) | Journals build iff balanced; arithmetic never wraps; random state-machine walks never leave a final state or resend from `unknown`. |
| Deterministic chaos simulation (`crates/sim`) | 50,000 payments through dropped responses, refused connections, rejections, crashes between send and record, and client retries. Seeded, so any failure replays exactly. Self-tested by the naive-retry mode. |
| Postgres chaos test (`crates/api/tests/chaos_pg.rs`) | The real service code, with 3 concurrent worker instances, concurrent clients retrying, deposits arriving, a faulty rail and injected crashes. Every payment must end final, every invariant hold, and the rail's record match the ledger exactly. A planted "treat a timeout as failed" bug is caught: the rail paid 264 wires against 237 in the ledger. |
| End to end over HTTP (`http_e2e.rs`) | The API, workers and Fedwire simulator on real sockets, covering the client flows above. |
| On a real EVM (`crates/rails/tests/base_anvil.rs`) | The USDC rail against the compiled vault on anvil: payout, confirmations, refused duplicate, 10 concurrent payouts through the nonce manager, pause. |
| Contracts: Foundry | Fuzz tests (1,000 runs each) and a stateful invariant campaign with a vacuity check. |
| Contracts: Halmos | Symbolic proofs over all inputs: no double payout, operator-only, conservation, daily limit and reset, pause, owner-only unpause. |
| Contracts: mutation check | `contracts/mutation-check.sh` plants 8 bugs in the vault. Each is caught by Foundry and, independently, by Halmos. |
| Contracts: Certora | Rules over all reachable states (`contracts/certora/`). Runs in CI when a Certora key is configured. |

## Layout

```
crates/
  ledger-core/  Money, typed IDs, journals, the payment state machine, posting rules (no I/O)
  rails/        Rail traits; Fedwire over HTTP (ISO 20022) and its calendar; USDC via PayoutVault (alloy)
  screening/    Sanctions list loading and fuzzy matching
  store/        Postgres: ledger, payments, idempotency, inbound, outbox, invariants
  api/          HTTP API, workers (screening, submission, recovery, finality, webhooks), reconciliation
  fedsim/       Fedwire simulator: pacs.008/002/028, dedupe, faults, statement, inbound wires
  sim/          Deterministic in-memory chaos harness
contracts/      PayoutVault, Foundry tests, Halmos checks, Certora spec, deploy scripts, mutation check
migrations/     Postgres schema
docs/           Design, ADRs, verification notes, roadmap
```

## Design

See [docs/design.md](docs/design.md) and the decision records in
[docs/adr](docs/adr). The architecture is deliberately boring: one service,
one Postgres, an outbox and leased workers. No Kafka, no microservices, no
Kubernetes until a specific need appears. Every component is another thing to
secure, operate and explain.

## Using real USDC on Base Sepolia

```bash
cd contracts
USDC=0x036CbD53842c5426634e7929541eC2318f3dCF7e OWNER=0x... OPERATOR=0x... GUARDIAN=0x... \
DAILY_LIMIT=1000000000000 forge script script/Deploy.s.sol:Deploy \
  --rpc-url $BASE_SEPOLIA_RPC_URL --broadcast --private-key $DEPLOYER_KEY
```

Fund the vault from Circle's testnet faucet, record the float
(`POST /internal/treasury/usdc`), and start the service with `BASE_RPC_URL`,
`PAYOUT_VAULT_ADDRESS` and `OPERATOR_PRIVATE_KEY`. Check the USDC address
against Circle's documentation first.

Testnet only. Not audited. Not for real money.

## License

MIT
