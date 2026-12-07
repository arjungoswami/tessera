//! Payments: idempotent creation, state transitions, reviews and work claiming.

use crate::idempotency::{IdemRequest, IdemStart, Stored};
use crate::ledger::{lock_client_available, post_journal};
use crate::model::{
    error_json, Approval, Client, Direction, Failure, List, NewPayment, Payment, PaymentEvent,
};
use crate::{new_journal_id, new_payment_id, Result, Store, StoreError, Tx};
use chrono::{DateTime, NaiveDate, Utc};
use ledger_core::posting::{self, Legs};
use ledger_core::{AccountId, Currency, Money, PaymentId, PaymentStatus, Rail, TransitionError};
use rails::{message_id_for, Beneficiary};
use serde_json::Value;
use sqlx::postgres::PgRow;
use sqlx::types::Json;
use sqlx::Row;

const COLS: &str = "id, client_id, rail, amount, beneficiary, description, metadata, status, \
                    message_id, rail_ref, failure_code, failure_message, value_date, attempts, \
                    version, counterparty_id, return_ref, \
                    extract(epoch from created_at)::bigint AS created, updated_at";

/// Optional field updates that ride along with a transition.
#[derive(Debug, Clone, Default)]
pub struct Patch {
    pub rail_ref: Option<String>,
    pub failure: Option<(String, String)>,
    pub value_date: Option<NaiveDate>,
    /// When a worker should next look at the payment (defaults to now).
    pub next_attempt_at: Option<DateTime<Utc>>,
    /// Only apply if the payment is still at this version (`If-Match`).
    pub if_version: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewDecision {
    Approve,
    Block,
}

/// A reviewer's decision on a payment in manual review.
#[derive(Debug, Clone)]
pub struct Review<'a> {
    pub decision: ReviewDecision,
    pub reviewer: &'a str,
    pub note: Option<&'a str>,
    /// Approvals at or above this many cents need two different reviewers.
    pub dual_control_threshold: i64,
    /// Value date to set on approval (Fedwire).
    pub approved_value_date: Option<NaiveDate>,
    /// Only apply if the payment is still at this version (`If-Match`).
    pub if_version: Option<i64>,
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
        counterparty: r.try_get("counterparty_id")?,
        return_reference: r.try_get("return_ref")?,
        failure: code.map(|code| Failure {
            code,
            message: message.unwrap_or_default(),
        }),
        value_date: r.try_get("value_date")?,
        created: r.try_get("created")?,
        events: None,
        approvals: None,
        client: AccountId::parse(&client).ok_or_else(|| corrupt("client id", &client))?,
        message_id: r.try_get("message_id")?,
        attempts: r.try_get("attempts")?,
        version: r.try_get("version")?,
        updated_at: r.try_get("updated_at")?,
    })
}

fn to_json<T: serde::Serialize>(v: &T) -> Result<Value> {
    serde_json::to_value(v).map_err(|e| StoreError::Invalid(e.to_string()))
}

pub(crate) async fn insert_outbox(
    tx: &mut Tx<'_>,
    client: Option<&str>,
    topic: &str,
    payload: &Value,
) -> Result<()> {
    sqlx::query("INSERT INTO outbox (client_id, topic, payload) VALUES ($1, $2, $3)")
        .bind(client)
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

/// Record one reviewer's approval (once per reviewer) and return every
/// approval for the same
/// subject, action and round. Only those count toward dual control:
/// approvals given for a different action, or in an earlier review of the
/// same payment, do not.
pub(crate) async fn approve(
    tx: &mut Tx<'_>,
    subject: &str,
    action: &str,
    round: i32,
    reviewer: &str,
    note: Option<&str>,
) -> Result<(bool, Vec<Approval>)> {
    let inserted = sqlx::query(
        "INSERT INTO approvals (subject_id, action, round, reviewer, note) VALUES ($1, $2, $3, $4, $5)
         ON CONFLICT (subject_id, action, round, reviewer) DO NOTHING",
    )
    .bind(subject)
    .bind(action)
    .bind(round)
    .bind(reviewer)
    .bind(note)
    .execute(&mut **tx)
    .await?
    .rows_affected()
        > 0;
    let given = approvals(tx, subject)
        .await?
        .into_iter()
        .filter(|a| a.action == action && a.round == round)
        .collect();
    Ok((inserted, given))
}

/// How many times a payment has entered manual review from another state
/// (the current round). Events within review, such as a first approval, do
/// not start a new round.
async fn review_round(tx: &mut Tx<'_>, payment: &str) -> Result<i32> {
    let n: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM payment_events WHERE payment_id = $1 AND to_status = 'manual_review'
         AND from_status IS DISTINCT FROM 'manual_review'",
    )
    .bind(payment)
    .fetch_one(&mut **tx)
    .await?;
    Ok(i32::try_from(n).unwrap_or(i32::MAX))
}

