# Tessera

Tessera is a small core banking system written in Rust. Clients hold US dollar
balances in a double-entry ledger stored in PostgreSQL. They can send money out
as a **Fedwire** wire or as **USDC on Base**, and receive money both ways.
Every payment is screened against a sanctions list, and the ledger is checked
against the Fed and the blockchain all the time.

It is built around two promises that must hold even when things go wrong:

1. **A payment is never sent twice.**
2. **Money is never created or lost in the ledger.**

The tests break things on purpose (lost replies, crashes in the middle of a
payment, client retries, a misbehaving bank) and check that both promises
still hold.

![The Tessera demo dashboard](docs/img/dashboard.png)

## Run the demo

You need [Docker](https://docs.docker.com/get-docker/). Nothing else.

```bash
git clone --recurse-submodules https://github.com/arjungoswami/tessera
cd tessera
docker compose up demo
```

When it prints "Tessera is running", open
**http://localhost:8080/dashboard#token=demo-admin-token-0001**.

The demo runs everything on your machine: Tessera, its database, a Fedwire
simulator and a local blockchain with the payout contract deployed. Press
Ctrl-C to stop it. Each start begins with an empty ledger. If port 8080 is
taken, run `TESSERA_DEMO_PORT=8090 docker compose up demo` and use port 8090.

In the dashboard, each button on the left runs one scenario and the panels on
the right show what happened:

- receive a wire, send a wire, and retry the same request without paying twice
- send USDC on chain, and receive USDC at the client's own deposit address
- the Fed loses its reply to a wire, so Tessera asks the Fed what happened
  instead of sending again
- a payment to a name on the sanctions list waits for a reviewer
- a large payment needs two different reviewers
- money from a sanctioned sender is held, then released or sent back
- a receiving bank returns a wire that had already settled
- an account is frozen

"What just happened" explains each step in plain words. The ledger, the review
queue, incoming money, events and reconciliation update live.

## Features

- **Double-entry ledger.** Every movement of money is a journal whose entries
  add up to zero. Amounts are whole numbers of cents (or USDC base units),
  never floating point, and nothing is ever rounded. Ledger rows are never
  edited or deleted.
- **Payments API** with idempotency keys, cursor pagination, `expand[]`,
  ETags, structured errors, API versioning and signed webhooks
  ([Standard Webhooks](https://www.standardwebhooks.com/)).
- **Fedwire** using ISO 20022 messages, business days, Fed holidays and the
  6 pm Eastern cutoff.
- **USDC on Base** through a vault contract that pays each payment at most
  once, within a daily limit, and can be paused. A payment counts as done only
  when it is final on chain.
- **Incoming money:** wires are matched to accounts, and USDC deposits are
  credited once final. Money that matches no account is parked for review.
- **Compliance:** sanctions screening of names and wallet addresses, manual
  review, a two-person rule for large amounts, account freezes, blocked payees
  and returns.
- **Constant checks:** nine ledger invariants and line-by-line reconciliation
  with the Fed statement and the vault, shown on the dashboard and exported as
  Prometheus metrics.

## How the promises are kept

| Promise | How |
|---|---|
| Money is conserved | Journals must balance. Rust refuses to build one that does not, and PostgreSQL checks again when the transaction commits. Mistakes are fixed with new journals, never edits. |
| No overdrafts | The balance check and the hold on the funds happen in one transaction with the balance row locked. 50 simultaneous $30 payments against $1,000 give exactly 33 accepted. |
| A request is processed once | The idempotency key, the payment and the stored response are saved in one transaction. 20 simultaneous retries with one key create one payment. |
| A payment is sent once | Tessera records "submitting" before it sends. If it crashes or gets no answer, it asks the rail about the payment's fixed message ID, and sends again only if the rail never saw it. The vault also refuses any ID it has already paid. |
| Final means final | A wire is complete when the Fed settles it. A USDC payment is complete after enough confirmations, checked against the vault's own record. |
| The books match the world | Every Fed statement line and the vault's balance are matched against the ledger. A mismatch is reported as a break. |

## Testing

- **Failure simulation** (`crates/sim`): 50,000 payments with thousands of
  injected failures end with zero invariant violations. A deliberately wrong
  retry policy (`--naive-retry`) makes the same checks fail, which shows they
  can catch a real double payment.
- **Exactness tests:** property tests show that no conversion or split ever
  rounds, and that every path a payment can take conserves money to the cent.
- **Database and HTTP tests** against real PostgreSQL, including races between
  simultaneous requests.
- **Contract checks:** Foundry fuzz and invariant tests, Halmos (symbolic
  execution), Certora (formal rules over every reachable state), and a
  mutation script that plants 13 known bugs to confirm the tests catch each one.
- **Demo smoke test:** CI builds the demo image, starts it, and runs money
  through every rail.
- **Dependency audit** against the RustSec advisory database, weekly in CI.

See [docs/verification.md](docs/verification.md) for what each layer shows.

## On the public testnet

A vault is also deployed on Base Sepolia and pays out real testnet USDC. Its
owner is a 2-of-3 Safe multisig, so no single key can change its settings.

| | Address |
|---|---|
| PayoutVault (source verified) | [`0x5966944f3E1ae0D0f340f43B373FF626FA411085`](https://sepolia.basescan.org/address/0x5966944f3E1ae0D0f340f43B373FF626FA411085) |
| Owner: a 2-of-3 Safe | [`0xD04cAb42A29D8ed0c50f2b0f5CB91128Cc33a004`](https://sepolia.basescan.org/address/0xD04cAb42A29D8ed0c50f2b0f5CB91128Cc33a004) |
| USDC (Circle, testnet) | [`0x036CbD53842c5426634e7929541eC2318f3dCF7e`](https://sepolia.basescan.org/address/0x036CbD53842c5426634e7929541eC2318f3dCF7e) |

`./scripts/testnet-demo.sh dashboard` runs the dashboard against it, with
transactions linked to Basescan. The [testnet runbook](docs/testnet.md)
explains how to deploy your own vault and Safe.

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

## Development

To build and test from source you need Rust (stable),
[Foundry](https://getfoundry.sh), Docker, `curl` and `jq`.

```bash
docker compose up -d --wait                      # PostgreSQL on 127.0.0.1:5432
export DATABASE_URL=postgres://tessera:tessera@localhost:5432/tessera
(cd contracts && forge build)
TESSERA_REQUIRE_DB=1 TESSERA_REQUIRE_CHAIN=1 cargo test --workspace --all-features
cargo run --release -p sim -- --payments 50000   # must report 0 violations
(cd contracts && forge test)
```

`./scripts/demo.sh dashboard` runs the demo from source, and `./scripts/demo.sh`
runs a scripted walkthrough of the API in the terminal. Settings are described
in [.env.example](.env.example).

Each release publishes two container images to GitHub Packages:
`ghcr.io/arjungoswami/tessera` (the service and the Fedwire simulator) and
`ghcr.io/arjungoswami/tessera-demo` (the demo above).

```
crates/
  ledger-core/  money, IDs, journals, the payment state machine and posting rules (no I/O)
  store/        PostgreSQL: ledger, payments, idempotency, incoming money, events, checks
  rails/        Fedwire (ISO 20022) and its calendar; USDC through the vault
  screening/    sanctions list loading and name matching
  api/          HTTP API, workers, reconciliation, webhooks, metrics, dashboard
  fedsim/       the Fedwire simulator
  sim/          the failure simulation
contracts/      PayoutVault, its tests, Halmos checks, Certora rules, deploy script
migrations/     database schema
docker/         the demo image's start script
scripts/        demo, testnet and smoke-test scripts
docs/           documentation
```

Tessera is one service with one PostgreSQL database. Background work runs in
workers that take jobs from the database. Message queues, separate
microservices and Kubernetes are left out on purpose: each extra system has to
be secured and operated, and this design does not need them yet.

This is a testnet project. It has not had a professional security audit and
must not be used with real money.

## License

MIT
