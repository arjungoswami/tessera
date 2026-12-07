# Roadmap

## Done
- Domain core: Money, typed IDs, double-entry journals, forward-only payment
  state machine, shared posting rules with in-flight clearing
- Deterministic chaos harness with invariant checks and a self-test
- Postgres store: append-only ledger with commit-time balance checks, cached
  balances with deadlock-free lock ordering, idempotency in the same
  transaction, outbox events, leased workers, inbound wires and suspense,
  8 continuous invariants
- HTTP API: payments, balance, ledger history, events, cancel, cursor
  pagination, `expand[]`, structured errors, versioning header, signed webhooks;
  ops endpoints for onboarding, review, inbound resolution, invariants and
  reconciliation
- Fedwire: ISO 20022 (pacs.008/002/028) client, business-day calendar with Fed
  holidays and the customer cutoff, and a networked simulator with dedupe,
  runtime fault injection, a statement and inbound delivery
- Sanctions screening: SDN-format lists, fuzzy name matching, wallet addresses,
  manual review with recorded decisions
- USDC on Base: PayoutVault adapter (alloy), single-writer nonces, confirmation
  depth, transient-refusal handling; tested on anvil
- PayoutVault verification: Foundry fuzz and invariants, Halmos, Certora spec,
  mutation check
- Reconciliation against the Fed statement and the vault
- Chaos test of the real service against Postgres; HTTP end-to-end test; demo

## Next
- [ ] Deploy the vault to Base Sepolia with Circle testnet USDC; run the demo against it
- [ ] Inbound USDC: per-client deposit addresses and an indexer that credits after finality
- [ ] Replace-by-fee for stuck transactions (same nonce, higher fee), tested with automine off
- [ ] Persist the message ID to (wallet, nonce) mapping before broadcast
- [ ] Return flows: send back held or unmatched inbound wires (pacs.004)
- [ ] Maker-checker: a second reviewer for releases above a threshold
- [ ] Metrics (Prometheus): in-doubt payment age, in-flight balance, outbox lag, invariant status
- [ ] Download and load the full SDN list (`sdn.csv` plus alternate names) on a schedule

## Later
- FedNow rail; multi-region standby with a reconciled cutover; CDC into an
  OLAP store for AML monitoring; Terraform module for a reference deployment
