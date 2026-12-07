//! Reconciliation: does our ledger agree with the outside world?
//!
//! - **Fedwire.** Every debit on the Fed statement must be one of our wires
//!   (or a return we sent) with the same message ID and amount, and every
//!   settled wire must be on the statement. Every credit must be an inbound
//!   wire we recorded, or the return of one of our wires. Our reserve account
//!   must equal the statement's credits minus its debits.
//! - **USDC.** The vault's token balance must equal our treasury account, the
//!   vault's lifetime payouts must equal our settled USDC payouts, and the
//!   USDC sitting at client deposit addresses must equal what we credited.
//! - **Operator key.** The operator account must have no code attached. If it
//!   does (for example an EIP-7702 delegation), someone with the key changed
//!   what the account does, and the vault should be paused.
//!
//! Things that are merely in progress are reported as *timing items*, not
//! breaks: a wire the Fed settled while we are still confirming it, a return
//! still being sent, a statement line from the last minute, or a deposit
//! that is not yet final. Anything else is a break and needs a person.
//!
//! The ledger is read before the outside statement, so a payment that
//! completes during the check can only show up as a timing item.

use crate::AppState;
use chrono::{DateTime, Utc};
use ledger_core::posting::usd_to_usdc;
use ledger_core::{accounts, Currency, Money};
use serde::Serialize;
use sqlx::Row;
use std::collections::{BTreeMap, BTreeSet};
use store::StoreError;

/// Statement lines younger than this are not yet expected in the ledger.
const RECENT_SECS: i64 = 60;

#[derive(Debug, Default, Serialize)]
pub struct Report {
    pub healthy: bool,
    pub breaks: Vec<String>,
    pub timing_items: Vec<String>,
    /// Checks that could not run (for example the chain RPC was rate
    /// limited). Not a mismatch, but the report is incomplete.
    pub unavailable: Vec<String>,
    pub fedwire: Option<FedwireSummary>,
    pub usdc: Option<UsdcSummary>,
}

#[derive(Debug, Default, Serialize)]
pub struct FedwireSummary {
    pub statement_debits: i64,
    pub statement_credits: i64,
    pub ledger_reserves: i64,
    pub matched_debits: usize,
    pub matched_credits: usize,
}

#[derive(Debug, Default, Serialize)]
pub struct UsdcSummary {
    pub vault_balance_units: String,
    pub vault_total_paid_units: String,
    /// The vault's payout counter when this ledger started (see `vault_baselines`).
    pub vault_baseline_paid_units: String,
    pub ledger_treasury_units: i64,
    pub ledger_completed_units: i64,
    pub ledger_deposit_units: i64,
    pub deposit_addresses_units: String,
    pub operator_has_code: bool,
}

pub async fn run(st: &AppState) -> Result<Report, StoreError> {
    let mut r = Report::default();
    if st.rails.fedwire_http.is_some() {
        fedwire(st, &mut r).await?;
    }
    if st.rails.base_vault.is_some() {
        usdc(st, &mut r).await?;
    }
    r.healthy = r.breaks.is_empty();
    Ok(r)
}

struct Line {
    amount: i64,
    at: Option<DateTime<Utc>>,
}

fn recent(line: &Line) -> bool {
    line.at
        .is_some_and(|t| (Utc::now() - t).num_seconds() < RECENT_SECS)
}