pub(crate) async fn approvals(tx: &mut Tx<'_>, subject: &str) -> Result<Vec<Approval>> {
    let rows = sqlx::query(
        "SELECT action, round, reviewer, note, extract(epoch from at)::bigint AS at
         FROM approvals WHERE subject_id = $1 ORDER BY id",
    )
    .bind(subject)
    .fetch_all(&mut **tx)
    .await?;
    rows.iter()
        .map(|r| {
            Ok(Approval {
                action: r.try_get("action")?,
                round: r.try_get("round")?,
                reviewer: r.try_get("reviewer")?,
                note: r.try_get("note")?,
                at: r.try_get("at")?,
            })
        })
        .collect()
}

impl Store {
    /// `POST /v1/payments`.
    ///
    /// One transaction: claim the idempotency key, lock the client's
    /// available balance, check funds, post the hold, insert the payment, its
    /// audit event and its outbox event, and store the response. An
    /// insufficient-funds decline is stored too, so a retry gets the same
    /// answer instead of a surprise.
    pub async fn create_payment(
        &self,
        client: &Client,
        idem: IdemRequest<'_>,
        req: &NewPayment,
    ) -> Result<Stored> {
        let mut tx = match self.idem_begin(idem).await? {
            IdemStart::Replay(s) => return Ok(s),
            IdemStart::Fresh(tx) => tx,
        };

        // A counterparty must still be payable now, not just when it was saved.
        if let Some(cp) = &req.counterparty_id {
            let row: Option<(String, bool)> = sqlx::query_as(
                "SELECT status, blocked FROM counterparties WHERE id = $1 AND client_id = $2 FOR SHARE",
            )
            .bind(cp)
            .bind(client.id.as_str())
            .fetch_optional(&mut *tx)
            .await?;
            let decline = match row {
                Some((status, false)) if status == "active" => None,
                Some(_) => Some((
                    409,
                    "counterparty_not_payable",
                    "This counterparty is not active or is blocked.",
                )),
                None => Some((404, "resource_missing", "No such counterparty.")),
            };
            if let Some((code, kind, message)) = decline {
                let body = error_json("invalid_request_error", kind, message, Some("counterparty"));
                Store::idem_finish(&mut tx, idem, code, &body).await?;
                tx.commit().await?;
                return Ok(Stored {
                    status: code,
                    body,
                    replayed: false,
                });
            }
        } else if self
            .destination_blocked(&mut tx, &client.id, &req.beneficiary)
            .await?
        {
            // The same destination is saved as a blocked or unapproved
            // counterparty: typing its details inline must not get around that.
            let body = error_json(
                "invalid_request_error",
                "counterparty_not_payable",
                "This destination is saved as a counterparty that is blocked or not yet approved.",
                Some("beneficiary"),
            );
            Store::idem_finish(&mut tx, idem, 409, &body).await?;
            tx.commit().await?;
            return Ok(Stored {
                status: 409,
                body,
                replayed: false,
            });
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
            Store::idem_finish(&mut tx, idem, 402, &body).await?;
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
            "INSERT INTO payments (id, client_id, rail, amount, currency, beneficiary, description, metadata, status, message_id, counterparty_id)
             VALUES ($1, $2, $3, $4, 'USD', $5, $6, $7, 'created', $8, $9)",
        )
        .bind(id.as_str())
        .bind(client.id.as_str())
        .bind(req.rail.as_str())
        .bind(req.amount)
        .bind(Json(&req.beneficiary))
        .bind(&req.description)
        .bind(&req.metadata)
        .bind(message_id_for(&id))
        .bind(&req.counterparty_id)
        .execute(&mut *tx)
        .await?;
        post_journal(&mut tx, &hold).await?;
        insert_event(&mut tx, &id, None, PaymentStatus::Created, "api", None).await?;
        let payment = load(&mut tx, &id, None, false).await?;
        let body = to_json(&payment)?;
        insert_outbox(&mut tx, Some(client.id.as_str()), "payment.created", &body).await?;
        Store::idem_finish(&mut tx, idem, 202, &body).await?;
        tx.commit().await?;
        Ok(Stored {
            status: 202,
            body,
            replayed: false,
        })
    }

