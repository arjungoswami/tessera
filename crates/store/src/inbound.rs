//! Inbound transfers and treasury movements.
//!
//! An inbound wire has already settled into our Fed master account by the
//! time we hear about it, so the money is ours to account for whatever
//! happens next: matched and clear goes to the client's available balance,
//! matched with a screening hit is held for review, and unmatched goes to
//! suspense. We never guess which client an unmatched wire belongs to.

use crate::ledger::post_journal;
use crate::model::Inbound;
use crate::{client_from_row, new_journal_id, new_suffix, Result, Store, StoreError, Tx};
use ledger_core::posting::inbound_credit;
use ledger_core::{accounts, AccountId, Bucket, Currency, JournalBuilder, Money};
use serde_json::Value;
use sqlx::postgres::PgRow;
use sqlx::Row;

#[derive(Debug, Clone)]
pub struct InboundWire {
    /// The Fed's IMAD; redelivery of the same wire is a no-op.
    pub imad: String,
    pub amount: i64,
    pub beneficiary_account_number: String,
    pub beneficiary_name: String,
    pub originator_name: String,
    pub raw: Value,
}

/// Result of screening an inbound wire's originator: `None` is clear,
/// `Some(note)` is a potential match that needs a human.
pub type ScreenResult = Option<String>;

const COLS: &str = "id, rail, rail_message_id, amount, client_id, status, originator_name, \
                    beneficiary_ref, screening_note, extract(epoch from created_at)::bigint AS created";

fn inbound_from_row(r: &PgRow) -> Result<Inbound> {
    Ok(Inbound {
        id: r.try_get("id")?,
        object: "inbound_transfer",
        rail: r.try_get("rail")?,
        rail_message_id: r.try_get("rail_message_id")?,
        amount: r.try_get("amount")?,
        currency: "usd",
        client: r.try_get("client_id")?,
        status: r.try_get("status")?,
        originator_name: r.try_get("originator_name")?,
        beneficiary_ref: r.try_get("beneficiary_ref")?,
        screening_note: r.try_get("screening_note")?,
        created: r.try_get("created")?,
    })
}