async fn fedwire(st: &AppState, r: &mut Report) -> Result<(), StoreError> {
    // 1. Our side first, from one snapshot.
    let mut tx = st.store.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .execute(&mut *tx)
        .await?;
    let rows = sqlx::query(
        "SELECT id, message_id, amount, status, return_ref FROM payments WHERE rail = 'fedwire'",
    )
    .fetch_all(&mut *tx)
    .await?;
    let inbound = sqlx::query(
        "SELECT id, rail_message_id, amount, status, return_message_id FROM inbound_transfers WHERE rail = 'fedwire'",
    )
    .fetch_all(&mut *tx)
    .await?;
    let reserves: i64 = sqlx::query_scalar::<_, Option<i64>>(
        "SELECT amount FROM balances WHERE account_id = $1 AND bucket = 'available' AND currency = 'USD'",
    )
    .bind(accounts::fed_master().as_str())
    .fetch_optional(&mut *tx)
    .await?
    .flatten()
    .unwrap_or(0);
    tx.commit().await?;

    let mut ours: BTreeMap<String, (String, i64, String)> = BTreeMap::new();
    let mut payment_returns: BTreeMap<String, (String, i64)> = BTreeMap::new();
    for row in &rows {
        let id: String = row.try_get("id")?;
        let amount: i64 = row.try_get("amount")?;
        if let Some(rr) = row.try_get::<Option<String>, _>("return_ref")? {
            payment_returns.insert(rr, (id.clone(), amount));
        }
        ours.insert(
            row.try_get("message_id")?,
            (id, amount, row.try_get("status")?),
        );
    }
    let mut ours_in: BTreeMap<String, i64> = BTreeMap::new();
    let mut inbound_returns: BTreeMap<String, (String, i64, String)> = BTreeMap::new();
    for row in &inbound {
        let id: String = row.try_get("id")?;
        let amount: i64 = row.try_get("amount")?;
        let status: String = row.try_get("status")?;
        if let Some(rm) = row.try_get::<Option<String>, _>("return_message_id")? {
            inbound_returns.insert(rm, (id.clone(), amount, status));
        }
        ours_in.insert(row.try_get("rail_message_id")?, amount);
    }

    // 2. Then the Fed's statement.
    let stmt = match &st.rails.fedwire_http {
        Some(fed) => match fed.statement().await {
            Ok(s) => s,
            Err(e) => {
                r.unavailable
                    .push(format!("could not fetch the Fed statement: {e}"));
                return Ok(());
            }
        },
        None => return Ok(()),
    };
    let mut debits: BTreeMap<String, Line> = BTreeMap::new();
    let mut credits: BTreeMap<String, Line> = BTreeMap::new();
    for l in stmt["lines"].as_array().cloned().unwrap_or_default() {
        let id = l["message_id"].as_str().unwrap_or_default().to_owned();
        let amount = l["amount"].as_i64().unwrap_or_default();
        let at = l["at"]
            .as_str()
            .and_then(|s| s.parse::<DateTime<Utc>>().ok());
        let target = match l["direction"].as_str() {
            Some("debit") => &mut debits,
            Some("credit") => &mut credits,
            _ => {
                r.breaks.push(format!("unreadable statement line: {l}"));
                continue;
            }
        };
        let e = target.entry(id).or_insert(Line { amount: 0, at });
        e.amount += amount;
    }

    let mut summary = FedwireSummary::default();
    // Money that has moved at the Fed but not yet in our ledger (or the
    // reverse), because something is still in progress.
    let mut timing = 0i64;
    for (msg, line) in &debits {
        let amount = line.amount;
        if let Some((id, a, status)) = inbound_returns.get(msg) {
            match status.as_str() {
                "returned" if *a == amount => summary.matched_debits += 1,
                "returning" if *a == amount => {
                    timing += amount;
                    r.timing_items.push(format!(
                        "the return of {id} has settled at the Fed and is being recorded"
                    ));
                }
                _ => r.breaks.push(format!(
                    "return {msg} for {amount}: our ledger has {a} in status {status}"
                )),
            }
            continue;
        }
        match ours.get(msg) {
            Some((_, a, status))
                if (status == "completed" || status == "returned") && *a == amount =>
            {
                summary.matched_debits += 1
            }
            Some((id, a, status))
                if *a == amount
                    && matches!(status.as_str(), "submitting" | "unknown" | "submitted") =>
            {
                timing += amount;
                r.timing_items.push(format!(
                    "{id} has settled at the Fed and is still being confirmed ({status})"
                ))
            }
            Some((id, a, status)) => r.breaks.push(format!(
                "{id}: the Fed paid {amount} for {msg}, but our ledger has {a} in status {status}"
            )),
            None if recent(line) => {
                timing += amount;
                r.timing_items.push(format!(
                    "Fed debit {msg} from the last minute is not matched yet"
                ))
            }
            None => r.breaks.push(format!(
                "Fed debit {msg} for {amount} matches nothing in our ledger"
            )),
        }
    }
    for (msg, (id, amount, status)) in &ours {
        if (status == "completed" || status == "returned") && !debits.contains_key(msg) {
            r.breaks.push(format!(
                "{id} is {status} for {amount} but is not on the Fed statement"
            ));
        }
    }
    for (msg, (id, amount, status)) in &inbound_returns {
        if status == "returned" && !debits.contains_key(msg) {
            r.breaks.push(format!(
                "the return of {id} for {amount} is not on the Fed statement"
            ));
        }
    }

    for (imad, line) in &credits {
        let amount = line.amount;
        if let Some((id, a)) = payment_returns.get(imad) {
            if *a == amount {
                summary.matched_credits += 1;
            } else {
                r.breaks.push(format!(
                    "return {imad} of {id}: the Fed credited {amount}, the payment was {a}"
                ));
            }
            continue;
        }
        match ours_in.get(imad) {
            Some(a) if *a == amount => summary.matched_credits += 1,
            Some(a) => r.breaks.push(format!("incoming wire {imad}: the Fed credited {amount}, we recorded {a}")),
            None if recent(line) => {
                timing -= amount;
                r.timing_items.push(format!("Fed credit {imad} from the last minute is not recorded yet"))
            }
            None => r.breaks.push(format!(
                "the Fed credited {amount} under {imad} but we recorded nothing (was the message delivered?)"
            )),
        }
    }
    for (imad, amount) in &ours_in {
        if !credits.contains_key(imad) {
            r.breaks.push(format!(
                "incoming wire {imad} for {amount} is not on the Fed statement"
            ));
        }
    }
    for (imad, (id, amount)) in &payment_returns {
        if !credits.contains_key(imad) {
            r.breaks.push(format!(
                "return {imad} of {id} for {amount} is not on the Fed statement"
            ));
        }
    }

    summary.statement_debits = debits.values().map(|l| l.amount).sum();
    summary.statement_credits = credits.values().map(|l| l.amount).sum();
    summary.ledger_reserves = reserves;
    let expected = summary.statement_credits - summary.statement_debits;
    if summary.ledger_reserves - timing != expected {
        r.breaks.push(format!(
            "reserves: our ledger shows {} ({timing} still in progress), the Fed statement nets to {expected}",
            summary.ledger_reserves
        ));
    }
    r.fedwire = Some(summary);
    Ok(())
}

