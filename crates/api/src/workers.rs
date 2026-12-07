//! Background workers. Each `*_pass` function does one batch and returns how
//! many items it handled, so tests can step the system deterministically;
//! [`spawn_all`] runs them in loops for the real service.
//!
//! The submission path is the one to read carefully:
//!
//! 1. lease an `approved` payment;
//! 2. commit `submitting` **before** calling the rail;
//! 3. call the rail with the payment's deterministic message ID;
//! 4. record the outcome. A timeout or error is recorded as `unknown`.
//!
//! A crash anywhere leaves `submitting` or `unknown`. Recovery then *asks the
//! rail* about that message ID and only resends (with the same ID) if the rail
//! says it never saw it.

use crate::AppState;
use chrono::{Duration as ChronoDuration, Utc};
use ledger_core::{PaymentStatus, Rail as RailKind};
use rails::calendar;
use rails::{Instruction, Rail, RailStatus, SubmitOutcome};
use rand::Rng;
use std::time::Duration;
use store::model::Payment;
use store::payments::Patch;
use store::StoreError;
use tokio::sync::watch;

pub type WorkResult = Result<usize, StoreError>;

/// Treat "the payment already moved on" as success: another worker (or
/// recovery) resolved it first, and the state machine refused the stale move.
fn tolerate_race<T>(r: Result<T, StoreError>) -> Result<Option<T>, StoreError> {
    match r {
        Ok(v) => Ok(Some(v)),
        Err(StoreError::Transition(_)) => Ok(None),
        Err(e) => Err(e),
    }
}

fn backoff(st: &AppState, attempts: i32) -> ChronoDuration {
    let unit = st.workers.backoff_unit.as_millis() as i64;
    let base = 2i64.saturating_pow(attempts.clamp(0, 12) as u32).min(300) * unit;
    let jitter = rand::thread_rng().gen_range(0..=base / 2);
    ChronoDuration::milliseconds(base + jitter)
}

// ---------------------------------------------------------------- screening

/// `created -> screening -> approved | manual_review`, in one transaction.
pub async fn screening_pass(st: &AppState) -> WorkResult {
    let leased = st
        .store
        .lease(
            &[PaymentStatus::Created],
            st.workers.batch,
            st.workers.lease,
            Duration::ZERO,
        )
        .await?;
    let n = leased.len();
    for p in leased {
        let client = st.store.client(&p.client).await?;
        let mut reasons = Vec::new();
        if let screening::Decision::PotentialMatch { hits } =
            st.screen_name(p.beneficiary.name()).await
        {
            // No hits with a match decision means screening itself failed:
            // hold for a person rather than let the payment through.
            if hits.is_empty() {
                reasons.push("name screening could not complete; review manually".to_owned());
            }
            for h in hits {
                reasons.push(format!(
                    "beneficiary name potential match: {} [{}] score {:.2}",
                    h.listed_name, h.uid, h.score
                ));
            }
        }
        if let rails::Beneficiary::Wallet { address, .. } = &p.beneficiary {
            if !st.sanctions.screen_address(address).is_clear() {
                reasons.push(format!("wallet {address} is on the sanctions list"));
            }
        }
        if p.amount > client.review_threshold {
            reasons.push(format!(
                "amount {} exceeds review threshold {}",
                p.amount, client.review_threshold
            ));
        }

        let mut tx = st.store.begin().await?;
        let step = st
            .store
            .transition_in(
                &mut tx,
                &p.id,
                PaymentStatus::Screening,
                "screening",
                None,
                &Patch::default(),
            )
            .await;
        if tolerate_race(step)?.is_none() {
            continue;
        }
        if st
            .store
            .destination_blocked(&mut tx, &p.client, &p.beneficiary)
            .await?
        {
            reasons.push("the destination is saved as a blocked or unapproved counterparty".into());
        }
        if reasons.is_empty() {
            let patch = Patch {
                value_date: (p.rail == RailKind::Fedwire)
                    .then(|| calendar::value_date(Utc::now(), st.hours)),
                ..Patch::default()
            };
            st.store
                .transition_in(
                    &mut tx,
                    &p.id,
                    PaymentStatus::Approved,
                    "screening",
                    Some("clear"),
                    &patch,
                )
                .await?;
        } else {
            st.store
                .transition_in(
                    &mut tx,
                    &p.id,
                    PaymentStatus::ManualReview,
                    "screening",
                    Some(&reasons.join("; ")),
                    &Patch::default(),
                )
                .await?;
        }
        tx.commit().await?;
    }
    Ok(n)
}

