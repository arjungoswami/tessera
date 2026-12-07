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
use hmac::{Hmac, Mac};
use ledger_core::{PaymentStatus, Rail as RailKind};
use rails::calendar;
use rails::{Instruction, RailStatus, SubmitOutcome};
use rand::Rng;
use sha2::Sha256;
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
            st.sanctions.screen_name(p.beneficiary.name())
        {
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
            let current = st.store.payment(None, &p.id, false).await?.status;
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
            let current = st.store.payment(None, &p.id, false).await?.status;
            if current == PaymentStatus::Submitting {
                tolerate_race(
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
            } else {
                st.store
                    .reschedule(&p.id, Utc::now() + backoff(st, p.attempts), None)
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

        // 1. Durable intent, committed before anything leaves the building.
        let submitting = st
            .store
            .transition(
                &p.id,
                PaymentStatus::Submitting,
                "submitter",
                None,
                &Patch::default(),
            )
            .await;
        let Some(p) = tolerate_race(submitting)? else {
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
    for p in leased {
        let Some(rail) = st.rails.get(p.rail).cloned() else {
            continue;
        };
        let status = match rail.query(&p.message_id).await {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(payment = %p.id, error = %e, "status query failed; will retry");
                st.store
                    .reschedule(&p.id, Utc::now() + backoff(st, p.attempts), None)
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
                // only with the same message ID, which the rail dedupes.
                let ix = instruction(st, &p).await?;
                let outcome = rail.submit(&ix).await.unwrap_or(SubmitOutcome::Unknown);
                record(st, &p, outcome, p.rail.final_on_accept(), "recovery").await?;
            }
        }
    }
    Ok(n)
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
        match rail.query(&p.message_id).await {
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
            Ok(RailStatus::NotFound) => {
                let ix = instruction(st, &p).await?;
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
                        .reschedule(&p.id, Utc::now() + ChronoDuration::seconds(2), None)
                        .await?;
                }
            }
            Ok(RailStatus::Pending { .. }) | Err(_) => {
                st.store
                    .reschedule(&p.id, Utc::now() + ChronoDuration::seconds(2), None)
                    .await?
            }
        }
    }
    Ok(n)
}

// ----------------------------------------------------------------- webhooks

/// `Tessera-Signature: t=<unix>,v1=<hex hmac_sha256(secret, "<t>.<body>")>`
pub fn sign(secret: &str, timestamp: i64, body: &[u8]) -> Option<String> {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).ok()?;
    mac.update(timestamp.to_string().as_bytes());
    mac.update(b".");
    mac.update(body);
    Some(format!(
        "t={timestamp},v1={}",
        hex::encode(mac.finalize().into_bytes())
    ))
}

/// Deliver outbox events to client webhooks, at least once, with backoff.
pub async fn webhook_pass(st: &AppState, http: &reqwest::Client) -> WorkResult {
    let batch = st
        .store
        .lease_deliveries(st.workers.batch, Duration::from_secs(30))
        .await?;
    let n = batch.len();
    for d in batch {
        let (Some(url), Some(secret)) = (&d.webhook_url, &d.webhook_secret) else {
            // No endpoint: the event stays available through GET /v1/events.
            st.store.mark_delivered(d.outbox_id).await?;
            continue;
        };
        let body = serde_json::to_vec(&d.event).unwrap_or_default();
        let ts = Utc::now().timestamp();
        let result = http
            .post(url)
            .header("content-type", "application/json")
            .header(
                "tessera-signature",
                sign(secret, ts, &body).unwrap_or_default(),
            )
            .timeout(Duration::from_secs(5))
            .body(body)
            .send()
            .await;
        match result {
            Ok(r) if r.status().is_success() => st.store.mark_delivered(d.outbox_id).await?,
            Ok(r) => {
                st.store
                    .mark_delivery_failed(
                        d.outbox_id,
                        &format!("HTTP {}", r.status()),
                        Utc::now() + backoff(st, d.attempts),
                    )
                    .await?
            }
            Err(e) => {
                st.store
                    .mark_delivery_failed(
                        d.outbox_id,
                        &e.to_string(),
                        Utc::now() + backoff(st, d.attempts),
                    )
                    .await?
            }
        }
    }
    Ok(n)
}

// ------------------------------------------------------------------ loops

/// Run every worker pass in its own loop until `shutdown` flips.
pub fn spawn_all(
    st: AppState,
    shutdown: watch::Receiver<bool>,
) -> Vec<tokio::task::JoinHandle<()>> {
    let mut handles = Vec::new();
    macro_rules! worker {
        ($name:literal, $st:ident, $body:expr) => {{
            let $st = st.clone();
            let mut stop = shutdown.clone();
            let poll = st.workers.poll;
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
    let http = reqwest::Client::new();
    worker!("webhooks", s, webhook_pass(&s, &http));

    // Housekeeping on slower clocks.
    let s = st.clone();
    let mut stop = shutdown.clone();
    handles.push(tokio::spawn(async move {
        loop {
            match s.store.check_invariants().await {
                Ok(v) if v.is_empty() => {}
                Ok(v) => tracing::error!(violations = ?v, "INVARIANT VIOLATION"),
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
