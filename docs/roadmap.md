# Roadmap

## Done
- Domain core: Money, typed IDs, double-entry journals, forward-only payment
  state machine, shared posting rules with in-flight clearing
- Deterministic chaos harness with invariant checks and a self-test
- Postgres store: append-only ledger with commit-time balance checks, cached
  balances with deadlock-free lock ordering, idempotency in the same
  transaction, outbox events, leased workers, nine continuous invariants
- HTTP API: payments, balance, ledger history, events, cancel, counterparties,
  incoming transfers, cursor pagination with Link headers, `expand[]`, ETags,
  structured errors, versioning header, Standard Webhooks signatures, rate
  limits; operations endpoints for onboarding, review, returns, freezes, key
  rotation, invariants, reconciliation and metrics
- Fedwire: ISO 20022 (pacs.008/002/028/004), business-day calendar with Fed
  holidays and the customer cutoff, and a networked simulator with dedupe,
  fault injection, a statement, incoming wires and returns
- Sanctions screening: SDN-format lists, fuzzy name matching, wallet addresses
- Compliance controls: manual review, two-person rule with per-reviewer
  tokens and review rounds, freezes, counterparty blocking
- USDC on Base: vault adapter with the transaction journaled before broadcast,
  same-nonce replacement for stuck transactions, finality checked against the
  vault, deposit scanning at per-client addresses, RPC rate-limit handling
- PayoutVault: two-step ownership, recipient checks; Foundry fuzz and
  invariants, Halmos, Certora, mutation check
- Deployed on Base Sepolia, owned by a 2-of-3 Safe, source verified
- Reconciliation against the Fed statement and the vault
- Prometheus metrics; demo dashboard; exactness and conservation tests
- Container images for the service and the demo, published with each release;
  dependency audit in CI

## Next
- [ ] Download and load the full SDN list (`sdn.csv` plus alternate names) on a schedule
- [ ] Sweep USDC from deposit addresses into the vault (needs a key per address, or a deposit contract)
- [ ] A signing service (HSM or MPC) instead of an operator key in the process
- [ ] Screening of deposit sender addresses with an on-chain analytics provider

## Later
- FedNow rail; multi-region standby with a reconciled cutover; CDC into an
  OLAP store for AML monitoring; Terraform module for a reference deployment