// --------------------------------------------------------------- submission

async fn instruction(st: &AppState, p: &Payment) -> Result<Instruction, StoreError> {
    let client = st.store.client(&p.client).await?;
    Ok(Instruction {
        payment: p.id.clone(),
        message_id: p.message_id.clone(),
        amount: ledger_core::Money::new(p.amount, ledger_core::Currency::Usd),
        beneficiary: p.beneficiary.clone(),
        originator_name: client.name,
        value_date: p.value_date,
        remittance: p.description.clone(),
    })
}

fn split_reason(reason: &str) -> (String, String) {
    match reason.split_once(": ") {
        Some((code, msg)) if code.len() <= 8 && !code.contains(' ') => (code.into(), msg.into()),
        _ => ("rail_rejected".into(), reason.into()),
    }
}

/// Record what the rail told us. `is_final` says whether an acceptance is
/// already final settlement (Fedwire acceptance, or a confirmed chain tx).
async fn record(
    st: &AppState,
    p: &Payment,
    outcome: SubmitOutcome,
    is_final: bool,
    actor: &str,
) -> Result<(), StoreError> {
    match outcome {
        SubmitOutcome::Accepted { rail_ref } => {
            let mut tx = st.store.begin().await?;
            let current = st.store.lock_status(&mut tx, &p.id).await?;
            let patch = Patch {
                rail_ref: Some(rail_ref),
                ..Patch::default()
            };
            let mut did = false;
            if matches!(current, PaymentStatus::Submitting | PaymentStatus::Unknown) {
                let r = st
                    .store
                    .transition_in(
                        &mut tx,
                        &p.id,
                        PaymentStatus::Submitted,
                        actor,
                        None,
                        &patch,
                    )
                    .await;
                did |= tolerate_race(r)?.is_some();
            }
            if is_final
                && matches!(
                    current,
                    PaymentStatus::Submitting | PaymentStatus::Unknown | PaymentStatus::Submitted
                )
            {
                let r = st
                    .store
                    .transition_in(
                        &mut tx,
                        &p.id,
                        PaymentStatus::Completed,
                        actor,
                        None,
                        &patch,
                    )
                    .await;
                did |= tolerate_race(r)?.is_some();
            }
            if did {
                tx.commit().await?;
            }
        }
        SubmitOutcome::Rejected { reason } => {
            let patch = Patch {
                failure: Some(split_reason(&reason)),
                ..Patch::default()
            };
            tolerate_race(
                st.store
                    .transition(&p.id, PaymentStatus::Rejected, actor, Some(&reason), &patch)
                    .await,
            )?;
        }
        SubmitOutcome::Unknown => {
            // From `submitting` this records `unknown`; if the payment is
            // already `unknown`, it only waits before asking again. A payment
            // that has moved on is left alone.
            let moved = tolerate_race(
                st.store
                    .transition(
                        &p.id,
                        PaymentStatus::Unknown,
                        actor,
                        Some("no definitive answer from the rail; will query"),
                        &Patch {
                            next_attempt_at: Some(Utc::now() + backoff(st, 0)),
                            ..Patch::default()
                        },
                    )
                    .await,
            )?;
            if moved.is_none() {
                st.store
                    .reschedule_if(
                        &p.id,
                        &[PaymentStatus::Unknown],
                        Utc::now() + backoff(st, p.attempts),
                    )
                    .await?;
            }
        }
    }
    Ok(())
}

