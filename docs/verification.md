# Verification

Correctness is checked at increasing strength. Each layer catches bugs the
previous one can miss, and the strongest layers are themselves checked for
the ability to fail.

## Rust

| Layer | Where | What it shows |
|---|---|---|
| Unit tests | `crates/*/src` | Money arithmetic, journal balancing, allowed transitions, posting rules, ISO 20022 round trips and exact amount parsing, ABA checksums, Fed holidays and cutoffs, screening matches and non-matches, request validation |
| Property tests (`proptest`) | `crates/ledger-core/tests/properties.rs` | For random inputs: a journal builds iff it balances; arithmetic never wraps; random state-machine walks never leave a final state or resend from `unknown` |
| Deterministic chaos simulation | `crates/sim` | Thousands of payments with dropped responses, refused connections, rejections, crashes between send and record, and client retries; then conservation, no overdraft, holds match open payments, in-flight drains, every payment final, rail settlements match ledger completions, reconciliation |
| Chaos fuzzing | `crates/sim/tests/chaos_properties.rs` | Random seeds times random fault rates; zero violations allowed |
| Harness self-test | `sim --naive-retry` | A deliberately broken retry policy must be detected |
| Store against Postgres | `crates/store/tests/store.rs` | Idempotent replay and mismatch; stored 402s; 50 parallel payments never overdraw; 20 concurrent retries create one payment; append-only triggers; unbalanced journals refused at commit; clearing flows; cancel rules; inbound matching, screening, suspense and dedupe; leases hand each payment to one worker |
| Service chaos test | `crates/api/tests/chaos_pg.rs` | The real workers as 3 concurrent instances, concurrent clients retrying, deposits arriving, a faulty rail and injected crashes after send. Every payment final, every invariant holds, the rail matches the ledger exactly, the audit trail matches each payment's status |
| End to end over HTTP | `crates/api/tests/http_e2e.rs` | API, workers and the Fedwire simulator on real sockets: auth, validation, idempotency, settlement, rejection, sanctions review, threshold review, declines, cancel, pagination, events, invariants and reconciliation |
| USDC rail on a real EVM | `crates/rails/tests/base_anvil.rs` | The compiled vault on anvil: payout, confirmation depth, refused duplicate, concurrent payouts through the nonce manager, pause |

The simulation is deterministic per seed, so any failure is reproducible with
`cargo run -p sim -- --seed <N>`. Database tests need `DATABASE_URL` (they
skip without it, unless `TESSERA_REQUIRE_DB=1`, as in CI); the anvil test needs
`anvil` and `forge build` artifacts (`TESSERA_REQUIRE_CHAIN=1` makes that
mandatory).

**Does the service chaos test bite?** Replacing "an unknown outcome is
unknown" with "a timeout is a failure" in the submitter makes it fail: the
rail settled 264 wires while the ledger completed 237, because 27 clients were
refunded for wires that went out.

## Contracts (`contracts/`)

| Layer | Tool | Coverage |
|---|---|---|
| Unit + fuzz | Foundry (`testFuzz_*`, 1,000 runs each) | Exactly-once, access control, pause, daily limit and reset, lowering the limit, conservation, input validation |
| Stateful invariants | Foundry invariant testing with a handler and ghost variables | Over random call sequences: conservation, no message ID paid twice, no unauthorized payout, daily limit. `afterInvariant` fails the campaign if no payout ever succeeded or no replay was ever attempted, so it cannot pass vacuously |
| Symbolic | Halmos (`check_*`) | For **all** argument values in each scenario: no double payout, operator-only, conservation and limit, limit resets the next day, pause blocks payouts, only the owner unpauses |
| Mutation check | `mutation-check.sh` | 8 planted bugs (never marking executed, skipping the replay check, anyone can pay, pause ignored, no limit check, limit never resets, `totalPaid` not tracked, guardian can unpause). Each is caught by Foundry and, independently, by Halmos |
| Formal | Certora (`certora/PayoutVault.spec`) | For **all** reachable states: idempotency, executed flags are permanent, operator-only, pause, owner-only unpause, conservation, `totalPaid` monotonic and changed only by `payout`, daily limit, owner-only operator changes |

Fuzzing samples the input space, Halmos covers it exhaustively for bounded
scenarios, and Certora proves rules over every function and state. The
mutation check confirms the first two can actually fail.
