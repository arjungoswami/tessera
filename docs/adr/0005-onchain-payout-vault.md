# 0005: Pay USDC through a PayoutVault contract, not raw transfers

**Status:** accepted

## Context
With raw ERC-20 transfers, exactly-once depends entirely on off-chain nonce
discipline, and a compromised signing key can drain the treasury.

## Decision
Treasury USDC sits in `PayoutVault`. Payouts call
`payout(keccak256(message_id), to, amount)`, which:
- rejects any reused message ID (on-chain exactly-once),
- is callable only by the operator,
- enforces a daily outflow limit,
- can be paused by a guardian and unpaused only by the owner.

The contract is small on purpose so it can be fuzzed, symbolically tested
(Halmos) and formally verified (Certora).

## Consequences
- Defense in depth: the off-chain core and the chain both enforce exactly-once.
- Slightly higher gas than a plain transfer.
- The contract is now critical code and needs its verification suite kept green.
