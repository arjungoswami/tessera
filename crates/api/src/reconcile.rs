//! Reconciliation: does our ledger agree with the outside world?
//!
//! - **Fedwire.** Every debit on the Fed statement must be a completed
//!   payment with the same message ID and amount, and every completed wire
//!   must be on the statement. Every credit must be a recorded inbound wire.
//!   Our reserve account must equal statement credits minus debits.
//! - **USDC.** The vault's token balance must equal our treasury account, and
//!   the vault's lifetime payouts must equal our completed USDC payouts.
//!
//! A payment the rail settled while we still show it in doubt (`submitting`
//! or `unknown`) is a *timing item*, not a break: recovery will resolve it.
//! Anything else is a break and needs a human.

use crate::AppState;
use ledger_core::posting::usd_to_usdc;
use ledger_core::{accounts, Bucket, Currency, Money, PaymentStatus};
use serde::Serialize;
use sqlx::Row;
use std::collections::BTreeMap;
use store::ledger::raw_balance;
use store::StoreError;

#[derive(Debug, Default, Serialize)]
pub struct Report {
    pub healthy: bool,
    pub breaks: Vec<String>,
    pub timing_items: Vec<String>,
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
    pub ledger_treasury_units: i64,
    pub ledger_completed_units: i64,
}

pub async fn run(st: &AppState) -> Result<Report, StoreError> {
    let mut r = Report::default();
    if let Some(fed) = &st.rails.fedwire_http {
        match fed.statement().await {
            Ok(stmt) => fedwire(st, &stmt, &mut r).await?,
            Err(e) => r.breaks.push(format!("could not fetch Fed statement: {e}")),
        }
    }
    if let Some(vault) = &st.rails.base_vault {
        match vault.vault_state().await {
            Ok(v) => usdc(st, v, &mut r).await?,
            Err(e) => r.breaks.push(format!("could not read vault state: {e}")),
        }
    }
    r.healthy = r.breaks.is_empty();
    Ok(r)
}

async fn fedwire(
    st: &AppState,
    stmt: &serde_json::Value,
    r: &mut Report,
) -> Result<(), StoreError> {
    let lines = stmt["lines"].as_array().cloned().unwrap_or_default();
    let mut debits: BTreeMap<String, i64> = BTreeMap::new();
    let mut credits: BTreeMap<String, i64> = BTreeMap::new();
    for l in &lines {
        let id = l["message_id"].as_str().unwrap_or_default().to_owned();
        let amount = l["amount"].as_i64().unwrap_or_default();
        match l["direction"].as_str() {
            Some("debit") => *debits.entry(id).or_insert(0) += amount,
            Some("credit") => *credits.entry(id).or_insert(0) += amount,
            _ => r.breaks.push(format!("unreadable statement line: {l}")),
        }
    }

    // Outbound: statement debits vs our fedwire payments.
    let rows =
        sqlx::query("SELECT id, message_id, amount, status FROM payments WHERE rail = 'fedwire'")
            .fetch_all(st.store.pool())
            .await?;
    let mut ours: BTreeMap<String, (String, i64, String)> = BTreeMap::new();
    for row in &rows {
        ours.insert(
            row.try_get("message_id")?,
            (
                row.try_get("id")?,
                row.try_get("amount")?,
                row.try_get("status")?,
            ),
        );
    }
    let mut summary = FedwireSummary::default();
    for (msg, amount) in &debits {
        match ours.get(msg) {
            Some((_, a, status)) if status == PaymentStatus::Completed.as_str() && a == amount => {
                summary.matched_debits += 1
            }
            Some((id, a, status))
                if a == amount && (status == "submitting" || status == "unknown") =>
            {
                r.timing_items.push(format!(
                    "{id} settled at the Fed, still {status} in the ledger (recovery pending)"
                ))
            }
            Some((id, a, status)) => r.breaks.push(format!(
                "{id}: Fed debited {amount} for {msg}, ledger has {a} in status {status}"
            )),
            None => r
                .breaks
                .push(format!("Fed debit {msg} for {amount} matches no payment")),
        }
    }
    for (msg, (id, amount, status)) in &ours {
        if status == PaymentStatus::Completed.as_str() && !debits.contains_key(msg) {
            r.breaks.push(format!(
                "{id} completed for {amount} but is not on the Fed statement"
            ));
        }
    }

    // Inbound: statement credits vs recorded inbound wires.
    let inbound =
        sqlx::query("SELECT rail_message_id, amount FROM inbound_transfers WHERE rail = 'fedwire'")
            .fetch_all(st.store.pool())
            .await?;
    let mut ours_in: BTreeMap<String, i64> = BTreeMap::new();
    for row in &inbound {
        ours_in.insert(row.try_get("rail_message_id")?, row.try_get("amount")?);
    }
    for (imad, amount) in &credits {
        match ours_in.get(imad) {
            Some(a) if a == amount => summary.matched_credits += 1,
            Some(a) => r.breaks.push(format!("inbound {imad}: Fed credited {amount}, ledger recorded {a}")),
            None => r.breaks.push(format!(
                "Fed credited {amount} under {imad} but no inbound wire was recorded (missed delivery?)"
            )),
        }
    }
    for (imad, amount) in &ours_in {
        if !credits.contains_key(imad) {
            r.breaks.push(format!(
                "inbound {imad} for {amount} is not on the Fed statement"
            ));
        }
    }

    // Totals: our reserve account (debit-normal) against the statement.
    summary.statement_debits = debits.values().sum();
    summary.statement_credits = credits.values().sum();
    summary.ledger_reserves = raw_balance(
        &st.store,
        &accounts::fed_master(),
        Bucket::Available,
        Currency::Usd,
    )
    .await?;
    let expected = summary.statement_credits - summary.statement_debits;
    let timing: i64 = debits
        .iter()
        .filter(|(m, _)| {
            ours.get(*m)
                .is_some_and(|(_, _, s)| s == "submitting" || s == "unknown")
        })
        .map(|(_, a)| a)
        .sum();
    if summary.ledger_reserves - timing != expected {
        r.breaks.push(format!(
            "reserves: ledger {} (less {timing} pending recovery) vs Fed statement net {expected}",
            summary.ledger_reserves
        ));
    }
    r.fedwire = Some(summary);
    Ok(())
}

