# Tessera

Tessera is a small core banking engine written in Rust. It keeps client
balances in US dollars in a double-entry ledger stored in PostgreSQL, and it
can send money out in two ways:

- as a **Fedwire** wire transfer, using ISO 20022 messages sent to a Fedwire
  simulator that is included in this repository, and
- as **USDC on Base**, through a smart contract called `PayoutVault`.

It also receives incoming wires: it matches each one to a client account,
screens the sender against a sanctions list, and then credits the client,
holds the money for review, or parks it in a suspense account if no client
matches.

The project focuses on two properties that matter in payments:

1. A payment is never sent twice.
2. Money is never created or lost in the ledger.

Both have to hold even when things go wrong: a process crashes after sending a
payment but before recording that it did, a bank does not answer, an answer
is lost on the network, or a client retries the same request. The repository
includes tests that cause these failures on purpose and then check that the
ledger is still correct.

## A quick look at the failure tests

The simulator in `crates/sim` runs tens of thousands of payments while
injecting failures, and then checks the ledger:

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

To show that these checks can actually catch a mistake, the simulator has a
mode with a deliberately wrong retry policy: after a timeout it sends the
payment again instead of asking the bank what happened. The same checks then
report the double payments:

```
$ cargo run --release -p sim -- --naive-retry
invariant violations 3
  ✗ rail settled 6336 payments, ledger completed 6064 (double or lost payment)
  ✗ rail settled 661080860 cents, ledger completed 631425331 cents
  ✗ reconciliation break: ledger reserves outflow 631425331 != rail settled 661080860
```

## Running it

You need Docker, Rust (stable), Foundry (`forge`, `anvil`, `cast`), `curl` and
`jq`. Clone with submodules, because the contract tests use `forge-std`:

```bash
git clone --recurse-submodules https://github.com/arjungoswami/tessera
cd tessera
./scripts/demo.sh
```

The demo script starts PostgreSQL, a local Ethereum-compatible chain (anvil)
with the vault deployed on it, the Fedwire simulator and the Tessera service.
It then uses the public API to walk through the main scenarios and prints what
happens. Some of its output:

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
```

To run the service by itself:

```bash
docker compose up -d --wait                                 # PostgreSQL
cargo run -p fedsim &                                       # Fedwire simulator on port 8081
TESSERA_FEDWIRE_HOURS=always_open cargo run -p api          # API and workers on port 8080
curl -s -XPOST localhost:8080/internal/clients -H 'authorization: Bearer dev-admin-token' \
  -H 'content-type: application/json' -d '{"name":"Northwind"}'
