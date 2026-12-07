//! Events and webhook delivery state.
//!
//! The outbox row *is* the event: it was written in the same transaction as
//! the change it describes, so an event exists if and only if the change
//! committed. Delivery is at least once; consumers dedupe on the event ID.

use crate::ledger::parse_numeric_cursor;
use crate::model::{Direction, Event, EventData, List};
use crate::{Result, Store};
use chrono::{DateTime, Utc};
use ledger_core::AccountId;
use serde_json::Value;
use sqlx::postgres::PgRow;
use sqlx::Row;

#[derive(Debug, Clone)]
pub struct PendingDelivery {
    pub outbox_id: i64,
    pub event: Event,
    pub attempts: i32,
    pub webhook_url: Option<String>,
    pub webhook_secret: Option<String>,
}

fn event_from_row(r: &PgRow) -> Result<Event> {
    let payload: Value = r.try_get("payload")?;
    Ok(Event {
        id: format!("evt_{}", r.try_get::<i64, _>("id")?),
        object: "event",
        kind: r.try_get("topic")?,
        created: r.try_get("created")?,
        data: EventData { object: payload },
    })
}

impl Store {
    /// A client's events, newest first, paged by `evt_<n>` in either direction.
    pub async fn events(
        &self,
        client: &AccountId,
        limit: usize,
        cursor: Option<(Direction, &str)>,
    ) -> Result<List<Event>> {
        let (dir, at) = parse_numeric_cursor(cursor, "evt_")?;
        let (cmp, order) = match dir {
            Direction::Older => ("<", "DESC"),
            Direction::Newer => (">", "ASC"),
        };
        let rows = sqlx::query(&format!(
            "SELECT id, topic, payload, extract(epoch from created_at)::bigint AS created
             FROM outbox WHERE client_id = $1 AND ($2::bigint IS NULL OR id {cmp} $2)
             ORDER BY id {order} LIMIT $3"
        ))
        .bind(client.as_str())
        .bind(at)
        .bind(limit as i64 + 1)
        .fetch_all(self.pool())
        .await?;
        let data = rows
            .iter()
            .map(event_from_row)
            .collect::<Result<Vec<_>>>()?;
        Ok(List::page(data, limit, dir))
    }

    /// Lease undelivered events for the webhook worker.
    pub async fn lease_deliveries(
        &self,
        limit: i64,
        lease: std::time::Duration,
    ) -> Result<Vec<PendingDelivery>> {
        let rows = sqlx::query(
            "WITH leased AS (
                 UPDATE outbox SET next_attempt_at = now() + make_interval(secs => $2),
                                   attempts = attempts + 1
                 WHERE id IN (SELECT id FROM outbox
                              WHERE delivered_at IS NULL AND next_attempt_at <= now()
                              ORDER BY id LIMIT $1 FOR UPDATE SKIP LOCKED)
                 RETURNING id, client_id, topic, payload, attempts, created_at)
             SELECT l.id, l.topic, l.payload, l.attempts,
                    extract(epoch from l.created_at)::bigint AS created,
                    c.webhook_url, c.webhook_secret
             FROM leased l LEFT JOIN clients c ON c.id = l.client_id
             ORDER BY l.id",
        )
        .bind(limit)
        .bind(lease.as_secs_f64())
        .fetch_all(self.pool())
        .await?;
        rows.iter()
            .map(|r| {
                Ok(PendingDelivery {
                    outbox_id: r.try_get("id")?,
                    event: event_from_row(r)?,
                    attempts: r.try_get("attempts")?,
                    webhook_url: r.try_get("webhook_url")?,
                    webhook_secret: r.try_get("webhook_secret")?,
                })
            })
            .collect()
    }

    pub async fn mark_delivered(&self, outbox_id: i64) -> Result<()> {
        sqlx::query("UPDATE outbox SET delivered_at = now(), last_error = NULL WHERE id = $1")
            .bind(outbox_id)
            .execute(self.pool())
            .await?;
        Ok(())
    }

    /// Stop retrying an event that keeps failing. It stays readable through
    /// `GET /v1/events`, and `last_error` says why delivery stopped.
    pub async fn mark_delivery_dead(&self, outbox_id: i64, error: &str) -> Result<()> {
        sqlx::query(
            "UPDATE outbox SET last_error = $2, next_attempt_at = 'infinity' WHERE id = $1",
        )
        .bind(outbox_id)
        .bind(format!("gave up after repeated failures: {error}"))
        .execute(self.pool())
        .await?;
        Ok(())
    }

    pub async fn mark_delivery_failed(
        &self,
        outbox_id: i64,
        error: &str,
        retry_at: DateTime<Utc>,
    ) -> Result<()> {
        sqlx::query("UPDATE outbox SET last_error = $2, next_attempt_at = $3 WHERE id = $1")
            .bind(outbox_id)
            .bind(error)
            .bind(retry_at)
            .execute(self.pool())
            .await?;
        Ok(())
    }
}
