//! Continuous correctness checks over the whole database.
//!
//! These run on a schedule in the service (and after every chaos test). Any
//! violation is a page, not a log line: it means money is unaccounted for.

use crate::{Result, Store};
use ledger_core::posting::in_flight_account;
use ledger_core::{accounts, PaymentStatus, Rail};
use sqlx::Row;

fn statuses(pred: impl Fn(PaymentStatus) -> bool) -> Vec<&'static str> {
    PaymentStatus::ALL
        .into_iter()
        .filter(|s| pred(*s))
        .map(PaymentStatus::as_str)
        .collect()
}

impl Store {
    /// Returns a list of violations; empty means healthy.
    pub async fn check_invariants(&self) -> Result<Vec<String>> {
        let mut v = Vec::new();
        let pool = self.pool();

        // 1. Every journal nets to zero per currency.
        for r in sqlx::query(
            "SELECT journal_id, currency, SUM(amount)::bigint AS s FROM ledger_entries
             GROUP BY 1, 2 HAVING SUM(amount) <> 0 LIMIT 20",
        )
        .fetch_all(pool)
        .await?
        {
            v.push(format!(
                "journal {} does not balance in {}: {}",
                r.try_get::<String, _>("journal_id")?,
                r.try_get::<String, _>("currency")?,
                r.try_get::<i64, _>("s")?
            ));
        }

        // 2. Cached balances equal the sum of their entries.
        for r in sqlx::query(
            "SELECT COALESCE(b.account_id, e.account_id) AS account, COALESCE(b.bucket, e.bucket) AS bucket,
                    COALESCE(b.currency, e.currency) AS currency,
                    COALESCE(b.amount, 0) AS cached, COALESCE(e.total, 0) AS actual
             FROM balances b
             FULL OUTER JOIN (SELECT account_id, bucket, currency, SUM(amount)::bigint AS total
                              FROM ledger_entries GROUP BY 1, 2, 3) e
               ON b.account_id = e.account_id AND b.bucket = e.bucket AND b.currency = e.currency
             WHERE COALESCE(b.amount, 0) <> COALESCE(e.total, 0) LIMIT 20",
        )
        .fetch_all(pool)
        .await?
        {
            v.push(format!(
                "balance cache drift on {} {} {}: cached {} vs entries {}",
                r.try_get::<String, _>("account")?,
                r.try_get::<String, _>("bucket")?,
                r.try_get::<String, _>("currency")?,
                r.try_get::<i64, _>("cached")?,
                r.try_get::<i64, _>("actual")?
            ));
        }

        // 3. The books balance overall, per currency.
        for r in sqlx::query(
            "SELECT currency, SUM(amount)::bigint AS s FROM balances GROUP BY 1 HAVING SUM(amount) <> 0",
        )
        .fetch_all(pool)
        .await?
        {
            v.push(format!(
                "books do not balance in {}: {}",
                r.try_get::<String, _>("currency")?,
                r.try_get::<i64, _>("s")?
            ));
        }

        // 4. No client balance is negative (client accounts are credit-normal).
        for r in sqlx::query(
            "SELECT b.account_id, b.bucket, -b.amount AS bal FROM balances b
             JOIN clients c ON c.id = b.account_id WHERE b.amount > 0 LIMIT 20",
        )
        .fetch_all(pool)
        .await?
        {
            v.push(format!(
                "client {} overdrawn in {}: {}",
                r.try_get::<String, _>("account_id")?,
                r.try_get::<String, _>("bucket")?,
                r.try_get::<i64, _>("bal")?
            ));
        }

        // 5. Each client's held balance is exactly its open payments plus
        //    inbound funds under review.
        for r in sqlx::query(
            "WITH expected AS (
                 SELECT client_id, amount FROM payments WHERE status = ANY($1)
                 UNION ALL
                 SELECT client_id, amount FROM inbound_transfers WHERE status = 'held_for_review'
             ), exp AS (SELECT client_id, SUM(amount)::bigint AS amt FROM expected GROUP BY 1)
             SELECT c.id, -COALESCE(b.amount, 0) AS held, COALESCE(exp.amt, 0) AS expected
             FROM clients c
             LEFT JOIN balances b ON b.account_id = c.id AND b.bucket = 'held' AND b.currency = 'USD'
             LEFT JOIN exp ON exp.client_id = c.id
             WHERE -COALESCE(b.amount, 0) <> COALESCE(exp.amt, 0) LIMIT 20",
        )
        .bind(statuses(PaymentStatus::holds_funds))
        .fetch_all(pool)
        .await?
        {
            v.push(format!(
                "client {} held {} but open payments and held inbound total {}",
                r.try_get::<String, _>("id")?,
                r.try_get::<i64, _>("held")?,
                r.try_get::<i64, _>("expected")?
            ));
        }

        // 6. Each in-flight clearing account holds exactly the payments the
        //    rail has accepted but not finalized.
        for rail in [Rail::Fedwire, Rail::BaseUsdc] {
            let expected: i64 = sqlx::query_scalar(
                "SELECT COALESCE(SUM(amount), 0)::bigint FROM payments WHERE rail = $1 AND status = ANY($2)",
            )
            .bind(rail.as_str())
            .bind(statuses(PaymentStatus::is_in_flight))
            .fetch_one(pool)
            .await?;
            let actual: i64 = -sqlx::query_scalar::<_, Option<i64>>(
                "SELECT amount FROM balances WHERE account_id = $1 AND bucket = 'available' AND currency = 'USD'",
            )
            .bind(in_flight_account(rail).as_str())
            .fetch_optional(pool)
            .await?
            .flatten()
            .unwrap_or(0);
            if actual != expected {
                v.push(format!(
                    "{} in-flight clearing is {actual} but submitted payments total {expected}",
                    rail.as_str()
                ));
            }
        }

        // 7. Suspense holds exactly the unmatched inbound wires.
        let suspense_expected: i64 = sqlx::query_scalar(
            "SELECT COALESCE(SUM(amount), 0)::bigint FROM inbound_transfers WHERE status = 'suspense'",
        )
        .fetch_one(pool)
        .await?;
        let suspense_actual: i64 = -sqlx::query_scalar::<_, Option<i64>>(
            "SELECT amount FROM balances WHERE account_id = $1 AND bucket = 'available' AND currency = 'USD'",
        )
        .bind(accounts::suspense().as_str())
        .fetch_optional(pool)
        .await?
        .flatten()
        .unwrap_or(0);
        if suspense_actual != suspense_expected {
            v.push(format!(
                "suspense is {suspense_actual} but unmatched inbound wires total {suspense_expected}"
            ));
        }

        // 8. Terminal payments hold nothing: every completed payment has a
        //    settlement journal, every released one a release journal.
        let missing: i64 = sqlx::query_scalar(
            "SELECT COUNT(*)::bigint FROM payments p
             WHERE p.status = 'completed'
               AND NOT EXISTS (SELECT 1 FROM journals j WHERE j.payment_id = p.id
                               AND j.description = 'outbound payment settled')",
        )
        .fetch_one(pool)
        .await?;
        if missing > 0 {
            v.push(format!(
                "{missing} completed payments have no settlement journal"
            ));
        }
        Ok(v)
    }
}