```

`TESSERA_FEDWIRE_HOURS=always_open` lets wires go out at any time of day. By
default Tessera follows real Fedwire hours and holds wires that miss the 6 pm
Eastern cutoff until the next business day.

## The API

The API follows common conventions for payment APIs. Amounts are whole
numbers of cents. IDs have a prefix that says what they are (`acct_`, `pay_`,
`txn_`, `evt_`, `inb_`). Errors are JSON objects that name the parameter that
was wrong. Lists use cursor pagination. Every response carries a
`Tessera-Version` header and a `Request-Id` header.

| Endpoint | What it does |
|---|---|
| `POST /v1/payments` | Creates a payment. Requires an `Idempotency-Key` header. Returns `202` with the payment. Sending the same key again returns the stored response with `Idempotent-Replayed: true`. Reusing a key with a different body returns `409`. Not enough money returns `402`, and that answer is stored too. |
| `GET /v1/payments/{id}?expand[]=events` | Returns the payment with its full history: each status it moved through, who moved it, and why. |
| `GET /v1/payments`, `POST /v1/payments/{id}/cancel` | Lists payments. Cancelling works only before the payment has been handed to a bank or the chain. |
| `GET /v1/balance`, `GET /v1/balance_transactions` | The available and held balance, and the ledger entries behind them. |
| `GET /v1/events` | Every change as an event. Events are also sent to the client's webhook, at least once, signed with `Tessera-Signature: t=...,v1=<hmac-sha256>`. |
| `POST /internal/fedwire/inbound` | Where the Fed delivers an incoming wire (pacs.008). |
| `GET /internal/review_queue`, `POST /internal/payments/{id}/review` | Payments waiting for a compliance decision, and the decision itself, recorded with the reviewer's name. |
| `GET /internal/invariants`, `GET /internal/reconciliation` | Runs the consistency checks described below. |

## How the guarantees are enforced

| Guarantee | How |
|---|---|
| Money is conserved | Every movement of money is a journal whose entries add up to zero in each currency. The Rust code refuses to build a journal that does not, and PostgreSQL checks it again when the transaction commits. |
| History cannot be edited | The ledger and audit tables only accept inserts; database triggers reject updates and deletes. Mistakes are corrected with new, compensating journals. |
| No overdrafts | The balance check and the hold on the funds happen in one database transaction while the balance row is locked. In a test, 50 simultaneous $30 payments against a $1,000 balance result in exactly 33 accepted payments. |
| A request is processed once | The idempotency key is saved in the same transaction as the payment, together with the response. In a test, 20 simultaneous retries with one key create one payment. |
| A payment is sent once | Tessera records that a payment is being sent before it sends it. If it crashes or gets no answer, it marks the payment as unknown, and a recovery job asks the bank about it using the payment's message ID, which never changes. It sends again only if the bank says it never received the message, and then with the same ID. |
| No double payment on chain | The vault contract records each message ID it pays and refuses to pay the same ID twice. |
| Each rail's finality is respected | A Fedwire payment is final when the Fed accepts it. A USDC payment counts as complete only after a set number of block confirmations. Until then the money sits in a clearing account. |
| Fedwire calendar | Business days, Federal Reserve holidays, the 6 pm Eastern customer cutoff and value dates are handled. A wire that misses the cutoff waits for the next business day. |
| Compliance checks | Beneficiary names are screened against a sanctions list (in the OFAC SDN format), allowing for reordered names, misspellings and company suffixes. Wallet addresses are checked too. Any match, or any amount above the client's threshold, goes to a person for review. |
| The books match the outside world | Eight consistency checks run continuously. Reconciliation compares the ledger line by line with the Fed's statement and with the vault's balance on chain. |

## Testing

| Layer | What it shows |
|---|---|
| Unit and property tests (`proptest`) | A journal can be built only if it balances; arithmetic never overflows silently; random walks through the payment states never resend a payment whose outcome is unknown. |
| Simulation (`crates/sim`) | 50,000 payments with lost answers, refused connections, rejections, crashes between sending and recording, and client retries. Each run uses a seed, so a failure can be reproduced exactly. |
| Failure test against PostgreSQL (`crates/api/tests/chaos_pg.rs`) | Runs the real service code with three workers in parallel, clients retrying, deposits arriving, an unreliable bank and crashes. Every payment must finish, every check must pass, and the bank's records must match the ledger exactly. When a bug is planted on purpose (treating a timeout as a failure), the test catches it. |
| End to end over HTTP (`http_e2e.rs`) | The API, the workers and the Fedwire simulator running on real network ports. |
| Against a real chain (`crates/rails/tests/base_anvil.rs`) | The USDC payment code against the compiled vault on a local chain: a payout, confirmations, a refused duplicate, ten payouts at once, and pausing. |
| Contract: Foundry | Fuzz tests with 1,000 random inputs each, and a test that runs random sequences of calls and checks the vault's rules after each one. |
| Contract: Halmos | Checks the vault's rules for every possible input in each scenario, using symbolic execution. |
| Contract: mutation check | `contracts/mutation-check.sh` plants known bugs in the vault one at a time and confirms the tests catch each of them. |
| Contract: Certora | Formal rules checked over every reachable state of the vault (`contracts/certora/`). |

## Repository layout

```
crates/
  ledger-core/  money, IDs, journals, the payment state machine and posting rules (no I/O)
  rails/        Fedwire over HTTP with ISO 20022 messages and its calendar; USDC through the vault
  screening/    loading the sanctions list and matching names
  store/        PostgreSQL: ledger, payments, idempotency, incoming transfers, events, checks
  api/          the HTTP API, background workers and reconciliation
  fedsim/       the Fedwire simulator
  sim/          the in-memory failure simulation
contracts/      the PayoutVault contract with its tests, Halmos checks, Certora rules and deploy script
migrations/     the database schema
docs/           design notes, decision records, testing notes and roadmap
```

## Design

The design is described in [docs/design.md](docs/design.md), and the main
decisions are explained in [docs/adr](docs/adr). The system is one service
with one PostgreSQL database. Background work runs in workers that take jobs
from the database. Message queues, separate microservices and Kubernetes were
left out on purpose, because each extra system has to be secured and operated,
and this design does not need them yet.

## Using USDC on Base Sepolia (testnet)

```bash
cd contracts
USDC=0x036CbD53842c5426634e7929541eC2318f3dCF7e OWNER=0x... OPERATOR=0x... GUARDIAN=0x... \
DAILY_LIMIT=1000000000000 forge script script/Deploy.s.sol:Deploy \
  --rpc-url $BASE_SEPOLIA_RPC_URL --broadcast --private-key $DEPLOYER_KEY
```

Then send testnet USDC to the vault (Circle runs a faucet), record that amount
in the ledger with `POST /internal/treasury/usdc`, and start the service with
`BASE_RPC_URL`, `PAYOUT_VAULT_ADDRESS` and `OPERATOR_PRIVATE_KEY` set. Check
the USDC contract address against Circle's documentation before using it.

This is a testnet project. It has not had a professional security audit and
must not be used with real money.

## License

MIT