/// `approved -> submitting -> (send) -> submitted/completed | rejected | unknown`.
pub async fn submission_pass(st: &AppState) -> WorkResult {
    let leased = st
        .store
        .lease(
            &[PaymentStatus::Approved],
            st.workers.batch,
            st.workers.lease,
            Duration::ZERO,
        )
        .await?;
    let n = leased.len();
    for p in leased {
        let Some(rail) = st.rails.get(p.rail).cloned() else {
            st.store
                .reschedule(&p.id, Utc::now() + ChronoDuration::seconds(60), None)
                .await?;
            continue;
        };

        // Fedwire: respect operating hours. A wire that missed its window
        // gets the next business day as its value date and waits.
        if p.rail == RailKind::Fedwire {
            let now = Utc::now();
            let fresh = calendar::value_date(now, st.hours);
            let vd = p.value_date.filter(|d| *d >= fresh).unwrap_or(fresh);
            if !calendar::can_send(now, vd, st.hours) {
                let at = calendar::window_opens(vd)
                    .filter(|t| *t > now)
                    .unwrap_or(now + ChronoDuration::minutes(5));
                st.store.reschedule(&p.id, at, Some(vd)).await?;
                continue;
            }
            if Some(vd) != p.value_date {
                st.store.reschedule(&p.id, now, Some(vd)).await?;
            }
        }

        // 1. Record the intent to send before anything is sent. In the same
        //    transaction, re-check that the client is not frozen and the
        //    destination has not been blocked since the payment was approved.
        let Some(p) = tolerate_race(st.store.begin_submission(&p.id).await)?.flatten() else {
            continue;
        };

        // 2. Send.
        let ix = instruction(st, &p).await?;
        let outcome = rail.submit(&ix).await.unwrap_or(SubmitOutcome::Unknown);

        // Test hook: die here, after sending and before recording.
        if let Some(chaos) = &st.chaos {
            if rand::thread_rng().gen_bool(chaos.crash_after_send.clamp(0.0, 1.0)) {
                continue;
            }
        }

        // 3. Record.
        record(st, &p, outcome, p.rail.final_on_accept(), "submitter").await?;
    }
    Ok(n)
}

// ----------------------------------------------------------------- recovery

/// Resolve payments in `submitting` (crashed submitter) or `unknown`
/// (timeout) by asking the rail. Never resends blind.
pub async fn recovery_pass(st: &AppState) -> WorkResult {
    let leased = st
        .store
        .lease(
            &[PaymentStatus::Submitting, PaymentStatus::Unknown],
            st.workers.batch,
            st.workers.lease,
            st.workers.recovery_grace,
        )
        .await?;
    let n = leased.len();
    let in_doubt = [PaymentStatus::Submitting, PaymentStatus::Unknown];
    for p in leased {
        let Some(rail) = st.rails.get(p.rail).cloned() else {
            continue;
        };
        let mut ix = instruction(st, &p).await?;
        let status = match rail.query_for(&ix).await {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(payment = %p.id, error = %e, "status query failed; will retry");
                st.store
                    .reschedule_if(&p.id, &in_doubt, Utc::now() + backoff(st, p.attempts))
                    .await?;
                continue;
            }
        };
        match status {
            RailStatus::Settled { rail_ref } => {
                record(
                    st,
                    &p,
                    SubmitOutcome::Accepted { rail_ref },
                    true,
                    "recovery",
                )
                .await?
            }
            RailStatus::Pending { rail_ref } => {
                record(
                    st,
                    &p,
                    SubmitOutcome::Accepted { rail_ref },
                    false,
                    "recovery",
                )
                .await?
            }
            RailStatus::Rejected { reason } => {
                record(
                    st,
                    &p,
                    SubmitOutcome::Rejected { reason },
                    false,
                    "recovery",
                )
                .await?
            }
            RailStatus::NotFound => {
                // The rail never received it: only now is sending safe, and
                // only with the same message ID, which the rail dedupes. The
                // same rules as a first send apply: not while the client is
                // frozen or the destination blocked, and a wire only inside
                // Fedwire's hours.
                if !may_resend(st, &p).await? {
                    st.store
                        .reschedule_if(&p.id, &in_doubt, Utc::now() + ChronoDuration::seconds(60))
                        .await?;
                    continue;
                }
                if p.rail == RailKind::Fedwire {
                    let now = Utc::now();
                    let fresh = calendar::value_date(now, st.hours);
                    let vd = p.value_date.filter(|d| *d >= fresh).unwrap_or(fresh);
                    if !calendar::can_send(now, vd, st.hours) {
                        let at = calendar::window_opens(vd)
                            .filter(|t| *t > now)
                            .unwrap_or(now + ChronoDuration::minutes(5));
                        st.store.reschedule_if(&p.id, &in_doubt, at).await?;
                        continue;
                    }
                    ix.value_date = Some(vd);
                }
                let outcome = rail.submit(&ix).await.unwrap_or(SubmitOutcome::Unknown);
                record(st, &p, outcome, p.rail.final_on_accept(), "recovery").await?;
            }
        }
    }
    Ok(n)
}

