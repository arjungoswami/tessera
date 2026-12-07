# Design

## Problem

Clients hold USD balances. They can send money out as a USD wire (Fedwire) or
as USDC on Base, and receive money both ways. The system must never pay twice,
never lose money, keep a complete audit trail, and reconcile against each rail.

## Requirements

**Functional:** create a payment, get its status, get balances and ledger
history, credit inbound payments, emit webhooks.

**Non-functional:**
- Conservation: the ledger always balances.
- Exactly-once *effect* for money movement (delivery is at-least-once; processing is idempotent).
- Immutable, auditable history.
- Correctness over availability for writes: reject a payment rather than risk a duplicate.
- Reconcilable against every external system.

Expected scale is thousands to tens of thousands of payments per day, high value.
That favours strong consistency and simplicity over throughput.

## Ledger

Double-entry bookkeeping. Each money movement is a **journal** whose entries sum
to zero per currency. Sign convention: positive = debit, negative = credit.

| Account | Kind | Normal balance |
|---|---|---|
| `client_*` | Liability: what we owe the client | credit |
| `fed_master` | Asset: reserves at the central bank | debit |
| `usdc_treasury` | Asset: USDC held on-chain | debit |
| `in_flight_fedwire`, `in_flight_base_usdc` | Clearing: accepted by the rail, not yet final | n/a |
| `usdc_conversion` | USD/USDC 1:1 position (two currencies, each leg balanced) | n/a |
| `suspense` | Unmatched inbound funds | n/a |
| `equity` | Owners' capital; source of the USDC float | credit |

Each account has two buckets, `available` and `held`. Accepting a payment moves
funds from available to held, which is how overdrafts are prevented.

Balances are a cache of the entries, updated in the same transaction (in a
fixed lock order, so concurrent transactions cannot deadlock) and verified
continuously. Tables are append-only (enforced by triggers); every correction
is a compensating journal.

Which journals each payment transition posts is decided in one place,
`ledger_core::posting`, used by both the Postgres store and the simulator
(ADR 0006):

| Transition | Journal |
|---|---|
| accepted (`POST /v1/payments`) | client available -> client held |
| -> `submitted` | client held -> in-flight (rail) |
| -> `completed` (Fedwire) | in-flight -> Fed master |
| -> `completed` (USDC) | in-flight -> conversion (USD); conversion -> treasury (USDC) |
| -> `canceled` / `blocked` / `rejected` before acceptance | client held -> client available |
| `submitted` -> `rejected` | in-flight -> client available |

## Payment state machine

```
created → screening → approved → submitting → submitted → completed
              ↓                       │            └→ rejected (hold released)
        manual_review                 ├→ rejected
          ↓       ↓                   └→ unknown → submitted | completed | rejected
      approved  blocked
created | screening | manual_review | approved → canceled
```

- Transitions only move forward; the allowed edges are listed in one function.
- `submitting` is written **before** calling the rail, so a crash at any point
  leaves a record for recovery to find.
- `unknown` covers a timeout or lost response after sending. The only way out
  is to query the rail.

## Outbound wire, end to end

1. **Accept** (`POST /v1/payments` with `Idempotency-Key`). In one transaction:
   claim the idempotency key, lock the client's balance row, check available
   funds, post the hold journal, insert the payment as `created`, write the
   audit and outbox events, and store the response (ADR 0008). Return `202`.
2. **Screen.** Fuzzy sanctions matching on the beneficiary (and the wallet
   address for USDC), plus the client's review threshold. Any hit goes to
   `manual_review`; the reviewer's decision and name go into `payment_events`.
3. **Submit.** Check the Fedwire window and the 6pm ET cutoff (a late wire
   waits for the next business day), record `submitting`, send a pacs.008
   with a deterministic `message_id`, then record the outcome. Workers claim
   payments with leases (ADR 0004).
4. **Settle.** On confirmation, post the settlement journal (client held →
   in-flight → reserves), mark `completed`, emit a webhook. On rejection, post a
   compensating journal (held → available) and mark `rejected`.
5. **Recover.** A background job finds payments in `submitting` or `unknown`
   and asks the rail about each `message_id` (pacs.028). Settled: complete.
   Rejected: release. Not found: resend with the **same** `message_id` (the
   rail dedupes). A wire is never resent with a new identity.
6. **Reconcile.** Match every Fed statement line to a payment or inbound wire
   by reference and amount, and check reserves against the statement net.
   Payments the Fed settled while we still show them in doubt are timing
   items; anything else is a break.

## USDC rail (Base)

The ledger and state machine are the same; submission and finality differ.

- Payouts go through `PayoutVault.payout(keccak256(message_id), to, amount)`.
  The contract refuses a reused ID, so exactly-once holds on-chain as well,
  independent of the off-chain core.
- One writer per signing wallet assigns nonces in order. Stuck transactions are
  replaced with the same nonce and a higher fee.
- A payout is `completed` only after the configured confirmation depth.
- The vault also caps daily outflow and can be paused by a guardian, which
  limits the damage from a compromised operator key.
- Reconciliation compares the vault's `totalPaid` and balance against the ledger.
- Pause, daily limit and an underfunded vault are "try later", not rejections:
  the client's money stays held until the vault can pay.

## Inbound

- **Wires:** the Fed delivers a pacs.008. Match the beneficiary account
  number to a client and screen the originator. Clear: credit available.
  Potential match: credit held, pending review. Unmatched: `suspense`, until
  ops assigns it. Redelivery of the same IMAD is a no-op.
- **USDC (planned):** per-client deposit addresses; an indexer credits after
  finality; source addresses screened.

## Concurrency

Funds checks lock the balance row (`SELECT ... FOR UPDATE`), so two concurrent
payments can't spend the same money. Hot accounts can later move to per-account
serial processing or split sub-balances; measure before doing either.

## Infrastructure (target)

- One modular Rust service: API, ledger, payments, screening, rail adapters.
  Separate only the signing service (security boundary) and the rail adapters /
  chain indexer (contain failures of external systems).
- Postgres as the single source of truth, synchronous replication across three
  availability zones (RPO = 0), quorum-based failover with fencing. After any
  failover, recovery resolves in-doubt payments against the rails before
  outbound sending resumes.
- Async work through the transactional outbox and `FOR UPDATE SKIP LOCKED`
  workers. Add Kafka only for fan-out, replay or throughput.
- Analytics (AML monitoring, reconciliation reports) on a separate OLAP store
  fed by CDC, so heavy queries never touch the payment path.
- Stateless services in containers on a managed orchestrator; infrastructure
  defined in Terraform; secrets in a secret manager; signing keys in an HSM/MPC.

## Failure scenarios

| Scenario | Handling |
|---|---|
| Client retries with the same key | Stored response returned; no second hold |
| Same key, different body | `409 Conflict` (request hash mismatch) |
| Crash after send, before record | Payment stays `submitting`; recovery queries the rail |
| Rail timeout | `unknown`; recovery queries the rail |
| Rail rejects | Compensating journal releases the hold |
| Two payments race for the same funds | Row lock; the second fails the funds check |
| Ledger vs rail mismatch | Reconciliation break → alert; fixed by compensating journal |
| Operator key compromised (USDC) | Daily limit caps loss; guardian pauses the vault |
| Primary DB lost | Synchronous replica promoted via quorum; in-doubt payments reconciled first |
