//! Payments: idempotent creation, state transitions and work claiming.

use crate::ledger::{lock_client_available, post_journal};
use crate::model::{error_json, Client, Failure, List, NewPayment, Payment, PaymentEvent};
use crate::{new_journal_id, new_payment_id, Result, Store, StoreError, Tx};
use chrono::{DateTime, NaiveDate, Utc};
use ledger_core::posting::{self, Legs};
use ledger_core::{AccountId, Currency, Money, PaymentId, PaymentStatus, Rail};
use rails::{message_id_for, Beneficiary};
use serde_json::Value;
use sqlx::postgres::PgRow;
use sqlx::types::Json;
use sqlx::Row;

const COLS: &str = "id, client_id, rail, amount, beneficiary, description, metadata, status, \
                    message_id, rail_ref, failure_code, failure_message, value_date, attempts, \
                    extract(epoch from created_at)::bigint AS created, updated_at";

/// What identifies a request for idempotency purposes.
#[derive(Debug, Clone, Copy)]
pub struct IdemRequest<'a> {
    pub key: &'a str,
    pub method: &'a str,
    pub path: &'a str,
    /// sha256 of the canonical request body.
    pub hash: &'a str,
}

/// The response for an idempotent request, fresh or replayed.
#[derive(Debug, Clone)]
pub struct Stored {
    pub status: u16,
    pub body: Value,
    pub replayed: bool,
}

/// Optional field updates that ride along with a transition.
#[derive(Debug, Clone, Default)]
pub struct Patch {
    pub rail_ref: Option<String>,
    pub failure: Option<(String, String)>,
    pub value_date: Option<NaiveDate>,
    /// When a worker should next look at the payment (defaults to now).
    pub next_attempt_at: Option<DateTime<Utc>>,
}

fn payment_from_row(r: &PgRow) -> Result<Payment> {
    let corrupt = |what: &str, v: &str| StoreError::Corrupt(format!("{what} {v:?}"));
    let id: String = r.try_get("id")?;
    let client: String = r.try_get("client_id")?;
    let rail: String = r.try_get("rail")?;
    let status: String = r.try_get("status")?;
    let Json(beneficiary): Json<Beneficiary> = r.try_get("beneficiary")?;
    let code: Option<String> = r.try_get("failure_code")?;
    let message: Option<String> = r.try_get("failure_message")?;
    Ok(Payment {
        id: PaymentId::parse(&id).ok_or_else(|| corrupt("payment id", &id))?,
        object: "payment",
        amount: r.try_get("amount")?,
        currency: "usd",
        rail: Rail::parse(&rail).ok_or_else(|| corrupt("rail", &rail))?,
        status: PaymentStatus::parse(&status).ok_or_else(|| corrupt("status", &status))?,
        beneficiary,
        description: r.try_get("description")?,
        metadata: r.try_get("metadata")?,
        rail_reference: r.try_get("rail_ref")?,
        failure: code.map(|code| Failure {
            code,
            message: message.unwrap_or_default(),
        }),
        value_date: r.try_get("value_date")?,
        created: r.try_get("created")?,
        events: None,
        client: AccountId::parse(&client).ok_or_else(|| corrupt("client id", &client))?,
        message_id: r.try_get("message_id")?,
        attempts: r.try_get("attempts")?,
        updated_at: r.try_get("updated_at")?,
    })
}

fn to_json<T: serde::Serialize>(v: &T) -> Result<Value> {
    serde_json::to_value(v).map_err(|e| StoreError::Invalid(e.to_string()))
}

