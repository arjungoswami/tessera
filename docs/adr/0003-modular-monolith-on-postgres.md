# 0003: Modular monolith on a single Postgres

**Status:** accepted

## Context
Splitting the ledger across services would require distributed transactions for
every payment. Expected volume is far below what one Postgres primary handles.

## Decision
One Rust service with clean modules (API, ledger, payments, screening, rails),
one Postgres database, so each state change and its journals commit atomically.
Exceptions: the signing service (security isolation) and the rail adapters /
chain indexer (contain failures of external systems).

## Consequences
- Strong consistency with no distributed transactions.
- Fewer moving parts to secure and operate.
- Revisit if a team or scaling boundary requires it.
