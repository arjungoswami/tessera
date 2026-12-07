# Tessera

Tessera is a small core banking system written in Rust. Clients hold US dollar
balances in a double-entry ledger stored in PostgreSQL. They can send money out
as a **Fedwire** wire (to a Fedwire simulator included here) or as **USDC on
Base** (through a smart contract, `PayoutVault`), and they can receive money
both ways. Every payment is screened against a sanctions list, and the ledger
is reconciled continuously against the Fed's statement and the chain.

The project is built around two promises that must hold even when things go
wrong: **a payment is never sent twice**, and **money is never created or lost
in the ledger**. The tests break things on purpose (lost replies, crashes
between sending and recording, client retries, a misbehaving bank) and then
check that both promises still hold.

![The Tessera demo dashboard](docs/img/dashboard.png)

## Try it

You need Docker, Rust (stable), [Foundry](https://getfoundry.sh) (`forge`,
`anvil`, `cast`), `curl` and `jq`.

```bash
git clone --recurse-submodules https://github.com/arjungoswami/tessera
cd tessera
./scripts/demo.sh dashboard
```

This starts PostgreSQL, a local blockchain (anvil) with the vault deployed, the
Fedwire simulator and Tessera, then opens the dashboard in your browser. Each
button on the left runs one scenario against the running system, and the panels
on the right show what happened:

- receive a wire from another bank, send a wire, retry the same request
- send USDC on chain, and receive USDC at the client's own deposit address
- the Fed loses its reply to a wire: Tessera asks the Fed what happened
  instead of sending again
- a payment to a name on the sanctions list waits for a reviewer
- a large payment needs two different reviewers
- money from a sanctioned sender is held, then released or sent back
- a receiving bank returns a wire that had already settled
- freezing an account

"What just happened" explains each step in plain words. The ledger, the review
queue, incoming money, events and reconciliation update live.

For a scripted walkthrough in the terminal instead, run `./scripts/demo.sh`.
Press Ctrl-C to stop everything either script started.

### On Base Sepolia (public testnet)

A vault is deployed on Base Sepolia and pays out real testnet USDC:

