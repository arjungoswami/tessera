# 0002: An unknown outcome is resolved by querying the rail, never by resending

**Status:** accepted

## Context
After a timeout, a dropped response or a crash between sending and recording, we
can't know whether money moved. Wires are final once accepted, so a blind
retry can pay twice.

## Decision
- Every rail message carries a deterministic `message_id` derived from the payment ID.
- `submitting` is persisted before the send.
- A recovery job queries the rail for in-doubt payments. Resend only when the rail
  confirms it never received the message, and only with the same `message_id`.
- The state machine has no edge from `unknown` back to `submitting`.

## Consequences
- In-doubt payments can take longer to resolve.
- The chaos harness exercises this path on every CI run, and its `--naive-retry`
  mode demonstrates that the alternative produces double payments.