/// Whether a payment that the rail never received may be sent again now:
/// the same compliance checks as a first send.
async fn may_resend(st: &AppState, p: &store::model::Payment) -> Result<bool, StoreError> {
    if st.store.client(&p.client).await?.frozen {
        return Ok(false);
    }
    let mut tx = st.store.begin().await?;
    let blocked = st
        .store
        .destination_blocked(&mut tx, &p.client, &p.beneficiary)
        .await?;
    tx.commit().await?;
    Ok(!blocked)
}

/// `submitted -> completed` once the rail says the payment is final (USDC:
/// enough confirmations). A dropped transaction (reorg) is resent with the
/// same message ID; the vault contract refuses to pay an ID twice.
pub async fn finality_pass(st: &AppState) -> WorkResult {
    let leased = st
        .store
        .lease(
            &[PaymentStatus::Submitted],
            st.workers.batch,
            st.workers.lease,
            Duration::ZERO,
        )
        .await?;
    let n = leased.len();
    for p in leased {
        let Some(rail) = st.rails.get(p.rail).cloned() else {
            continue;
        };
        let ix = instruction(st, &p).await?;
        match rail.query_for(&ix).await {
            Ok(RailStatus::Settled { rail_ref }) => {
                record(
                    st,
                    &p,
                    SubmitOutcome::Accepted { rail_ref },
                    true,
                    "finality",
                )
                .await?
            }
            Ok(RailStatus::Rejected { reason }) => {
                record(
                    st,
                    &p,
                    SubmitOutcome::Rejected { reason },
                    false,
                    "finality",
                )
                .await?
            }
            Ok(RailStatus::NotFound) if !may_resend(st, &p).await? => {
                // Dropped from the chain, and the client has since been
                // frozen or the destination blocked: do not send it again.
                // It waits (the money stays in flight) for a person to act.
                tracing::warn!(payment = %p.id, "dropped payout not resent: client frozen or destination blocked");
                st.store
                    .reschedule_if(
                        &p.id,
                        &[PaymentStatus::Submitted],
                        Utc::now() + ChronoDuration::seconds(60),
                    )
                    .await?;
            }
            Ok(RailStatus::NotFound) => {
                if let Ok(SubmitOutcome::Rejected { reason }) = rail.submit(&ix).await {
                    record(
                        st,
                        &p,
                        SubmitOutcome::Rejected { reason },
                        false,
                        "finality",
                    )
                    .await?;
                } else {
                    st.store
                        .reschedule_if(
                            &p.id,
                            &[PaymentStatus::Submitted],
                            Utc::now() + ChronoDuration::seconds(2),
                        )
                        .await?;
                }
            }
            Ok(RailStatus::Pending { .. }) => {
                st.store
                    .reschedule_if(
                        &p.id,
                        &[PaymentStatus::Submitted],
                        Utc::now() + ChronoDuration::seconds(2),
                    )
                    .await?
            }
            Err(e) => {
                tracing::warn!(payment = %p.id, error = %e, "finality check failed; will retry");
                st.store
                    .reschedule_if(
                        &p.id,
                        &[PaymentStatus::Submitted],
                        Utc::now() + backoff(st, p.attempts.min(8)),
                    )
                    .await?
            }
        }
    }
    Ok(n)
}