async fn usdc(
    st: &AppState,
    v: rails::base_usdc::VaultState,
    r: &mut Report,
) -> Result<(), StoreError> {
    let treasury = raw_balance(
        &st.store,
        &accounts::usdc_treasury(),
        Bucket::Available,
        Currency::Usdc,
    )
    .await?;
    let completed_cents: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(amount), 0)::bigint FROM payments WHERE rail = 'base_usdc' AND status = 'completed'",
    )
    .fetch_one(st.store.pool())
    .await?;
    let in_flight_cents: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(amount), 0)::bigint FROM payments
         WHERE rail = 'base_usdc' AND status IN ('submitted', 'submitting', 'unknown')",
    )
    .fetch_one(st.store.pool())
    .await?;
    let to_units = |cents: i64| {
        usd_to_usdc(Money::new(cents, Currency::Usd))
            .map(|m| m.minor())
            .unwrap_or(i64::MAX)
    };
    let completed = to_units(completed_cents);
    let in_flight = to_units(in_flight_cents);
    let vault_balance = i64::try_from(v.balance_units).unwrap_or(i64::MAX);
    let vault_paid = i64::try_from(v.total_paid_units).unwrap_or(i64::MAX);

    // Payouts mined but not yet final have left the vault already; they are
    // timing items until the finality worker completes them.
    let unexplained_balance = vault_balance - (treasury - (vault_paid - completed));
    if unexplained_balance != 0 {
        r.breaks.push(format!(
            "vault holds {vault_balance} units; ledger treasury {treasury} less on-chain-but-not-final {} implies {}",
            vault_paid - completed,
            treasury - (vault_paid - completed)
        ));
    }
    let gap = vault_paid - completed;
    if gap < 0 || gap > in_flight {
        r.breaks.push(format!(
            "vault paid {vault_paid} units in total, ledger completed {completed} with {in_flight} in flight"
        ));
    } else if gap > 0 {
        r.timing_items.push(format!(
            "{gap} USDC units paid on chain, awaiting finality in the ledger"
        ));
    }
    r.usdc = Some(UsdcSummary {
        vault_balance_units: v.balance_units.to_string(),
        vault_total_paid_units: v.total_paid_units.to_string(),
        ledger_treasury_units: treasury,
        ledger_completed_units: completed,
    });
    Ok(())
}
