# How Tessera works

Tessera is a small core banking system. Clients hold US dollar balances. They
can send money out as a wire through the Federal Reserve's Fedwire service or
as USDC (a dollar stablecoin) on the Base blockchain, and they can receive
money both ways. Every movement of money is recorded in a double-entry ledger,
checked against sanctions lists, and reconciled against the outside world.

This page explains the moving parts and how a payment travels through them.
For request and response formats, see the [API reference](api.md). For the
reasoning behind the design, see [design.md](design.md) and the
[decision records](adr/).

## The pieces

```mermaid
flowchart LR
    subgraph clients[Clients]
        app[Client app<br/>API key]
        hook[Client webhook<br/>endpoint]
    end
    subgraph ops[Operations]
        dash[Dashboard]
        rev[Reviewers<br/>reviewer tokens]
    end
    subgraph tessera[Tessera service, one Rust process]
        api[HTTP API]
        workers[Workers:<br/>screening, sending,<br/>recovery, finality,<br/>returns, deposits,<br/>webhooks]
        recon[Reconciliation and<br/>invariant checks]
    end
    db[(Postgres<br/>ledger, payments,<br/>events, outbox)]
    subgraph fed[Federal Reserve, simulated]
        fedsim[Fedwire simulator<br/>ISO 20022 messages,<br/>statement]
    end
    subgraph base[Base Sepolia]
        vault[PayoutVault<br/>contract]
        usdc[USDC token]
        dep[Client deposit<br/>addresses]
        safe[2-of-3 Safe<br/>vault owner]
    end

    app -- HTTPS --> api
    dash --> api
    rev --> api
    api --> db
    workers --> db
    recon --> db
    workers -- signed events --> hook
    workers -- pacs.008, pacs.028, pacs.004 --> fedsim
    fedsim -- incoming wires, returns --> api
    workers -- payout signed by operator key --> vault
    vault --> usdc
    workers -- read transfer logs --> dep
    recon -- statement --> fedsim
    recon -- balances --> vault
    safe -. owns .-> vault
```

- **One service, one database.** The API and the background workers run in
  the same Rust process and share one Postgres database. You can run several
  copies of the process for availability; they coordinate through the
  database. There is no message broker.
- **Workers** pick up work from the database with leases (`FOR UPDATE SKIP
  LOCKED`), so two copies never handle the same payment at the same time, and
  work left behind by a crashed copy is picked up again.
- **The Fedwire simulator** is a separate program that behaves like the Fed:
  it accepts ISO 20022 messages (the standard XML format banks use), settles
  them, answers status queries, delivers incoming wires and returns, keeps a
  statement, and can be told to lose replies or reject payments.
- **The PayoutVault** is a Solidity contract that holds the bank's USDC and
  pays out only when the operator key asks, at most once per payment, within a
  daily limit. A guardian key can pause it. Its owner, which can change those
  settings, is a 2-of-3 Safe multisig wallet, so no single key controls it.

## How money is recorded

Every balance lives in a double-entry ledger. A change is written as a
**journal**: a set of entries that add up to zero in each currency. Money is
never created or destroyed by a journal; it only moves between accounts. The
database refuses to commit a journal that does not balance, and refuses any
update or delete of a ledger entry. Mistakes are corrected with new journals.

Amounts are integers in the smallest unit of their currency: cents for US
dollars, and millionths (base units) for USDC. Nothing is ever rounded. One
cent is exactly 10,000 USDC base units.

| Account | What it represents |
|---|---|
| Client accounts | What the bank owes each client. Each has an `available` part and a `held` part. |
| Fed reserves (`fed_master`) | The bank's money at the Federal Reserve. |
| USDC treasury | The bank's USDC in the vault. |
| In flight (one per rail) | Money that a rail has accepted but not yet settled. |
| Conversion | Where dollars turn into USDC one to one. Its two sides always cancel out. |
| Suspense | Incoming money that did not match any client. |
| USDC deposits | USDC sitting at client deposit addresses. |
| Fees | Sub-cent USDC dust from deposits (amounts smaller than one cent). |
| Equity | The owners' capital, which funds the USDC float. |

Each client account has two buckets. Accepting a payment moves the amount from
`available` to `held`, in the same database transaction that checks the
balance. That is how the system prevents overdrafts: once money is held, no
other payment can spend it.

## The life of an outgoing payment

```mermaid
sequenceDiagram
    autonumber
    participant C as Client
    participant A as API
    participant DB as Postgres
    participant W as Workers
    participant R as Rail (Fed or vault)

    C->>A: POST /v1/payments + Idempotency-Key
    A->>DB: one transaction: claim key, lock balance,<br/>hold funds, insert payment, event, outbox row,<br/>store the response
    A-->>C: 202 Accepted (status created)
    W->>DB: screening: sanctions check, review threshold
    Note over W,DB: a possible match or a large amount<br/>waits in manual_review for a person
    W->>DB: record "submitting" before sending
    W->>R: send with a fixed message ID
    alt rail answers
        R-->>W: accepted
        W->>DB: submitted: held -> in flight
    else no answer (timeout, crash)
        W->>DB: unknown
        W->>R: later: ask about the same message ID
        R-->>W: settled, rejected or never seen
    end
    W->>DB: completed: in flight -> Fed reserves or USDC treasury
    W-->>C: webhook payment.completed (signed)
```

A few rules make this safe:

- **The request is recorded before anything happens.** The idempotency key,
  the hold and the payment are written in one transaction. If the client
  retries (say, after a network timeout), the stored response comes back and
  nothing happens twice.
- **"Submitting" is written before the payment is sent.** If the process
  crashes after sending, recovery finds the payment in `submitting` and asks
  the rail what happened.
- **Unknown means ask, never resend.** A payment whose outcome is unknown is
  resolved by asking the rail about its message ID (for wires, a pacs.028
  status request). It is sent again only if the rail says it never saw it,
  and then with the same message ID, so the rail can refuse a duplicate. The
  vault also refuses any message ID it has already paid.
- **A payment is completed only when it is final.** For a wire, that is the
  Fed's settlement. For USDC, it is when the payout is buried under enough
  blocks (or the chain's "safe" block), checked against the vault's own
  record of what it paid.

### Statuses

```mermaid
stateDiagram-v2
    [*] --> created
    created --> screening
    screening --> approved
    screening --> manual_review
    manual_review --> approved
    manual_review --> blocked
    approved --> manual_review: destination now blocked
    approved --> submitting
    created --> canceled
    screening --> canceled
    approved --> canceled
    submitting --> submitted
    submitting --> rejected
    submitting --> unknown
    unknown --> submitted
    unknown --> completed
    unknown --> rejected
    submitted --> completed
    submitted --> rejected
    completed --> returned: receiving bank sent it back
```

Statuses only move forward along these arrows. Each change is one database
transaction that writes the new status, the journals it implies, an audit
event and an outbox row (for the webhook) together. The journals for each
arrow are defined in one place, `ledger_core::posting`, and are shared by the
service and the simulation tests.

## Incoming money

- **Wires.** The Fed delivers a pacs.008 message. Tessera matches the
  beneficiary account number to a client and screens the sender. A clean wire
  is credited to `available`. A possible sanctions match is credited to `held`
  and waits for a reviewer, who can release it or send it back (a pacs.004
  return). A wire for an unknown account goes to suspense until operations
  assigns it or returns it. The same wire delivered twice is credited once.
- **USDC deposits.** Each client gets its own deposit address. A worker reads
  USDC transfer events from the chain in block ranges and credits a deposit
  once it is final. Amounts below one cent go to the fees account, so every
  base unit is accounted for. Deposits are keyed by transaction and log
  position, so reading the same blocks twice never credits twice.
- **Returns of our own wires.** If a receiving bank sends back a wire that
  already settled, the payment moves to `returned` and the client gets the
  money back.

## Compliance

- **Screening.** Beneficiary and sender names are matched against a sanctions
  list (fuzzy matching), and wallet addresses exactly.
- **Manual review.** Possible matches and amounts above a client's threshold
  wait for a person. Compliance notes are never shown to the client.
- **Two-person rule.** At or above a configured amount, approving a payment,
  releasing held money or assigning suspense money needs two different
  reviewers. Each reviewer has their own token, so one person cannot act as
  two. Approvals count only for the decision and review round they were given
  in.
- **Freezing.** A frozen account cannot send, and money arriving for it is
  held.
- **Counterparties.** Clients can save payees. A payee that screening flags
  cannot be paid until compliance activates it. Compliance can also block a
  destination at any time, which stops payments to it, even ones already
  approved (they go back to review).

## Checking the books

Two kinds of checks run all the time:

- **Invariants** on a consistent snapshot of the database: every journal
  balances, cached balances equal the sum of their entries, every currency
  nets to zero, held money matches open payments, in-flight money matches
  submitted payments, and more.
- **Reconciliation** against the outside world: every line of the Fed's
  statement must match a payment or incoming wire, and the vault's balance and
  total paid out must match the ledger. Payments that are still settling are
  reported as timing items. Anything else is a break and raises an alert.

Both are visible on the dashboard and as Prometheus metrics.

## Security boundaries

| Who | Credential | Can do |
|---|---|---|
| Client | API key (`sk_test_...`), stored only as a hash | Its own payments, balances, events, payees |
| Operations | Admin token | Onboarding, deposit addresses, treasury, reports |
| Reviewer | Personal reviewer token | Compliance decisions, recorded under their name |
| The Fed connection | Its own token | Deliver incoming wires and returns |
| Metrics scraper | Read-only token | `/internal/metrics` |
| Operator key | Private key held by the service | Ask the vault to pay, once per payment, within the daily limit |
| Guardian key | Private key, kept apart | Pause the vault |
| Safe owners | Three keys, two needed | Change the operator, guardian or limit; unpause |

Webhook URLs must be public `https` addresses, checked when they are
registered and again before each delivery, and redirects are not followed.
Requests are rate limited per source address.

## Where the code is

| Crate | What it does |
|---|---|
| `crates/ledger-core` | Money, IDs, journals, the payment state machine and the posting rules. No I/O. |
| `crates/store` | Postgres: ledger, payments, idempotency, inbound money, outbox, invariants. |
| `crates/rails` | Fedwire client (ISO 20022), business-day calendar, USDC vault adapter. |
| `crates/screening` | Sanctions list loading and matching. |
| `crates/api` | The HTTP API, workers, reconciliation, webhooks, metrics and dashboard. |
| `crates/fedsim` | The Fedwire simulator. |
| `crates/sim` | A deterministic simulation that runs thousands of payments with injected faults and checks every invariant. |
| `contracts/` | The PayoutVault contract, with fuzz tests, Halmos and Certora proofs. |

How each part is tested is described in [verification.md](verification.md).
