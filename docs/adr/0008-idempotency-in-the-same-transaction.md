# 0008: Idempotency keys are claimed in the same transaction as the work

**Status:** accepted

## Context
A common design writes an `in_progress` idempotency row, does the work, then
marks it complete. If the process dies in between, the key is stuck, and the
code needs a timeout to decide when "in progress" really means "abandoned".

## Decision
`POST /v1/payments` claims the key with `INSERT ... ON CONFLICT DO NOTHING`
inside the same transaction that locks the balance, posts the hold, inserts
the payment and stores the response. A concurrent request with the same key
waits on the primary key until the first commits, then replays the stored
response. It waits at most 3 seconds (a lock timeout); after that it gets
`409 request_in_progress` and can retry. If the first rolls back, the key was
never claimed.

- Keys are scoped to the caller (each client, or the operations scope), so two
  clients can use the same key without colliding.
- A retry is answered from the stored response before any other check runs.
  If the account was frozen after the first request, the retry still gets the
  original answer instead of a different one.

- Same key, same canonical body (keys sorted): the stored response, with
  `Idempotent-Replayed: true`.
- Same key, different body or path: `409 idempotency_key_reused`.
- Business declines (`402 balance_insufficient`) are stored and replayed too,
  so a retry never turns a decline into a surprise payment.
- Keys expire after 24 hours; the ledger and events are the long-term record.

## Consequences
- No stuck keys and no "in progress" timeouts.
- Duplicate requests wait for a few milliseconds instead of failing.
- 20 concurrent retries with one key create exactly one payment
  (`concurrent_retries_with_one_key_create_one_payment`).