// ----------------------------------------------------------------- webhooks

/// Webhook attempts before an event is parked (still readable via /v1/events).
const MAX_WEBHOOK_ATTEMPTS: i32 = 15;
/// Deliveries in flight at once, so one slow endpoint cannot hold up the rest.
const WEBHOOK_CONCURRENCY: usize = 8;

/// The HTTP client for webhooks: short connect timeout, no redirects (a
/// redirect could point at an internal address).
pub fn webhook_client() -> reqwest::Client {
    webhook_client_builder().build().unwrap_or_default()
}

fn webhook_client_builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(3))
        .timeout(Duration::from_secs(10))
}

/// Deliver outbox events to client webhooks, at least once, with backoff,
/// signed per Standard Webhooks (see [`crate::webhooks`]).
pub async fn webhook_pass(st: &AppState, http: &reqwest::Client) -> WorkResult {
    use futures::stream::{self, StreamExt};
    let batch = st
        .store
        .lease_deliveries(st.workers.batch, Duration::from_secs(120))
        .await?;
    let n = batch.len();
    let results: Vec<Result<(), StoreError>> = stream::iter(batch)
        .map(|d| deliver(st, http, d))
        .buffer_unordered(WEBHOOK_CONCURRENCY)
        .collect()
        .await;
    for r in results {
        r?;
    }
    Ok(n)
}

async fn deliver(
    st: &AppState,
    http: &reqwest::Client,
    d: store::outbox::PendingDelivery,
) -> Result<(), StoreError> {
    let (Some(url), Some(secret)) = (&d.webhook_url, &d.webhook_secret) else {
        // No endpoint: the event stays available through GET /v1/events.
        return st.store.mark_delivered(d.outbox_id).await;
    };
    let fail = |error: String| async move {
        if d.attempts >= MAX_WEBHOOK_ATTEMPTS {
            st.store.mark_delivery_dead(d.outbox_id, &error).await
        } else {
            st.store
                .mark_delivery_failed(d.outbox_id, &error, Utc::now() + backoff(st, d.attempts))
                .await
        }
    };
    // Check again at delivery time: a DNS name can be repointed after it
    // was registered.
    let pinned_client =
        match crate::netguard::resolve_webhook(url, st.controls.allow_private_webhooks).await {
            Err(e) => return fail(e).await,
            // Connect only to the addresses that were just checked.
            Ok(Some(p)) => match webhook_client_builder()
                .resolve_to_addrs(&p.host, &p.addrs)
                .build()
            {
                Ok(c) => Some(c),
                Err(e) => return fail(e.to_string()).await,
            },
            Ok(None) => None,
        };
    let http = pinned_client.as_ref().unwrap_or(http);
    let body = serde_json::to_vec(&d.event).unwrap_or_default();
    let ts = Utc::now().timestamp();
    let Some(signature) = crate::webhooks::sign(secret, &d.event.id, ts, &body) else {
        return fail("the webhook secret is not valid".into()).await;
    };
    let result = http
        .post(url)
        .header("content-type", "application/json")
        .header("webhook-id", &d.event.id)
        .header("webhook-timestamp", ts.to_string())
        .header("webhook-signature", signature)
        .body(body)
        .send()
        .await;
    match result {
        Ok(r) if r.status().is_success() => st.store.mark_delivered(d.outbox_id).await,
        Ok(r) => fail(format!("HTTP {}", r.status())).await,
        Err(e) => fail(e.to_string()).await,
    }
}

