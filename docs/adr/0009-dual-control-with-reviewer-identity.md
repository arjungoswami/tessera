# 0009: Two-person rule with reviewer tokens and review rounds

**Status:** accepted

## Context
Large approvals, releases of held money and assignments of unmatched money
should need two different people. If reviewers type their own names into a
request made with a shared admin token, one person can approve twice under
two names. And if approvals are simply counted per payment, approvals given
for a different decision, or before a payment came back to review, could be
counted again.

## Decision
- Each reviewer has a personal token (`TESSERA_REVIEWER_TOKENS`,
  `name=token`). The reviewer's name is taken from the token, never from the
  request body. Bad or reused tokens stop the service at startup. Without
  reviewer tokens (local demos only), names come from the request body and
  the service logs a warning.
- Approvals are stored per subject, action (approve, release, assign) and
  round, in an append-only table. A payment that returns to manual review
  from another state starts a new round. Only approvals for the same action
  and round count toward the two-person rule.
- The same reviewer approving twice counts once.

## Consequences
- One person cannot satisfy the rule alone, even with access to the admin token.
- Every decision is recorded with the reviewer's name, for audit.
- Tested in `crates/api/tests/http_features.rs` (`security_controls`) and
  `crates/store/tests/store.rs` (`approvals_for_one_decision_do_not_count_for_another`).
