# 0011: Chain finality, deposits and unreliable RPC providers

**Status:** accepted

## Context
A USDC payout can be mined and then dropped in a reorganization, and RPC
providers can be slow, rate limited, or limit how many blocks a log query may
cover. Deposits arrive as token transfer logs that may be read more than once.

## Decision
- A payout is completed only when the vault reports it as executed at the
  final block (a confirmation depth, or the chain's "safe" block). The
  transaction found for the payout must match the payment's recipient and
  amount; a mismatch is raised as an error, never accepted.
- Every transaction is written to a journal before it is broadcast. A stuck
  transaction is replaced at the same nonce only if that nonce belongs to the
  same payment, with a capped fee.
- Deposits are read in block ranges (`BASE_LOG_CHUNK_BLOCKS`) at most every
  `BASE_POLL_MS`, with overlap, and credited once final. Each deposit is keyed
  by transaction and log position, so re-reading never credits twice. Sub-cent
  dust goes to a fees account so every base unit is accounted for.
- RPC requests that are rate limited are retried with backoff. A check that
  cannot read the chain reports "unavailable", never a pass or a break.
- Reconciliation compares the vault's lifetime payout counter minus a
  baseline recorded when the ledger first recorded the vault's USDC.

## Consequences
- Works with free RPC tiers, at the cost of slower deposit detection.
- A fresh ledger can be attached to a vault that already has history.