/// What the other bank is told when we return a wire. The real reason stays
/// internal, so a sanctioned sender is not tipped off.
const RETURN_NOTE: &str = "Funds returned by the beneficiary bank.";

// ------------------------------------------------------------------ returns

/// Send inbound wires marked for return back to the originating bank
/// (pacs.004). Ask before sending: a return already received by the Fed is
/// completed from its status, never sent twice.
pub async fn returns_pass(st: &AppState) -> WorkResult {
    let Some(fed) = st.rails.fedwire_http.clone() else {
        return Ok(0);
    };
    let batch = st
        .store
        .lease_returns(st.workers.batch, st.workers.lease)
        .await?;
    let n = batch.len();
    for r in batch {
        let status = match fed.query(&r.return_message_id).await {
            Ok(s) => s,
            Err(_) => {
                st.store
                    .reschedule_return(&r.id, Utc::now() + backoff(st, r.attempts))
                    .await?;
                continue;
            }
        };
        let outcome = match status {
            RailStatus::Settled { rail_ref } => SubmitOutcome::Accepted { rail_ref },
            // Received but not final yet: wait, and book nothing.
            RailStatus::Pending { .. } => SubmitOutcome::Unknown,
            RailStatus::Rejected { reason } => SubmitOutcome::Rejected { reason },
            RailStatus::NotFound => fed
                .send_return(&r.return_message_id, &r.imad, r.amount, RETURN_NOTE)
                .await
                .unwrap_or(SubmitOutcome::Unknown),
        };
        match outcome {
            SubmitOutcome::Accepted { rail_ref } => {
                st.store.complete_return(&r.id, &rail_ref).await?;
            }
            SubmitOutcome::Rejected { reason } => {
                st.store.abort_return(&r.id, &reason).await?;
            }
            SubmitOutcome::Unknown => {
                st.store
                    .reschedule_return(&r.id, Utc::now() + backoff(st, r.attempts))
                    .await?;
            }
        }
    }
    Ok(n)
}

// ----------------------------------------------------------------- deposits

pub const DEPOSIT_CURSOR: &str = "base_usdc_deposits";
/// Most blocks scanned per pass; the adapter splits each pass into ranges
/// the RPC provider accepts.
const DEPOSIT_SCAN_SPAN: u64 = 500;
/// Blocks behind the cursor that are read again on every pass, in case the
/// provider's log index lagged the first time. Deposits are deduplicated, so
/// re-reading is harmless.
const DEPOSIT_RESCAN: u64 = 20;

