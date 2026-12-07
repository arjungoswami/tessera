# 0006: In-flight clearing accounts and one set of posting rules

**Status:** accepted

## Context
Between "the rail accepted it" and "it is final" (a USDC payout waiting for
confirmations, or any rail that settles later than it acknowledges), the money
is neither the client's nor gone. Keeping it in the client's `held` bucket
hides that state; removing it from reserves early misstates the books.

Separately, the in-memory simulator and the Postgres store each had their own
journal code, so the chaos harness could pass while the service posted
something different.

## Decision
- Each rail has an in-flight clearing account. `submitted` moves the hold into
  it; `completed` clears it against reserves (Fedwire) or the USDC treasury
  through a USD/USDC conversion account (two currencies, each leg balanced);
  a rejection after acceptance returns it to the client.
- `ledger_core::posting::journals_for_transition(from, to, ...)` is the only
  code that decides which journals a transition posts. The simulator and the
  store both call it.
- The USDC treasury's opening float is owners' capital (`equity`), so the Fed
  master account moves only for client wires and reconciles line by line with
  the Fed statement.

## Consequences
- Invariants can say exactly where every open payment's money is: client
  `held` for payments not yet accepted, in-flight for accepted ones.
- The deterministic harness and the service share accounting rules by
  construction.
- One more journal per payment.
