# 0001: Double-entry, append-only ledger

**Status:** accepted

## Context
Balances that are edited in place lose history, can't be audited and can drift
from what actually happened.

## Decision
Every money movement is a journal of entries that nets to zero per currency.
Ledger tables are append-only (enforced by Postgres triggers). Balances are a
cache updated in the same transaction and continuously checked against entries.
Corrections are compensating journals.

## Consequences
- Full audit trail and the ability to rebuild any balance at any point in time.
- Conservation is checkable at any moment.
- Slightly more writes per payment; negligible at our scale.