/// Credit USDC deposits to client deposit addresses once they are final
/// (deep enough, or past the chain's safe block if configured). The cursor
/// advance and the credits commit in one transaction.
pub async fn deposit_pass(st: &AppState, start_block: Option<u64>) -> WorkResult {
    let Some(chain) = st.rails.base_vault.clone() else {
        return Ok(0);
    };
    let final_block = match chain.final_block().await {
        Ok(Some(b)) => b,
        Ok(None) => return Ok(0),
        Err(e) => {
            tracing::warn!(error = %e, "deposit scan: chain unavailable");
            return Ok(0);
        }
    };
    let watched: std::collections::BTreeSet<String> = st
        .store
        .watched_deposit_addresses()
        .await?
        .into_iter()
        .collect();
    let cursor = st
        .store
        .seed_chain_cursor(DEPOSIT_CURSOR, start_block.unwrap_or(final_block))
        .await?;
    if cursor > final_block {
        return Ok(0);
    }
    let to = final_block.min(cursor + DEPOSIT_SCAN_SPAN - 1);
    let from = cursor.saturating_sub(DEPOSIT_RESCAN);
    let transfers = match chain.scan_deposits(from, to, &watched).await {
        Ok(t) => t,
        Err(e) => {
            tracing::warn!(error = %e, from, to, "deposit scan failed; will retry");
            return Ok(0);
        }
    };
    let deposits: Vec<_> = transfers
        .into_iter()
        .map(|t| {
            let screen = (!st.sanctions.screen_address(&t.from).is_clear())
                .then(|| format!("source wallet {} is on the sanctions list", t.from));
            (
                store::inbound::UsdcDeposit {
                    tx_hash: t.tx_hash,
                    ordinal: t.ordinal,
                    block: t.block,
                    from: t.from,
                    to: t.to,
                    units: t.units,
                },
                screen,
            )
        })
        .collect();
    match st
        .store
        .record_usdc_deposits(DEPOSIT_CURSOR, cursor, to + 1, &deposits)
        .await
    {
        Ok(credited) => Ok(credited.len()),
        // Another scanner got there first; the next pass continues from its cursor.
        Err(StoreError::Invalid(m)) if m.contains("cursor moved") => Ok(0),
        Err(e) => Err(e),
    }
}

// ------------------------------------------------------------------ loops

/// Run every worker pass in its own loop until `shutdown` flips.
pub fn spawn_all(
    st: AppState,
    shutdown: watch::Receiver<bool>,
) -> Vec<tokio::task::JoinHandle<()>> {
    let mut handles = Vec::new();
    // Chain polling is paced separately: blocks come every couple of
    // seconds, and RPC providers limit request rates.
    let chain_poll = Duration::from_millis(
        std::env::var("BASE_POLL_MS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(2_000),
    );
    macro_rules! worker {
        ($name:literal, $st:ident, $body:expr) => {
            worker!($name, $st, $body, st.workers.poll)
        };
        ($name:literal, $st:ident, $body:expr, $poll:expr) => {{
            let $st = st.clone();
            let mut stop = shutdown.clone();
            let poll = $poll;
            handles.push(tokio::spawn(async move {
                loop {
                    let r: WorkResult = $body.await;
                    match r {
                        Ok(0) => {}
                        Ok(n) => tracing::debug!(worker = $name, n, "pass"),
                        Err(e) => tracing::error!(worker = $name, error = %e, "pass failed"),
                    }
                    tokio::select! {
                        _ = tokio::time::sleep(poll) => {}
                        _ = stop.changed() => break,
                    }
                }
            }));
        }};
    }
    worker!("screening", s, screening_pass(&s));
    worker!("submission", s, submission_pass(&s));
    worker!("recovery", s, recovery_pass(&s));
    worker!("finality", s, finality_pass(&s));
    worker!("returns", s, returns_pass(&s));
    let deposit_start = st.deposit_start_block;
    worker!(
        "deposits",
        s,
        deposit_pass(&s, deposit_start),
        chain_poll.max(st.workers.poll)
    );
    let http = webhook_client();
    worker!("webhooks", s, webhook_pass(&s, &http));

    // Housekeeping on slower clocks.
    let s = st.clone();
    let mut stop = shutdown.clone();
    handles.push(tokio::spawn(async move {
        loop {
            match s.store.check_invariants().await {
                Ok(v) => {
                    s.metrics
                        .invariant_violations
                        .store(v.len() as u64, std::sync::atomic::Ordering::Relaxed);
                    if !v.is_empty() {
                        tracing::error!(violations = ?v, "INVARIANT VIOLATION");
                    }
                }
                Err(e) => tracing::error!(error = %e, "invariant check failed"),
            }
            if let Err(e) = s.store.expire_idempotency_keys(24).await {
                tracing::warn!(error = %e, "idempotency cleanup failed");
            }
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(30)) => {}
                _ = stop.changed() => break,
            }
        }
    }));
    handles
}