async fn outbox(tx: &mut Tx<'_>, client: Option<&str>, topic: &str, i: &Inbound) -> Result<()> {
    let payload = serde_json::to_value(i).map_err(|e| StoreError::Invalid(e.to_string()))?;
    sqlx::query("INSERT INTO outbox (client_id, topic, payload) VALUES ($1, $2, $3)")
        .bind(client)
        .bind(topic)
        .bind(payload)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

impl Store {
    /// Record an inbound wire. Returns the record and whether it was a
    /// duplicate delivery (already recorded, nothing posted).
    pub async fn receive_inbound_wire(
        &self,
        w: &InboundWire,
        screen: ScreenResult,
    ) -> Result<(Inbound, bool)> {
        if w.amount <= 0 {
            return Err(StoreError::Invalid("amount must be positive".into()));
        }
        let mut tx = self.begin().await?;
        let client = sqlx::query(
            "SELECT id, name, account_number, webhook_url, webhook_secret, review_threshold
             FROM clients WHERE account_number = $1",
        )
        .bind(&w.beneficiary_account_number)
        .fetch_optional(&mut *tx)
        .await?
        .map(|r| client_from_row(&r))
        .transpose()?;

        let (status, target) = match (&client, &screen) {
            (None, _) => ("suspense", (accounts::suspense(), Bucket::Available)),
            (Some(c), Some(_)) => ("held_for_review", (c.id.clone(), Bucket::Held)),
            (Some(c), None) => ("credited", (c.id.clone(), Bucket::Available)),
        };
        let id = format!("inb_{}", new_suffix());
        let inserted = sqlx::query(
            "INSERT INTO inbound_transfers
               (id, rail, rail_message_id, amount, currency, client_id, status, originator_name,
                beneficiary_ref, screening_note, raw)
             VALUES ($1, 'fedwire', $2, $3, 'USD', $4, $5, $6, $7, $8, $9)
             ON CONFLICT (rail_message_id) DO NOTHING",
        )
        .bind(&id)
        .bind(&w.imad)
        .bind(w.amount)
        .bind(client.as_ref().map(|c| c.id.as_str()))
        .bind(status)
        .bind(&w.originator_name)
        .bind(&w.beneficiary_account_number)
        .bind(&screen)
        .bind(&w.raw)
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        if !inserted {
            tx.rollback().await?;
            let existing = sqlx::query(&format!(
                "SELECT {COLS} FROM inbound_transfers WHERE rail_message_id = $1"
            ))
            .bind(&w.imad)
            .fetch_one(self.pool())
            .await?;
            return Ok((inbound_from_row(&existing)?, true));
        }

        let j = inbound_credit(
            &accounts::fed_master(),
            (&target.0, target.1),
            Money::new(w.amount, Currency::Usd),
            new_journal_id(),
            &format!("inbound wire {} from {}", w.imad, w.originator_name),
        )?;
        post_journal(&mut tx, &j).await?;
        let rec = inbound_from_row(
            &sqlx::query(&format!(
                "SELECT {COLS} FROM inbound_transfers WHERE id = $1"
            ))
            .bind(&id)
            .fetch_one(&mut *tx)
            .await?,
        )?;
        outbox(
            &mut tx,
            client.as_ref().map(|c| c.id.as_str()),
            &format!("inbound_transfer.{status}"),
            &rec,
        )
        .await?;
        tx.commit().await?;
        Ok((rec, false))
    }

    pub async fn inbound(&self, id: &str) -> Result<Inbound> {
        let row = sqlx::query(&format!(
            "SELECT {COLS} FROM inbound_transfers WHERE id = $1"
        ))
        .bind(id)
        .fetch_optional(self.pool())
        .await?
        .ok_or(StoreError::NotFound)?;
        inbound_from_row(&row)
    }

    pub async fn inbound_needing_action(&self) -> Result<Vec<Inbound>> {
        let rows = sqlx::query(&format!(
            "SELECT {COLS} FROM inbound_transfers WHERE status IN ('suspense','held_for_review') ORDER BY id"
        ))
        .fetch_all(self.pool())
        .await?;
        rows.iter().map(inbound_from_row).collect()
    }

    /// A reviewer clears a held inbound wire: held -> available.
    pub async fn release_inbound(&self, id: &str, reviewer: &str) -> Result<Inbound> {
        self.resolve_inbound(id, reviewer, None).await
    }

    /// Ops matches a suspense wire to a client: suspense -> client available.
    pub async fn assign_inbound(
        &self,
        id: &str,
        client: &AccountId,
        reviewer: &str,
    ) -> Result<Inbound> {
        self.resolve_inbound(id, reviewer, Some(client)).await
    }

    async fn resolve_inbound(
        &self,
        id: &str,
        reviewer: &str,
        assign_to: Option<&AccountId>,
    ) -> Result<Inbound> {
        let mut tx = self.begin().await?;
        let rec = inbound_from_row(
            &sqlx::query(&format!(
                "SELECT {COLS} FROM inbound_transfers WHERE id = $1 FOR UPDATE"
            ))
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(StoreError::NotFound)?,
        )?;
        let amount = Money::new(rec.amount, Currency::Usd);
        let (from, to, client_id) = match (rec.status.as_str(), assign_to, &rec.client) {
            ("held_for_review", None, Some(c)) => {
                let c = AccountId::parse(c).ok_or_else(|| StoreError::Corrupt(c.clone()))?;
                ((c.clone(), Bucket::Held), (c.clone(), Bucket::Available), c)
            }
            ("suspense", Some(c), _) => {
                // The client must exist.
                let exists: bool =
                    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM clients WHERE id = $1)")
                        .bind(c.as_str())
                        .fetch_one(&mut *tx)
                        .await?;
                if !exists {
                    return Err(StoreError::NotFound);
                }
                (
                    (accounts::suspense(), Bucket::Available),
                    (c.clone(), Bucket::Available),
                    c.clone(),
                )
            }
            (status, _, _) => {
                return Err(StoreError::Invalid(format!(
                    "inbound transfer in status {status} cannot be resolved this way"
                )))
            }
        };
        let j = JournalBuilder::new(
            new_journal_id(),
            format!("inbound {} resolved by {reviewer}", rec.id),
        )
        .transfer((&from.0, from.1), (&to.0, to.1), amount)?
        .build()?;
        post_journal(&mut tx, &j).await?;
        sqlx::query(
            "UPDATE inbound_transfers SET status = 'released', client_id = $2, updated_at = now() WHERE id = $1",
        )
        .bind(id)
        .bind(client_id.as_str())
        .execute(&mut *tx)
        .await?;
        let rec = inbound_from_row(
            &sqlx::query(&format!(
                "SELECT {COLS} FROM inbound_transfers WHERE id = $1"
            ))
            .bind(id)
            .fetch_one(&mut *tx)
            .await?,
        )?;
        outbox(
            &mut tx,
            Some(client_id.as_str()),
            "inbound_transfer.released",
            &rec,
        )
        .await?;
        tx.commit().await?;
        Ok(rec)
    }

    /// Record USDC placed in the payout vault as the treasury's opening float
    /// (owners' capital). `units` are USDC base units (6 decimals).
    pub async fn fund_usdc_treasury(&self, units: i64, note: &str) -> Result<()> {
        if units <= 0 {
            return Err(StoreError::Invalid("amount must be positive".into()));
        }
        let j = JournalBuilder::new(new_journal_id(), format!("USDC treasury funding: {note}"))
            .transfer(
                (&accounts::usdc_treasury(), Bucket::Available),
                (&accounts::equity(), Bucket::Available),
                Money::new(units, Currency::Usdc),
            )?
            .build()?;
        let mut tx = self.begin().await?;
        post_journal(&mut tx, &j).await?;
        tx.commit().await?;
        Ok(())
    }
}