async fn insert_outbox(
    tx: &mut Tx<'_>,
    client: &AccountId,
    topic: &str,
    payload: &Value,
) -> Result<()> {
    sqlx::query("INSERT INTO outbox (client_id, topic, payload) VALUES ($1, $2, $3)")
        .bind(client.as_str())
        .bind(topic)
        .bind(payload)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

async fn insert_event(
    tx: &mut Tx<'_>,
    id: &PaymentId,
    from: Option<PaymentStatus>,
    to: PaymentStatus,
    actor: &str,
    note: Option<&str>,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO payment_events (payment_id, from_status, to_status, actor, note)
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(id.as_str())
    .bind(from.map(PaymentStatus::as_str))
    .bind(to.as_str())
    .bind(actor)
    .bind(note)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

impl Store {
    /// `POST /v1/payments`.
    ///
    /// One transaction: claim the idempotency key, lock the client's
    /// available balance, check funds, post the hold, insert the payment, its
    /// audit event and its outbox event, and store the response.
    ///
    /// A concurrent request with the same key blocks on the key's primary
    /// key until this commits, then replays the stored response. A different
    /// body under the same key is a conflict. An insufficient-funds decline
    /// is stored too, so a retry gets the same answer instead of a surprise.
    pub async fn create_payment(
        &self,
        client: &Client,
        idem: IdemRequest<'_>,
        req: &NewPayment,
    ) -> Result<Stored> {
        let mut tx = self.begin().await?;
        let claimed = sqlx::query(
            "INSERT INTO idempotency_keys (client_id, key, request_method, request_path, request_hash)
             VALUES ($1, $2, $3, $4, $5) ON CONFLICT DO NOTHING",
        )
        .bind(client.id.as_str())
        .bind(idem.key)
        .bind(idem.method)
        .bind(idem.path)
        .bind(idem.hash)
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        if !claimed {
            tx.rollback().await?;
            return self.replay(client, idem).await;
        }

        let available = lock_client_available(&mut tx, &client.id).await?;
        if available < req.amount {
            let body = error_json(
                "payment_error",
                "balance_insufficient",
                format!(
                    "Your available USD balance is {}; this payment requires {}.",
                    Money::new(available, Currency::Usd),
                    Money::new(req.amount, Currency::Usd)
                ),
                Some("amount"),
            );
            finish_idem(&mut tx, client, idem.key, 402, &body).await?;
            tx.commit().await?;
            return Ok(Stored {
                status: 402,
                body,
                replayed: false,
            });
        }

        let id = new_payment_id();
        let amount = Money::new(req.amount, Currency::Usd);
        let hold = posting::hold(
            Legs {
                payment: &id,
                client: &client.id,
                rail: req.rail,
                amount,
            },
            new_journal_id(),
        )?;
        sqlx::query(
            "INSERT INTO payments (id, client_id, rail, amount, currency, beneficiary, description, metadata, status, message_id)
             VALUES ($1, $2, $3, $4, 'USD', $5, $6, $7, 'created', $8)",
        )
        .bind(id.as_str())
        .bind(client.id.as_str())
        .bind(req.rail.as_str())
        .bind(req.amount)
        .bind(Json(&req.beneficiary))
        .bind(&req.description)
        .bind(&req.metadata)
        .bind(message_id_for(&id))
        .execute(&mut *tx)
        .await?;
        post_journal(&mut tx, &hold).await?;
        insert_event(&mut tx, &id, None, PaymentStatus::Created, "api", None).await?;
        let payment = load(&mut tx, &id, None, false).await?;
        let body = to_json(&payment)?;
        insert_outbox(&mut tx, &client.id, "payment.created", &body).await?;
        finish_idem(&mut tx, client, idem.key, 202, &body).await?;
        tx.commit().await?;
        Ok(Stored {
            status: 202,
            body,
            replayed: false,
        })
    }

    async fn replay(&self, client: &Client, idem: IdemRequest<'_>) -> Result<Stored> {
        let row = sqlx::query(
            "SELECT request_method, request_path, request_hash, response_status, response_body
             FROM idempotency_keys WHERE client_id = $1 AND key = $2",
        )
        .bind(client.id.as_str())
        .bind(idem.key)
        .fetch_optional(self.pool())
        .await?
        .ok_or(StoreError::IdempotencyInProgress)?;
        let method: String = row.try_get("request_method")?;
        let path: String = row.try_get("request_path")?;
        let hash: String = row.try_get("request_hash")?;
        if method != idem.method || path != idem.path || hash != idem.hash {
            return Err(StoreError::IdempotencyMismatch);
        }
        let status: Option<i32> = row.try_get("response_status")?;
        let body: Option<Value> = row.try_get("response_body")?;
        match (status, body) {
            (Some(s), Some(body)) => Ok(Stored {
                status: u16::try_from(s).map_err(|_| StoreError::Corrupt("status".into()))?,
                body,
                replayed: true,
            }),
            _ => Err(StoreError::IdempotencyInProgress),
        }
    }

    pub async fn payment(
        &self,
        client: Option<&AccountId>,
        id: &PaymentId,
        expand_events: bool,
    ) -> Result<Payment> {
        let mut tx = self.begin().await?;
        let p = load(&mut tx, id, client, false).await?;
        let p = if expand_events {
            with_events(&mut tx, p).await?
        } else {
            p
        };
        tx.commit().await?;
        Ok(p)
    }

    pub async fn list_payments(
        &self,
        client: &AccountId,
        limit: usize,
        starting_after: Option<&PaymentId>,
        status: Option<PaymentStatus>,
    ) -> Result<List<Payment>> {
        let rows = sqlx::query(&format!(
            "SELECT {COLS} FROM payments
             WHERE client_id = $1 AND ($2::text IS NULL OR id < $2) AND ($3::text IS NULL OR status = $3)
             ORDER BY id DESC LIMIT $4"
        ))
        .bind(client.as_str())
        .bind(starting_after.map(|p| p.as_str()))
        .bind(status.map(PaymentStatus::as_str))
        .bind(limit as i64 + 1)
        .fetch_all(self.pool())
        .await?;
        let data = rows
            .iter()
            .map(payment_from_row)
            .collect::<Result<Vec<_>>>()?;
        Ok(List::page(data, limit))
    }

    /// Payments waiting for a human decision (all clients).
    pub async fn review_queue(&self, limit: usize) -> Result<Vec<Payment>> {
        let rows = sqlx::query(&format!(
            "SELECT {COLS} FROM payments WHERE status = 'manual_review' ORDER BY id LIMIT $1"
        ))
        .bind(limit as i64)
        .fetch_all(self.pool())
        .await?;
        let mut out = Vec::new();
        let mut tx = self.begin().await?;
        for r in &rows {
            out.push(with_events(&mut tx, payment_from_row(r)?).await?);
        }
        tx.commit().await?;
        Ok(out)
    }

    /// Move a payment `to` a new status inside the caller's transaction,
    /// posting the journals the transition requires (see
    /// [`ledger_core::posting`]), recording the audit event and writing the
    /// outbox event. The row is locked first, so concurrent workers see
    /// each other's results and the state machine rejects stale moves.
    pub async fn transition_in(
        &self,
        tx: &mut Tx<'_>,
        id: &PaymentId,
        to: PaymentStatus,
        actor: &str,
        note: Option<&str>,
        patch: &Patch,
    ) -> Result<Payment> {
        let p = load(tx, id, None, true).await?;
        let from = p.status;
        from.transition(to)?;
        let journals = posting::journals_for_transition(
            from,
            to,
            Legs {
                payment: &p.id,
                client: &p.client,
                rail: p.rail,
                amount: Money::new(p.amount, Currency::Usd),
            },
            &mut new_journal_id,
        )?;
        for j in &journals {
            post_journal(tx, j).await?;
        }
        let (code, message) = match &patch.failure {
            Some((c, m)) => (Some(c.as_str()), Some(m.as_str())),
            None => (None, None),
        };
        sqlx::query(
            "UPDATE payments SET status = $2,
                    rail_ref = COALESCE($3, rail_ref),
                    failure_code = COALESCE($4, failure_code),
                    failure_message = COALESCE($5, failure_message),
                    value_date = COALESCE($6, value_date),
                    next_attempt_at = COALESCE($7, now()),
                    updated_at = now()
             WHERE id = $1",
        )
        .bind(id.as_str())
        .bind(to.as_str())
        .bind(&patch.rail_ref)
        .bind(code)
        .bind(message)
        .bind(patch.value_date)
        .bind(patch.next_attempt_at)
        .execute(&mut **tx)
        .await?;
        insert_event(tx, id, Some(from), to, actor, note).await?;
        let after = load(tx, id, None, false).await?;
        insert_outbox(
            tx,
            &after.client,
            &format!("payment.{}", to.as_str()),
            &to_json(&after)?,
        )
        .await?;
        Ok(after)
    }

    /// [`Store::transition_in`] in its own transaction.
    pub async fn transition(
        &self,
        id: &PaymentId,
        to: PaymentStatus,
        actor: &str,
        note: Option<&str>,
        patch: &Patch,
    ) -> Result<Payment> {
        let mut tx = self.begin().await?;
        let p = self
            .transition_in(&mut tx, id, to, actor, note, patch)
            .await?;
        tx.commit().await?;
        Ok(p)
    }

    /// Cancel a payment that has not been handed to a rail yet.
    pub async fn cancel(&self, client: &AccountId, id: &PaymentId) -> Result<Payment> {
        let mut tx = self.begin().await?;
        let p = load(&mut tx, id, Some(client), true).await?;
        if !p.status.can_transition_to(PaymentStatus::Canceled) {
            return Err(StoreError::Transition(ledger_core::TransitionError {
                from: p.status,
                to: PaymentStatus::Canceled,
            }));
        }
        let p = self
            .transition_in(
                &mut tx,
                id,
                PaymentStatus::Canceled,
                "api",
                Some("canceled by client"),
                &Patch::default(),
            )
            .await?;
        tx.commit().await?;
        Ok(p)
    }

    /// Lease up to `limit` payments in any of `statuses` that are due, so
    /// that one worker processes each. The lease is just `next_attempt_at`
    /// pushed into the future: if the worker dies, the payment becomes due
    /// again when the lease runs out. Payments changed less than `min_age`
    /// ago are skipped (gives an in-flight submitter time to record its result
    /// before recovery looks at it).
    pub async fn lease(
        &self,
        statuses: &[PaymentStatus],
        limit: i64,
        lease: std::time::Duration,
        min_age: std::time::Duration,
    ) -> Result<Vec<Payment>> {
        let names: Vec<&str> = statuses.iter().map(|s| s.as_str()).collect();
        let rows = sqlx::query(&format!(
            "UPDATE payments SET next_attempt_at = now() + make_interval(secs => $3),
                                 attempts = attempts + 1
             WHERE id IN (
                 SELECT id FROM payments
                 WHERE status = ANY($1) AND next_attempt_at <= now()
                   AND updated_at <= now() - make_interval(secs => $4)
                 ORDER BY next_attempt_at
                 LIMIT $2
                 FOR UPDATE SKIP LOCKED)
             RETURNING {COLS}"
        ))
        .bind(&names)
        .bind(limit)
        .bind(lease.as_secs_f64())
        .bind(min_age.as_secs_f64())
        .fetch_all(self.pool())
        .await?;
        rows.iter().map(payment_from_row).collect()
    }

    /// Push a payment's next attempt out without changing its status
    /// (backoff, or waiting for the Fedwire window to open).
    pub async fn reschedule(
        &self,
        id: &PaymentId,
        at: DateTime<Utc>,
        value_date: Option<NaiveDate>,
    ) -> Result<()> {
        sqlx::query(
            "UPDATE payments SET next_attempt_at = $2, value_date = COALESCE($3, value_date) WHERE id = $1",
        )
        .bind(id.as_str())
        .bind(at)
        .bind(value_date)
        .execute(self.pool())
        .await?;
        Ok(())
    }
}

async fn finish_idem(
    tx: &mut Tx<'_>,
    client: &Client,
    key: &str,
    status: i32,
    body: &Value,
) -> Result<()> {
    sqlx::query(
        "UPDATE idempotency_keys SET response_status = $3, response_body = $4
         WHERE client_id = $1 AND key = $2",
    )
    .bind(client.id.as_str())
    .bind(key)
    .bind(status)
    .bind(body)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn load(
    tx: &mut Tx<'_>,
    id: &PaymentId,
    client: Option<&AccountId>,
    for_update: bool,
) -> Result<Payment> {
    let lock = if for_update { "FOR UPDATE" } else { "" };
    let row = sqlx::query(&format!(
        "SELECT {COLS} FROM payments WHERE id = $1 AND ($2::text IS NULL OR client_id = $2) {lock}"
    ))
    .bind(id.as_str())
    .bind(client.map(|c| c.as_str()))
    .fetch_optional(&mut **tx)
    .await?
    .ok_or(StoreError::NotFound)?;
    payment_from_row(&row)
}

async fn with_events(tx: &mut Tx<'_>, mut p: Payment) -> Result<Payment> {
    let rows = sqlx::query(
        "SELECT from_status, to_status, actor, note, extract(epoch from at)::bigint AS at
         FROM payment_events WHERE payment_id = $1 ORDER BY id",
    )
    .bind(p.id.as_str())
    .fetch_all(&mut **tx)
    .await?;
    p.events = Some(
        rows.iter()
            .map(|r| {
                Ok(PaymentEvent {
                    from: r.try_get("from_status")?,
                    to: r.try_get("to_status")?,
                    actor: r.try_get("actor")?,
                    note: r.try_get("note")?,
                    at: r.try_get("at")?,
                })
            })
            .collect::<Result<Vec<_>>>()?,
    );
    Ok(p)
}