| | Address |
|---|---|
| PayoutVault (source verified) | [`0x5966944f3E1ae0D0f340f43B373FF626FA411085`](https://sepolia.basescan.org/address/0x5966944f3E1ae0D0f340f43B373FF626FA411085) |
| Owner: a 2-of-3 Safe multisig | [`0xD04cAb42A29D8ed0c50f2b0f5CB91128Cc33a004`](https://sepolia.basescan.org/address/0xD04cAb42A29D8ed0c50f2b0f5CB91128Cc33a004) |
| USDC (Circle, testnet) | [`0x036CbD53842c5426634e7929541eC2318f3dCF7e`](https://sepolia.basescan.org/address/0x036CbD53842c5426634e7929541eC2318f3dCF7e) |

`./scripts/testnet-demo.sh dashboard` runs the same dashboard against it, and
transaction hashes link to Basescan. To deploy your own vault and Safe, see the
[testnet runbook](docs/testnet.md).

## What it does

- **Double-entry ledger.** Every movement of money is a journal whose entries
  add up to zero in each currency. Amounts are whole numbers of cents (or USDC
  base units), never floating point. Ledger tables accept only inserts.
- **Payments API** in the style of common payment APIs: idempotency keys,
  cursor pagination, `expand[]`, ETags, structured errors, versioning, signed
  webhooks ([Standard Webhooks](https://www.standardwebhooks.com/)).
- **Fedwire** with ISO 20022 messages (pacs.008 to send, pacs.002 replies,
  pacs.028 status queries, pacs.004 returns), business days, Fed holidays and
  the 6 pm Eastern cutoff.
- **USDC on Base** through a vault contract that pays each payment at most
  once, within a daily limit, and can be paused. Payments are completed only
  when final on chain. Stuck transactions are replaced with the same nonce.
- **Incoming money:** wires are matched to accounts; USDC deposits are found
  at per-client addresses and credited once final; unmatched money goes to
  suspense.
- **Compliance:** sanctions screening of names and wallet addresses, manual
  review, a two-person rule for large amounts with per-reviewer tokens,
  account freezes, saved payees that can be blocked, and returns.
- **Checks that never stop:** nine ledger invariants and line-by-line
  reconciliation with the Fed statement and the vault, shown on the dashboard
  and exported as Prometheus metrics.

## How the promises are kept

| Promise | How |
|---|---|
| Money is conserved | Journals must balance; Rust refuses to build one that does not, and PostgreSQL checks again at commit. Mistakes are fixed with new journals, never edits. |
| No overdrafts | The balance check and the hold on the funds happen in one transaction with the balance row locked. 50 simultaneous $30 payments against $1,000 give exactly 33 accepted. |
| A request is processed once | The idempotency key, the payment and the stored response are written in one transaction. 20 simultaneous retries with one key create one payment. |
| A payment is sent once | Tessera records "submitting" before it sends. If it crashes or gets no answer, a recovery job asks the rail about the payment's fixed message ID, and sends again only if the rail never saw it, with the same ID. The vault also refuses any ID it has already paid. |
| Final means final | A wire is completed on the Fed's settlement; USDC after enough confirmations, checked against the vault's own record. |
| The books match the world | Every Fed statement line and the vault's balance are matched against the ledger. A mismatch is reported as a break. |

## A quick look at the failure tests

The simulation in `crates/sim` runs tens of thousands of payments while
injecting failures, then checks the ledger:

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

To show that the checks can catch a real mistake, `--naive-retry` switches to
a wrong retry policy (send again after a timeout instead of asking). The same
checks then find the double payments:

```
$ cargo run --release -p sim -- --naive-retry
invariant violations 3
  ✗ rail settled 6336 payments, ledger completed 6064 (double or lost payment)
  ✗ rail settled 661080860 cents, ledger completed 631425331 cents
  ✗ reconciliation break: ledger reserves outflow 631425331 != rail settled 661080860
```

The contract is checked with Foundry fuzz and invariant tests, Halmos
(symbolic execution) and Certora (formal rules over every reachable state), and
a mutation script plants 13 known bugs to confirm the tests catch each one.
See [docs/verification.md](docs/verification.md).

## Documentation

| | |
|---|---|
| [How it works](docs/architecture.md) | The parts, diagrams, and the life of a payment |
| [API reference](docs/api.md) | Every endpoint, with examples, errors and webhooks |
| [Design](docs/design.md) | Requirements, ledger accounts, failure handling |
| [Testing](docs/verification.md) | What each layer of tests shows |
| [Testnet runbook](docs/testnet.md) | Deploying the vault and a Safe owner on Base Sepolia |
| [Decision records](docs/adr/) | Why the main choices were made |
| [Roadmap](docs/roadmap.md) | What is done and what is next |

## Running the pieces yourself

```bash
docker compose up -d --wait                         # PostgreSQL on 127.0.0.1:5432
cp .env.example .env                                # then edit; it is ignored by git
cargo run -p fedsim &                               # Fedwire simulator on port 8081
TESSERA_ADMIN_TOKEN=dev-admin-token-01 TESSERA_FEDWIRE_HOURS=always_open \
  TESSERA_DEMO_REVIEWERS=on cargo run -p api        # API and workers on port 8080
curl -s -XPOST localhost:8080/internal/clients \
  -H 'authorization: Bearer dev-admin-token-01' -H 'idempotency-key: onboard-1' \
  -H 'content-type: application/json' -d '{"name":"Northwind"}'
```

`TESSERA_DEMO_REVIEWERS=on` lets reviewers name themselves in requests made
with the admin token; anywhere else, give each reviewer a token in
`TESSERA_REVIEWER_TOKENS`. `TESSERA_FEDWIRE_HOURS=always_open` lets wires go
out at any hour. By default
Tessera follows Fedwire hours and holds wires that miss the cutoff until the
next business day. Set `TESSERA_DASHBOARD=on` to serve the dashboard at
`/dashboard`.

Tests:

```bash
export DATABASE_URL=postgres://tessera:tessera@localhost:5432/tessera
(cd contracts && forge build)
TESSERA_REQUIRE_DB=1 TESSERA_REQUIRE_CHAIN=1 cargo test --workspace --all-features
cd contracts && forge test
```

## Repository layout

```
crates/
  ledger-core/  money, IDs, journals, the payment state machine and posting rules (no I/O)
  store/        PostgreSQL: ledger, payments, idempotency, incoming money, events, checks
  rails/        Fedwire (ISO 20022) and its calendar; USDC through the vault
  screening/    sanctions list loading and name matching
  api/          HTTP API, workers, reconciliation, webhooks, metrics, dashboard
  fedsim/       the Fedwire simulator
  sim/          the in-memory failure simulation
contracts/      PayoutVault, its tests, Halmos checks, Certora rules, deploy script
migrations/     database schema
scripts/        local demo, testnet setup and testnet demo
docs/           documentation
```

The system is one service with one PostgreSQL database, and background work
runs in workers that take jobs from the database. Message queues, separate
microservices and Kubernetes are left out on purpose: each extra system has to
be secured and operated, and this design does not need them yet.

This is a testnet project. It has not had a professional security audit and
must not be used with real money.

## License

MIT