    pub async fn payment(
        &self,
        client: Option<&AccountId>,
        id: &PaymentId,
        expand_events: bool,
    ) -> Result<Payment> {
        let mut tx = self.begin().await?;
        let mut p = load(&mut tx, id, client, false).await?;
        if expand_events {
            p = with_events(&mut tx, p).await?;
            if client.is_some() {
                redact_compliance_notes(&mut p);
            }
        }
        tx.commit().await?;
        Ok(p)
    }

    /// A page of a client's payments, newest first. `cursor` is
    /// `(Older, id)` for `starting_after=id` or `(Newer, id)` for
    /// `ending_before=id`; IDs are ULIDs, so they sort by creation time and a
    /// payment created while paging never shifts or repeats items.
    pub async fn list_payments(
        &self,
        client: &AccountId,
        limit: usize,
        cursor: Option<(Direction, &PaymentId)>,
        status: Option<PaymentStatus>,
    ) -> Result<List<Payment>> {
        let (dir, after) = match cursor {
            Some((d, id)) => (d, Some(id.as_str())),
            None => (Direction::Older, None),
        };
        let (cmp, order) = match dir {
            Direction::Older => ("<", "DESC"),
            Direction::Newer => (">", "ASC"),
        };
        let rows = sqlx::query(&format!(
            "SELECT {COLS} FROM payments
             WHERE client_id = $1 AND ($2::text IS NULL OR id {cmp} $2) AND ($3::text IS NULL OR status = $3)
             ORDER BY id {order} LIMIT $4"
        ))
        .bind(client.as_str())
        .bind(after)
        .bind(status.map(PaymentStatus::as_str))
        .bind(limit as i64 + 1)
        .fetch_all(self.pool())
        .await?;
        let data = rows
            .iter()
            .map(payment_from_row)
            .collect::<Result<Vec<_>>>()?;
        Ok(List::page(data, limit, dir))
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
            let mut p = with_events(&mut tx, payment_from_row(r)?).await?;
            p.approvals = Some(approvals(&mut tx, p.id.as_str()).await?);
            out.push(p);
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
        if let Some(v) = patch.if_version {
            if v != p.version {
                return Err(StoreError::PreconditionFailed { current: p.version });
            }
        }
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
        crate::ledger::post_journals(tx, &journals).await?;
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
                    version = version + 1,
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
            Some(after.client.as_str()),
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

    /// Cancel a payment that has not been handed to a rail yet. Canceling
    /// an already-canceled payment returns it unchanged (a retried cancel is
    /// not an error).
    pub async fn cancel(
        &self,
        client: &AccountId,
        id: &PaymentId,
        if_version: Option<i64>,
    ) -> Result<Payment> {
        let mut tx = self.begin().await?;
        let p = load(&mut tx, id, Some(client), true).await?;
        if p.status == PaymentStatus::Canceled {
            return Ok(p);
        }
        if !p.status.can_transition_to(PaymentStatus::Canceled) {
            return Err(StoreError::Transition(TransitionError {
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
                &Patch {
                    if_version,
                    ..Patch::default()
                },
            )
            .await?;
        tx.commit().await?;
        Ok(p)
    }

    /// A compliance reviewer decides a payment held for manual review.
    ///
    /// - **Block** needs one reviewer (blocking is the safe direction).
    /// - **Approve** needs `required_approvals(amount)` *different*
    ///   reviewers (dual control for large payments). Until then the payment
    ///   stays in review and the approval is recorded.
    /// - Repeating a decision that already took effect returns the payment
    ///   unchanged, so a retried review is not an error.
    pub async fn review(&self, id: &PaymentId, r: &Review<'_>) -> Result<Payment> {
        let Review {
            decision,
            reviewer,
            note,
            dual_control_threshold,
            approved_value_date,
            if_version,
        } = *r;
        let actor = format!("reviewer:{reviewer}");
        let mut tx = self.begin().await?;
        let p = load(&mut tx, id, None, true).await?;
        if let Some(v) = if_version {
            if v != p.version && !already_decided(&mut tx, &p, decision, reviewer).await? {
                return Err(StoreError::PreconditionFailed { current: p.version });
            }
        }
        let mut out = match (p.status, decision) {
            (PaymentStatus::ManualReview, ReviewDecision::Block) => {
                self.transition_in(
                    &mut tx,
                    id,
                    PaymentStatus::Blocked,
                    &actor,
                    note,
                    &Patch {
                        failure: Some((
                            "compliance_block".into(),
                            "Blocked after compliance review.".into(),
                        )),
                        ..Patch::default()
                    },
                )
                .await?
            }
            (PaymentStatus::ManualReview, ReviewDecision::Approve) => {
                let round = review_round(&mut tx, id.as_str()).await?;
                let (inserted, given) =
                    approve(&mut tx, id.as_str(), "approve", round, reviewer, note).await?;
                let required = if p.amount >= dual_control_threshold {
                    2
                } else {
                    1
                };
                if given.len() >= required {
                    let names: Vec<&str> = given.iter().map(|a| a.reviewer.as_str()).collect();
                    self.transition_in(
                        &mut tx,
                        id,
                        PaymentStatus::Approved,
                        &actor,
                        Some(&format!("approved by {}", names.join(", "))),
                        &Patch {
                            value_date: approved_value_date,
                            ..Patch::default()
                        },
                    )
                    .await?
                } else if !inserted {
                    // The same reviewer again: nothing changes, nothing is recorded.
                    p
                } else {
                    insert_event(
                        &mut tx,
                        id,
                        Some(p.status),
                        p.status,
                        &actor,
                        Some(&format!(
                            "approval {} of {required} recorded; a different reviewer must also approve",
                            given.len()
                        )),
                    )
                    .await?;
                    sqlx::query("UPDATE payments SET version = version + 1 WHERE id = $1")
                        .bind(id.as_str())
                        .execute(&mut *tx)
                        .await?;
                    load(&mut tx, id, None, false).await?
                }
            }
            _ if already_decided(&mut tx, &p, decision, reviewer).await? => p,
            (from, _) => {
                return Err(StoreError::Transition(TransitionError {
                    from,
                    to: match decision {
                        ReviewDecision::Approve => PaymentStatus::Approved,
                        ReviewDecision::Block => PaymentStatus::Blocked,
                    },
                }))
            }
        };
        out.approvals = Some(approvals(&mut tx, id.as_str()).await?);
        tx.commit().await?;
        Ok(out)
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

    /// Like [`Store::reschedule`], but only if the payment is still in one of
    /// `statuses` (a late reschedule must not delay a payment that has moved on).
    pub async fn reschedule_if(
        &self,
        id: &PaymentId,
        statuses: &[PaymentStatus],
        at: DateTime<Utc>,
    ) -> Result<()> {
        let names: Vec<&str> = statuses.iter().map(|s| s.as_str()).collect();
        sqlx::query("UPDATE payments SET next_attempt_at = $2 WHERE id = $1 AND status = ANY($3)")
            .bind(id.as_str())
            .bind(at)
            .bind(&names)
            .execute(self.pool())
            .await?;
        Ok(())
    }

    /// The current status, with the payment row locked for the rest of `tx`.
    pub async fn lock_status(&self, tx: &mut Tx<'_>, id: &PaymentId) -> Result<PaymentStatus> {
        Ok(load(tx, id, None, true).await?.status)
    }

    /// Whether this client has a counterparty at the same destination that
    /// is blocked, rejected or still under review. Used so that a blocked
    /// destination cannot be paid by typing its details inline.
    pub async fn destination_blocked(
        &self,
        tx: &mut Tx<'_>,
        client: &AccountId,
        beneficiary: &Beneficiary,
    ) -> Result<bool> {
        let key = crate::counterparties::address_key(beneficiary);
        Ok(sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM counterparties WHERE client_id = $1 AND address_key = $2
                            AND (blocked OR status <> 'active'))",
        )
        .bind(client.as_str())
        .bind(key)
        .fetch_one(&mut **tx)
        .await?)
    }

    /// Commit `approved -> submitting`, after re-checking, in the same
    /// transaction, that the client is not frozen and the destination is not
    /// blocked. Returns `Ok(None)` (and leaves the payment approved) if the
    /// client is frozen; moves it back to review if the destination was
    /// blocked after approval.
    pub async fn begin_submission(&self, id: &PaymentId) -> Result<Option<Payment>> {
        let mut tx = self.begin().await?;
        let p = load(&mut tx, id, None, true).await?;
        if p.status != PaymentStatus::Approved {
            return Ok(None);
        }
        let frozen: bool = sqlx::query_scalar("SELECT frozen FROM clients WHERE id = $1 FOR SHARE")
            .bind(p.client.as_str())
            .fetch_one(&mut *tx)
            .await?;
        if frozen {
            sqlx::query(
                "UPDATE payments SET next_attempt_at = now() + interval '60 seconds' WHERE id = $1",
            )
            .bind(id.as_str())
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            return Ok(None);
        }
        if self
            .destination_blocked(&mut tx, &p.client, &p.beneficiary)
            .await?
        {
            self.transition_in(
                &mut tx,
                id,
                PaymentStatus::ManualReview,
                "submitter",
                Some("the destination was blocked after this payment was approved"),
                &Patch::default(),
            )
            .await?;
            tx.commit().await?;
            return Ok(None);
        }
        let out = self
            .transition_in(
                &mut tx,
                id,
                PaymentStatus::Submitting,
                "submitter",
                None,
                &Patch::default(),
            )
            .await?;
        tx.commit().await?;
        Ok(Some(out))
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

impl Store {
    /// The beneficiary's bank returned a settled payment (an inbound pacs.004
    /// linked to our original message ID). Full returns only; a repeat
    /// delivery of the same return is a no-op. Returns the payment and
    /// whether this was a duplicate.
    ///
    /// The money goes back to the client's available balance even if the
    /// account is frozen: it is the client's own money coming back, not new
    /// money from a third party, and a frozen account cannot spend it.
    pub async fn payment_returned(
        &self,
        original_message_id: &str,
        return_imad: &str,
        amount: i64,
        reason: &str,
    ) -> Result<(Payment, bool)> {
        let mut tx = self.begin().await?;
        let id: Option<String> =
            sqlx::query_scalar("SELECT id FROM payments WHERE message_id = $1 FOR UPDATE")
                .bind(original_message_id)
                .fetch_optional(&mut *tx)
                .await?;
        let id = id
            .and_then(|i| PaymentId::parse(&i))
            .ok_or(StoreError::NotFound)?;
        let p = load(&mut tx, &id, None, true).await?;
        if p.return_reference.as_deref() == Some(return_imad) {
            return Ok((p, true));
        }
        // A pacs.004 comes from the Fed, so it can only return a wire.
        if p.rail != Rail::Fedwire {
            return Err(StoreError::Invalid(
                "a Fedwire return can only refer to a Fedwire payment".into(),
            ));
        }
        // A return proves the wire settled, even if we have not recorded that
        // yet (for example its acknowledgement was lost). Record the
        // settlement first, then the return, in this one transaction.
        let settle_path: &[PaymentStatus] = match p.status {
            PaymentStatus::Completed => &[],
            PaymentStatus::Submitted => &[PaymentStatus::Completed],
            PaymentStatus::Submitting | PaymentStatus::Unknown => {
                &[PaymentStatus::Submitted, PaymentStatus::Completed]
            }
            other => {
                return Err(StoreError::Invalid(format!(
                    "payment is {}; only a sent wire can be returned",
                    other.as_str()
                )))
            }
        };
        if amount != p.amount {
            return Err(StoreError::Invalid(format!(
                "return of {amount} does not match the payment's {} (partial returns are not supported)",
                p.amount
            )));
        }
        for step in settle_path {
            self.transition_in(
                &mut tx,
                &id,
                *step,
                "rail",
                Some("settlement confirmed by the arrival of its return"),
                &Patch::default(),
            )
            .await?;
        }
        sqlx::query("UPDATE payments SET return_ref = $2 WHERE id = $1")
            .bind(id.as_str())
            .bind(return_imad)
            .execute(&mut *tx)
            .await?;
        let out = self
            .transition_in(
                &mut tx,
                &id,
                PaymentStatus::Returned,
                "rail",
                Some(reason),
                &Patch {
                    failure: Some(("returned".into(), reason.into())),
                    ..Patch::default()
                },
            )
            .await?;
        tx.commit().await?;
        Ok((out, false))
    }
}

/// Clients see who moved their payment and when, but never the compliance
/// reasoning: telling a client that a beneficiary matched a sanctions list
/// would tip them off.
fn redact_compliance_notes(p: &mut Payment) {
    if let Some(events) = &mut p.events {
        for e in events.iter_mut() {
            if e.actor == "screening" || e.actor.starts_with("reviewer:") {
                e.note = None;
            }
            if e.actor.starts_with("reviewer:") {
                e.actor = "compliance".into();
            }
        }
    }
}

/// Whether `decision` by `reviewer` already took effect on this payment.
async fn already_decided(
    tx: &mut Tx<'_>,
    p: &Payment,
    decision: ReviewDecision,
    reviewer: &str,
) -> Result<bool> {
    Ok(match decision {
        ReviewDecision::Block => p.status == PaymentStatus::Blocked,
        ReviewDecision::Approve => {
            p.status != PaymentStatus::ManualReview
                && !matches!(
                    p.status,
                    PaymentStatus::Blocked | PaymentStatus::Canceled | PaymentStatus::Created
                )
                && approvals(tx, p.id.as_str())
                    .await?
                    .iter()
                    .any(|a| a.reviewer == reviewer)
        }
    })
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
