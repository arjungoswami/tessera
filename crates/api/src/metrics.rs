//! Prometheus metrics (text exposition format), computed at scrape time.
//!
//! The gauges come from the database, so every instance reports the same
//! truth; request counters are per process. The ones to alert on:
//! - `tessera_invariant_violations > 0`: money is unaccounted for. Page.
//! - `tessera_in_doubt_oldest_seconds` growing: a rail is not answering.
//! - `tessera_outbox_oldest_undelivered_seconds` growing: webhooks are stuck.
//! - `tessera_manual_review_oldest_seconds`: compliance queue SLA.

use crate::AppState;
use std::fmt::Write;
use std::sync::atomic::{AtomicU64, Ordering};
use store::StoreError;

#[derive(Debug, Default)]
pub struct Metrics {
    pub requests_2xx: AtomicU64,
    pub requests_4xx: AtomicU64,
    pub requests_429: AtomicU64,
    pub requests_5xx: AtomicU64,
    /// Result of the last invariant check (set by the checker loop).
    pub invariant_violations: AtomicU64,
}

impl Metrics {
    pub fn observe(&self, status: u16) {
        let c = match status {
            429 => &self.requests_429,
            500..=599 => &self.requests_5xx,
            400..=499 => &self.requests_4xx,
            _ => &self.requests_2xx,
        };
        c.fetch_add(1, Ordering::Relaxed);
    }
}

fn line(out: &mut String, name: &str, help: &str, kind: &str, samples: &[(String, f64)]) {
    let _ = writeln!(out, "# HELP {name} {help}");
    let _ = writeln!(out, "# TYPE {name} {kind}");
    for (labels, v) in samples {
        let _ = writeln!(out, "{name}{labels} {v}");
    }
}

pub async fn render(st: &AppState) -> Result<String, StoreError> {
    let pool = st.store.pool();
    let mut out = String::new();

    let by_status: Vec<(String, i64)> = sqlx::query_as(
        "SELECT status, COUNT(*)::bigint FROM payments GROUP BY status ORDER BY status",
    )
    .fetch_all(pool)
    .await?;
    line(
        &mut out,
        "tessera_payments",
        "Payments by status.",
        "gauge",
        &by_status
            .into_iter()
            .map(|(s, n)| (format!("{{status=\"{s}\"}}"), n as f64))
            .collect::<Vec<_>>(),
    );

    let age = |sql: &'static str| async move {
        sqlx::query_scalar::<_, Option<f64>>(sql)
            .fetch_one(pool)
            .await
            .map(|v| v.unwrap_or(0.0))
    };
    let in_doubt = age(
        "SELECT extract(epoch from now() - min(updated_at))::float8 FROM payments
         WHERE status IN ('submitting','unknown')",
    )
    .await?;
    line(
        &mut out,
        "tessera_in_doubt_oldest_seconds",
        "Age of the oldest payment whose outcome at the rail is not yet known.",
        "gauge",
        &[(String::new(), in_doubt)],
    );
    let review = age(
        "SELECT extract(epoch from now() - min(updated_at))::float8 FROM payments WHERE status = 'manual_review'",
    )
    .await?;
    line(
        &mut out,
        "tessera_manual_review_oldest_seconds",
        "Age of the oldest payment waiting for a compliance decision.",
        "gauge",
        &[(String::new(), review)],
    );
    let outbox = age(
        "SELECT extract(epoch from now() - min(created_at))::float8 FROM outbox WHERE delivered_at IS NULL",
    )
    .await?;
    line(
        &mut out,
        "tessera_outbox_oldest_undelivered_seconds",
        "Age of the oldest event not yet delivered to its webhook.",
        "gauge",
        &[(String::new(), outbox)],
    );
    let undelivered: i64 =
        sqlx::query_scalar("SELECT COUNT(*)::bigint FROM outbox WHERE delivered_at IS NULL")
            .fetch_one(pool)
            .await?;
    line(
        &mut out,
        "tessera_outbox_undelivered",
        "Events not yet delivered.",
        "gauge",
        &[(String::new(), undelivered as f64)],
    );

    let in_flight: Vec<(String, i64)> = sqlx::query_as(
        "SELECT account_id, -amount FROM balances WHERE account_id LIKE 'acct_in_flight_%' AND currency = 'USD'",
    )
    .fetch_all(pool)
    .await?;
    line(
        &mut out,
        "tessera_in_flight_cents",
        "Accepted by a rail but not final, per clearing account.",
        "gauge",
        &in_flight
            .into_iter()
            .map(|(a, v)| (format!("{{account=\"{a}\"}}"), v as f64))
            .collect::<Vec<_>>(),
    );

    let inbound: Vec<(String, i64)> = sqlx::query_as(
        "SELECT status, COUNT(*)::bigint FROM inbound_transfers
         WHERE status IN ('suspense','held_for_review','returning') GROUP BY status ORDER BY status",
    )
    .fetch_all(pool)
    .await?;
    line(
        &mut out,
        "tessera_inbound_needing_action",
        "Inbound transfers waiting on operations.",
        "gauge",
        &inbound
            .into_iter()
            .map(|(s, n)| (format!("{{status=\"{s}\"}}"), n as f64))
            .collect::<Vec<_>>(),
    );

    let m = &st.metrics;
    line(
        &mut out,
        "tessera_invariant_violations",
        "Violations found by the last invariant check. Anything above zero is a page.",
        "gauge",
        &[(
            String::new(),
            m.invariant_violations.load(Ordering::Relaxed) as f64,
        )],
    );
    line(
        &mut out,
        "tessera_http_requests_total",
        "HTTP requests handled by this instance.",
        "counter",
        &[
            (
                "{class=\"2xx\"}".into(),
                m.requests_2xx.load(Ordering::Relaxed) as f64,
            ),
            (
                "{class=\"4xx\"}".into(),
                m.requests_4xx.load(Ordering::Relaxed) as f64,
            ),
            (
                "{class=\"429\"}".into(),
                m.requests_429.load(Ordering::Relaxed) as f64,
            ),
            (
                "{class=\"5xx\"}".into(),
                m.requests_5xx.load(Ordering::Relaxed) as f64,
            ),
        ],
    );
    Ok(out)
}