async fn usdc(st: &AppState, r: &mut Report) -> Result<(), StoreError> {
    let Some(chain) = st.rails.base_vault.clone() else {
        return Ok(());
    };
    // Our side first, in one statement so all four figures come from the
    // same snapshot (a payout finishing between two reads would otherwise
    // look like a break).
    let row = sqlx::query(
        "SELECT
           COALESCE((SELECT amount FROM balances
                     WHERE account_id = $1 AND bucket = 'available' AND currency = 'USDC'), 0)::bigint
             AS treasury,
           (SELECT COALESCE(SUM(amount), 0) FROM payments
             WHERE rail = 'base_usdc' AND status IN ('completed', 'returned'))::bigint AS paid,
           (SELECT COALESCE(SUM(amount), 0) FROM payments
             WHERE rail = 'base_usdc' AND status IN ('submitted', 'submitting', 'unknown'))::bigint
             AS in_flight,
           COALESCE((SELECT amount FROM balances
                     WHERE account_id = $2 AND bucket = 'available' AND currency = 'USDC'), 0)::bigint
             AS deposits",
    )
    .bind(accounts::usdc_treasury().as_str())
    .bind(accounts::usdc_deposits().as_str())
    .fetch_one(st.store.pool())
    .await?;
    let treasury: i64 = row.try_get("treasury")?;
    let paid_cents: i64 = row.try_get("paid")?;
    let in_flight_cents: i64 = row.try_get("in_flight")?;
    let ledger_deposits: i64 = row.try_get("deposits")?;
    let watched: BTreeSet<String> = st
        .store
        .watched_deposit_addresses()
        .await?
        .into_iter()
        .collect();
    let cursor = st
        .store
        .chain_cursor(crate::workers::DEPOSIT_CURSOR)
        .await?;

    // Then the chain.
    let to_units = |cents: i64| {
        usd_to_usdc(Money::new(cents, Currency::Usd))
            .map(|m| m.minor())
            .unwrap_or(i64::MAX)
    };
    let completed = to_units(paid_cents);
    let in_flight = to_units(in_flight_cents);
    let v = match chain.vault_state().await {
        Ok(v) => v,
        Err(e) => {
            r.unavailable.push(format!("could not read the vault: {e}"));
            return Ok(());
        }
    };
    let vault_balance = i128::try_from(v.balance_units).unwrap_or(i128::MAX);
    // Payouts made before this ledger started are not ours to match.
    let baseline = st.store.vault_baseline(&chain.vault_address()).await?;
    let vault_paid = i128::try_from(v.total_paid_units).unwrap_or(i128::MAX) - baseline;
    let completed = i128::from(completed);

    // Payouts mined but not yet final have already left the vault.
    let gap = vault_paid - completed;
    if gap < 0 || gap > i128::from(in_flight) {
        r.breaks.push(format!(
            "the vault has paid {vault_paid} units in total; our ledger settled {completed} with {in_flight} in progress"
        ));
    } else if gap > 0 {
        r.timing_items.push(format!(
            "{gap} USDC units paid on chain are waiting for finality in our ledger"
        ));
    }
    if vault_balance != i128::from(treasury) - gap {
        r.breaks.push(format!(
            "the vault holds {vault_balance} units; our treasury of {treasury} less {gap} not yet final implies {}",
            i128::from(treasury) - gap
        ));
    }

    // USDC at deposit addresses: on chain it must equal what we credited,
    // plus deposits that are not final yet (which we can count exactly).
    let mut on_chain = 0i128;
    let mut unread = 0usize;
    for a in &watched {
        if let Ok(addr) = a.parse() {
            match chain.token_balance(addr).await {
                Ok(b) => on_chain += i128::try_from(b).unwrap_or(i128::MAX),
                Err(e) => {
                    unread += 1;
                    r.unavailable
                        .push(format!("could not read deposit address {a}: {e}"));
                }
            }
        }
    }
    let mut not_final = 0i128;
    if let (Some(from), Ok(head)) = (cursor, chain.block_number().await) {
        if let Ok(pending) = chain.scan_deposits(from, head, &watched).await {
            not_final = pending
                .iter()
                .map(|t| i128::try_from(t.units).unwrap_or(0))
                .sum();
        }
    }
    let diff = on_chain - i128::from(ledger_deposits);
    if unread > 0 {
        // A partial sum would look like a shortfall; report nothing until
        // every address can be read.
    } else if diff > 0 && diff <= not_final {
        r.timing_items.push(format!(
            "{diff} USDC units at deposit addresses are waiting for finality"
        ));
    } else if diff != 0 {
        r.breaks.push(format!(
            "deposit addresses hold {on_chain} units; we credited {ledger_deposits} and {not_final} are not final yet"
        ));
    }

    let operator_has_code = match chain.operator_has_code().await {
        Ok(c) => c,
        Err(e) => {
            r.unavailable
                .push(format!("could not check the operator account: {e}"));
            false
        }
    };
    if operator_has_code {
        r.breaks.push(
            "the operator account has code attached (for example an EIP-7702 delegation). \
             Someone with the operator key may have changed it. Pause the vault and investigate."
                .into(),
        );
    }

    r.usdc = Some(UsdcSummary {
        vault_balance_units: v.balance_units.to_string(),
        vault_total_paid_units: v.total_paid_units.to_string(),
        vault_baseline_paid_units: baseline.to_string(),
        ledger_treasury_units: treasury,
        ledger_completed_units: i64::try_from(completed).unwrap_or(i64::MAX),
        ledger_deposit_units: ledger_deposits,
        deposit_addresses_units: on_chain.to_string(),
        operator_has_code,
    });
    Ok(())
}
