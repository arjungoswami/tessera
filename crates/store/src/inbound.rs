//! Inbound transfers (Fedwire and USDC deposits), their resolution and
//! returns, and treasury movements.
//!
//! An inbound transfer has already arrived in an account we control by the
//! time we record it, so the money is ours to account for whatever happens
//! next: matched and clear goes to the client's available balance, matched
//! with a screening hit is held for review, and unmatched goes to suspense.
//! We never guess which client an unmatched wire belongs to. Held or
//! unmatched wires can be sent back to the originating bank (pacs.004).

use crate::ledger::post_journal;
use crate::model::Inbound;
use crate::payments::{approvals, approve, insert_outbox};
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

/// A USDC transfer into one of our deposit addresses, past the confirmation depth.
#[derive(Debug, Clone)]
pub struct UsdcDeposit {
    pub tx_hash: String,
    /// The transfer's log index in its (final) block.
    pub ordinal: u32,
    pub block: u64,
    /// Lowercase 0x addresses.
    pub from: String,
    pub to: String,
    /// USDC base units (6 decimals).
    pub units: u128,
}

/// Result of screening a counterparty: `None` is clear, `Some(note)` is a
/// potential match that needs a human.
pub type ScreenResult = Option<String>;

/// A return the returns worker should send.
#[derive(Debug, Clone)]
pub struct PendingReturn {
    pub id: String,
    pub imad: String,
    pub return_message_id: String,
    pub amount: i64,
    pub reason: String,
    pub attempts: i32,
}

const COLS: &str = "id, rail, rail_message_id, amount, client_id, status, originator_name, \
                    beneficiary_ref, screening_note, return_reason, return_ref, \
                    extract(epoch from created_at)::bigint AS created";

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
        return_reason: r.try_get("return_reason")?,
        return_reference: r.try_get("return_ref")?,
        created: r.try_get("created")?,
        approvals: None,
    })
}

async fn load(tx: &mut Tx<'_>, id: &str, for_update: bool) -> Result<Inbound> {
    let lock = if for_update { "FOR UPDATE" } else { "" };
    let row = sqlx::query(&format!(
        "SELECT {COLS} FROM inbound_transfers WHERE id = $1 {lock}"
    ))
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?
    .ok_or(StoreError::NotFound)?;
    inbound_from_row(&row)
}

async fn emit(tx: &mut Tx<'_>, rec: &Inbound) -> Result<()> {
    let payload = serde_json::to_value(rec).map_err(|e| StoreError::Invalid(e.to_string()))?;
    insert_outbox(
        tx,
        rec.client.as_deref(),
        &format!("inbound_transfer.{}", rec.status),
        &payload,
    )
    .await
}

fn client_id(rec: &Inbound) -> Result<AccountId> {
    rec.client
        .as_deref()
        .and_then(AccountId::parse)
        .ok_or_else(|| StoreError::Corrupt(format!("{} has no client", rec.id)))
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
            "SELECT id, name, account_number, webhook_url, webhook_secret, review_threshold, frozen
             FROM clients WHERE account_number = $1",
        )
        .bind(&w.beneficiary_account_number)
        .fetch_optional(&mut *tx)
        .await?
        .map(|r| client_from_row(&r))
        .transpose()?;

        // A frozen account's inbound funds are held, like a screening hit.
        let screen = match (&client, screen) {
            (Some(c), None) if c.frozen => Some("account is frozen".to_owned()),
            (_, s) => s,
        };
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
            let existing = inbound_from_row(
                &sqlx::query(&format!(
                    "SELECT {COLS} FROM inbound_transfers WHERE rail_message_id = $1"
                ))
                .bind(&w.imad)
                .fetch_one(self.pool())
                .await?,
            )?;
            // A redelivery must be the same wire. Different contents under a
            // known IMAD is a break to investigate, never a silent duplicate.
            if existing.amount != w.amount
                || existing.beneficiary_ref != w.beneficiary_account_number
            {
                return Err(StoreError::Invalid(format!(
                    "IMAD {} was already recorded with different contents",
                    w.imad
                )));
            }
            return Ok((existing, true));
        }

        let j = inbound_credit(
            &accounts::fed_master(),
            (&target.0, target.1),
            Money::new(w.amount, Currency::Usd),
            new_journal_id(),
            &format!("inbound wire {} from {}", w.imad, w.originator_name),
        )?;
        post_journal(&mut tx, &j).await?;
        let rec = load(&mut tx, &id, false).await?;
        emit(&mut tx, &rec).await?;
        tx.commit().await?;
        Ok((rec, false))
    }

    pub async fn inbound(&self, id: &str) -> Result<Inbound> {
        let mut tx = self.begin().await?;
        let mut rec = load(&mut tx, id, false).await?;
        rec.approvals = Some(approvals(&mut tx, id).await?);
        tx.commit().await?;
        Ok(rec)
    }

    /// A client's incoming transfers (wires and USDC deposits), newest first.
    pub async fn list_inbound(
        &self,
        client: &AccountId,
        limit: usize,
        cursor: Option<(crate::model::Direction, &str)>,
    ) -> Result<crate::model::List<Inbound>> {
        use crate::model::{Direction, List};
        let (dir, at) = match cursor {
            Some((d, id)) => (d, Some(id)),
            None => (Direction::Older, None),
        };
        let (cmp, order) = match dir {
            Direction::Older => ("<", "DESC"),
            Direction::Newer => (">", "ASC"),
        };
        let rows = sqlx::query(&format!(
            "SELECT {COLS} FROM inbound_transfers WHERE client_id = $1 AND ($2::text IS NULL OR id {cmp} $2)
             ORDER BY id {order} LIMIT $3"
        ))
        .bind(client.as_str())
        .bind(at)
        .bind(limit as i64 + 1)
        .fetch_all(self.pool())
        .await?;
        let data = rows
            .iter()
            .map(inbound_from_row)
            .collect::<Result<Vec<_>>>()?;
        Ok(List::page(data, limit, dir))
    }

    pub async fn inbound_needing_action(&self) -> Result<Vec<Inbound>> {
        let rows = sqlx::query(&format!(
            "SELECT {COLS} FROM inbound_transfers
             WHERE status IN ('suspense','held_for_review','returning') ORDER BY id"
        ))
        .fetch_all(self.pool())
        .await?;
        rows.iter().map(inbound_from_row).collect()
    }

    /// A reviewer clears a held inbound transfer: held -> available. Amounts
    /// at or above `dual_control_threshold` need two different reviewers.
    /// Repeating a release that already happened returns the record.
    pub async fn release_inbound(
        &self,
        id: &str,
        reviewer: &str,
        dual_control_threshold: i64,
    ) -> Result<Inbound> {
        let mut tx = self.begin().await?;
        let rec = load(&mut tx, id, true).await?;
        let given = approvals(&mut tx, id).await?;
        if rec.status == "released"
            && given
                .iter()
                .any(|a| a.action == "release" && a.reviewer == reviewer)
        {
            let mut rec = rec;
            rec.approvals = Some(given);
            return Ok(rec);
        }
        if rec.status != "held_for_review" {
            return Err(StoreError::Invalid(format!(
                "inbound transfer is {}, not held for review",
                rec.status
            )));
        }
        let round = inbound_round(&mut tx, id).await?;
        let (_, given) = approve(&mut tx, id, "release", round, reviewer, None).await?;
        let required = if rec.amount >= dual_control_threshold {
            2
        } else {
            1
        };
        let mut out = if given.len() >= required {
            let c = client_id(&rec)?;
            self.move_inbound(
                &mut tx,
                &rec,
                (&c, Bucket::Held),
                (&c, Bucket::Available),
                reviewer,
            )
            .await?;
            set_status(&mut tx, id, "released", Some(c.as_str())).await?;
            let r = load(&mut tx, id, false).await?;
            emit(&mut tx, &r).await?;
            r
        } else {
            rec
        };
        out.approvals = Some(given);
        tx.commit().await?;
        Ok(out)
    }

    /// Ops matches a suspense wire to a client. Large amounts need two
    /// different reviewers. A frozen client's funds go to held, not
    /// available. Repeating the same assignment returns the record.
    pub async fn assign_inbound(
        &self,
        id: &str,
        client: &AccountId,
        reviewer: &str,
        dual_control_threshold: i64,
    ) -> Result<Inbound> {
        let mut tx = self.begin().await?;
        let rec = load(&mut tx, id, true).await?;
        if matches!(rec.status.as_str(), "released" | "held_for_review")
            && rec.client.as_deref() == Some(client.as_str())
        {
            return Ok(rec);
        }
        if rec.status != "suspense" {
            return Err(StoreError::Invalid(format!(
                "inbound transfer is {}, not in suspense",
                rec.status
            )));
        }
        let frozen: Option<bool> =
            sqlx::query_scalar("SELECT frozen FROM clients WHERE id = $1 FOR SHARE")
                .bind(client.as_str())
                .fetch_optional(&mut *tx)
                .await?;
        let Some(frozen) = frozen else {
            return Err(StoreError::NotFound);
        };
        let round = inbound_round(&mut tx, id).await?;
        if let Some(other) = approvals(&mut tx, id).await?.into_iter().find(|a| {
            a.action == "assign"
                && a.round == round
                && a.reviewer == reviewer
                && a.note.as_deref() != Some(client.as_str())
        }) {
            return Err(StoreError::Invalid(format!(
                "{reviewer} already chose {} for this transfer; a different reviewer must decide",
                other.note.unwrap_or_default()
            )));
        }
        let (_, given) = approve(
            &mut tx,
            id,
            "assign",
            round,
            reviewer,
            Some(client.as_str()),
        )
        .await?;
        let agreeing = given
            .iter()
            .filter(|a| a.note.as_deref() == Some(client.as_str()))
            .count();
        let required = if rec.amount >= dual_control_threshold {
            2
        } else {
            1
        };
        if agreeing < required {
            let mut out = rec;
            out.approvals = Some(given);
            tx.commit().await?;
            return Ok(out);
        }
        let (bucket, status) = if frozen {
            (Bucket::Held, "held_for_review")
        } else {
            (Bucket::Available, "released")
        };
        self.move_inbound(
            &mut tx,
            &rec,
            (&accounts::suspense(), Bucket::Available),
            (client, bucket),
            reviewer,
        )
        .await?;
        set_status(&mut tx, id, status, Some(client.as_str())).await?;
        let out = load(&mut tx, id, false).await?;
        emit(&mut tx, &out).await?;
        tx.commit().await?;
        Ok(out)
    }

    async fn move_inbound(
        &self,
        tx: &mut Tx<'_>,
        rec: &Inbound,
        from: (&AccountId, Bucket),
        to: (&AccountId, Bucket),
        reviewer: &str,
    ) -> Result<()> {
        let _ = reviewer; // recorded in approvals, not in the client-visible ledger
        let j = JournalBuilder::new(
            new_journal_id(),
            format!("incoming transfer {} released", rec.id),
        )
        .transfer(from, to, Money::new(rec.amount, Currency::Usd))?
        .build()?;
        post_journal(tx, &j).await
    }

    /// Decide to send a held or unmatched wire back to the originating bank.
    /// The returns worker sends it (pacs.004); until it settles, the money
    /// stays where it was. Repeating the request returns the record.
    pub async fn request_return(&self, id: &str, reviewer: &str, reason: &str) -> Result<Inbound> {
        let mut tx = self.begin().await?;
        let rec = load(&mut tx, id, true).await?;
        if matches!(rec.status.as_str(), "returning" | "returned") {
            return Ok(rec);
        }
        if rec.rail != "fedwire" {
            return Err(StoreError::Invalid(
                "only Fedwire transfers can be returned".into(),
            ));
        }
        if !matches!(rec.status.as_str(), "suspense" | "held_for_review") {
            return Err(StoreError::Invalid(format!(
                "inbound transfer is {}; only suspense or held funds can be returned",
                rec.status
            )));
        }
        // Who decided is recorded as an approval. The reason stays internal:
        // the message to the sending bank carries only a neutral code.
        let round = inbound_round(&mut tx, id).await?;
        approve(&mut tx, id, "return", round, reviewer, Some(reason)).await?;
        sqlx::query(
            "UPDATE inbound_transfers SET status = 'returning', returning_from = status,
                    return_message_id = 'ret_' || id || '_' || return_seq, return_reason = $2,
                    next_attempt_at = now(), updated_at = now()
             WHERE id = $1",
        )
        .bind(id)
        .bind(reason)
        .execute(&mut *tx)
        .await?;
        let out = load(&mut tx, id, false).await?;
        emit(&mut tx, &out).await?;
        tx.commit().await?;
        Ok(out)
    }

    /// Lease returns that are due for the returns worker.
    pub async fn lease_returns(
        &self,
        limit: i64,
        lease: std::time::Duration,
    ) -> Result<Vec<PendingReturn>> {
        let rows = sqlx::query(
            "UPDATE inbound_transfers SET next_attempt_at = now() + make_interval(secs => $2),
                                          attempts = attempts + 1
             WHERE id IN (SELECT id FROM inbound_transfers
                          WHERE status = 'returning' AND next_attempt_at <= now()
                          ORDER BY next_attempt_at LIMIT $1 FOR UPDATE SKIP LOCKED)
             RETURNING id, rail_message_id, return_message_id, amount, return_reason, attempts",
        )
        .bind(limit)
        .bind(lease.as_secs_f64())
        .fetch_all(self.pool())
        .await?;
        rows.iter()
            .map(|r| {
                Ok(PendingReturn {
                    id: r.try_get("id")?,
                    imad: r.try_get("rail_message_id")?,
                    return_message_id: r
                        .try_get::<Option<String>, _>("return_message_id")?
                        .unwrap_or_default(),
                    amount: r.try_get("amount")?,
                    reason: r
                        .try_get::<Option<String>, _>("return_reason")?
                        .unwrap_or_default(),
                    attempts: r.try_get("attempts")?,
                })
            })
            .collect()
    }

    /// The Fed settled the return: the money leaves our reserves.
    pub async fn complete_return(&self, id: &str, return_imad: &str) -> Result<Inbound> {
        let mut tx = self.begin().await?;
        let rec = load(&mut tx, id, true).await?;
        if rec.status == "returned" {
            return Ok(rec);
        }
        if rec.status != "returning" {
            return Err(StoreError::Invalid(format!(
                "inbound transfer is {}",
                rec.status
            )));
        }
        let from: Option<String> =
            sqlx::query_scalar("SELECT returning_from FROM inbound_transfers WHERE id = $1")
                .bind(id)
                .fetch_one(&mut *tx)
                .await?;
        let source = match from.as_deref() {
            Some("suspense") => (accounts::suspense(), Bucket::Available),
            Some("held_for_review") => (client_id(&rec)?, Bucket::Held),
            other => return Err(StoreError::Corrupt(format!("returning_from {other:?}"))),
        };
        let j = JournalBuilder::new(
            new_journal_id(),
            format!("inbound {} returned ({return_imad})", rec.id),
        )
        .transfer(
            (&source.0, source.1),
            (&accounts::fed_master(), Bucket::Available),
            Money::new(rec.amount, Currency::Usd),
        )?
        .build()?;
        post_journal(&mut tx, &j).await?;
        sqlx::query(
            "UPDATE inbound_transfers SET status = 'returned', return_ref = $2, updated_at = now() WHERE id = $1",
        )
        .bind(id)
        .bind(return_imad)
        .execute(&mut *tx)
        .await?;
        let out = load(&mut tx, id, false).await?;
        emit(&mut tx, &out).await?;
        tx.commit().await?;
        Ok(out)
    }

    /// The Fed refused the return: the transfer goes back to where it was.
    pub async fn abort_return(&self, id: &str, reason: &str) -> Result<Inbound> {
        let mut tx = self.begin().await?;
        let rec = load(&mut tx, id, true).await?;
        if rec.status != "returning" {
            return Ok(rec);
        }
        sqlx::query(
            "UPDATE inbound_transfers SET status = returning_from, returning_from = NULL,
                    return_reason = COALESCE(return_reason, '') || '; refused: ' || $2,
                    return_message_id = NULL, return_seq = return_seq + 1, updated_at = now()
             WHERE id = $1",
        )
        .bind(id)
        .bind(reason)
        .execute(&mut *tx)
        .await?;
        let out = load(&mut tx, id, false).await?;
        emit(&mut tx, &out).await?;
        tx.commit().await?;
        Ok(out)
    }

    pub async fn reschedule_return(
        &self,
        id: &str,
        at: chrono::DateTime<chrono::Utc>,
    ) -> Result<()> {
        sqlx::query("UPDATE inbound_transfers SET next_attempt_at = $2 WHERE id = $1")
            .bind(id)
            .bind(at)
            .execute(self.pool())
            .await?;
        Ok(())
    }

    // ------------------------------------------------------ USDC deposits

    /// Load deposit addresses generated by the custody system. Returns how
    /// many were new.
    pub async fn add_deposit_addresses(&self, addresses: &[String]) -> Result<u64> {
        let mut n = 0;
        let mut tx = self.begin().await?;
        for a in addresses {
            let a = a.trim().to_ascii_lowercase();
            if a.len() != 42
                || !a.starts_with("0x")
                || !a[2..].bytes().all(|b| b.is_ascii_hexdigit())
            {
                return Err(StoreError::Invalid(format!("not an address: {a}")));
            }
            n += sqlx::query(
                "INSERT INTO deposit_addresses (address) VALUES ($1) ON CONFLICT DO NOTHING",
            )
            .bind(&a)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        }
        tx.commit().await?;
        Ok(n)
    }

    /// The client's deposit address, assigning one from the pool on first
    /// use. Calling it again returns the same address.
    pub async fn deposit_address(&self, client: &AccountId) -> Result<String> {
        if let Some(a) = sqlx::query_scalar::<_, String>(
            "SELECT address FROM deposit_addresses WHERE client_id = $1",
        )
        .bind(client.as_str())
        .fetch_optional(self.pool())
        .await?
        {
            return Ok(a);
        }
        let assigned: Option<String> = sqlx::query_scalar(
            "UPDATE deposit_addresses SET client_id = $1, assigned_at = now()
             WHERE address = (SELECT address FROM deposit_addresses WHERE client_id IS NULL
                              ORDER BY created_at, address LIMIT 1 FOR UPDATE SKIP LOCKED)
             RETURNING address",
        )
        .bind(client.as_str())
        .fetch_optional(self.pool())
        .await
        .or_else(|e| match &e {
            // Lost a race with a concurrent assignment for the same client.
            sqlx::Error::Database(d) if d.is_unique_violation() => Ok(None),
            _ => Err(e),
        })?;
        match assigned {
            Some(a) => Ok(a),
            None => {
                sqlx::query_scalar("SELECT address FROM deposit_addresses WHERE client_id = $1")
                    .bind(client.as_str())
                    .fetch_optional(self.pool())
                    .await?
                    .ok_or_else(|| {
                        StoreError::Invalid("no deposit addresses left in the pool".into())
                    })
            }
        }
    }

    /// Every deposit address in the pool, assigned or not. USDC sent to an
    /// address before it is assigned to a client is still found, and goes to
    /// suspense, so every unit at a deposit address is in the ledger.
    pub async fn watched_deposit_addresses(&self) -> Result<Vec<String>> {
        Ok(sqlx::query_scalar("SELECT address FROM deposit_addresses")
            .fetch_all(self.pool())
            .await?)
    }

    pub async fn chain_cursor(&self, name: &str) -> Result<Option<u64>> {
        let v: Option<i64> =
            sqlx::query_scalar("SELECT next_block FROM chain_cursors WHERE name = $1")
                .bind(name)
                .fetch_optional(self.pool())
                .await?;
        Ok(v.map(|b| b.max(0) as u64))
    }

    /// The scanner's cursor, created at `start` the first time. Creating it
    /// before any scan means concurrent scanners always compete for one row.
    pub async fn seed_chain_cursor(&self, name: &str, start: u64) -> Result<u64> {
        let start = i64::try_from(start).map_err(|_| StoreError::Invalid("block".into()))?;
        sqlx::query("INSERT INTO chain_cursors (name, next_block) VALUES ($1, $2) ON CONFLICT (name) DO NOTHING")
            .bind(name)
            .bind(start)
            .execute(self.pool())
            .await?;
        Ok(self.chain_cursor(name).await?.unwrap_or(0))
    }

    /// Credit confirmed deposits and move the scanner's cursor from
    /// `expected` to `next_block`, in one transaction. If another scanner
    /// moved the cursor first, nothing is applied.
    ///
    /// Every deposit is recorded in `chain_deposits_seen` first, so a
    /// deposit seen again (the scanner re-reads a few recent blocks on every
    /// pass) is never applied twice, including sub-cent amounts.
    ///
    /// Whole cents go to the client (USD) against the USDC now held at the
    /// deposit address; sub-cent dust goes to fees. A deposit to an address
    /// that belongs to no client is booked to suspense.
    pub async fn record_usdc_deposits(
        &self,
        cursor: &str,
        expected: u64,
        next_block: u64,
        deposits: &[(UsdcDeposit, ScreenResult)],
    ) -> Result<Vec<Inbound>> {
        let mut tx = self.begin().await?;
        let current: Option<i64> =
            sqlx::query_scalar("SELECT next_block FROM chain_cursors WHERE name = $1 FOR UPDATE")
                .bind(cursor)
                .fetch_optional(&mut *tx)
                .await?;
        if current.map(|c| c as u64) != Some(expected) {
            return Err(StoreError::Invalid("chain cursor moved; rescan".into()));
        }
        let mut out = Vec::new();
        for (d, screen) in deposits {
            let key = format!("{}:{}", d.tx_hash, d.ordinal);
            let fresh = sqlx::query(
                "INSERT INTO chain_deposits_seen (key) VALUES ($1) ON CONFLICT DO NOTHING",
            )
            .bind(&key)
            .execute(&mut *tx)
            .await?
            .rows_affected()
                == 1;
            if !fresh {
                continue;
            }
            let client: Option<String> =
                sqlx::query_scalar("SELECT client_id FROM deposit_addresses WHERE address = $1")
                    .bind(&d.to)
                    .fetch_optional(&mut *tx)
                    .await?
                    .flatten();
            let client = client.as_deref().and_then(AccountId::parse);
            let frozen = match &client {
                Some(c) => {
                    sqlx::query_scalar::<_, bool>("SELECT frozen FROM clients WHERE id = $1")
                        .bind(c.as_str())
                        .fetch_one(&mut *tx)
                        .await?
                }
                None => false,
            };
            let screen = match screen {
                None if frozen => Some("account is frozen".to_owned()),
                s => s.clone(),
            };
            let Some((cents, dust)) = ledger_core::posting::split_usdc_units(d.units) else {
                // Larger than any real USDC supply; record it as seen and skip.
                eprintln!("deposit {key} is implausibly large; skipped for manual handling");
                continue;
            };
            let deposits_acct = accounts::usdc_deposits();
            let mut b = JournalBuilder::new(new_journal_id(), format!("USDC deposit {key}"));
            if cents > 0 {
                let id = format!("inb_{}", new_suffix());
                let (status, target) = match (&client, &screen) {
                    (None, _) => ("suspense", (accounts::suspense(), Bucket::Available)),
                    (Some(c), Some(_)) => ("held_for_review", (c.clone(), Bucket::Held)),
                    (Some(c), None) => ("credited", (c.clone(), Bucket::Available)),
                };
                let inserted = sqlx::query(
                    "INSERT INTO inbound_transfers
                       (id, rail, rail_message_id, amount, currency, client_id, status, originator_name,
                        beneficiary_ref, screening_note, raw)
                     VALUES ($1, 'base_usdc', $2, $3, 'USD', $4, $5, $6, $7, $8, $9)
                     ON CONFLICT (rail_message_id) DO NOTHING",
                )
                .bind(&id)
                .bind(&key)
                .bind(cents)
                .bind(client.as_ref().map(|c| c.as_str()))
                .bind(status)
                .bind(&d.from)
                .bind(&d.to)
                .bind(&screen)
                .bind(serde_json::json!({ "block": d.block, "units": d.units.to_string(), "tx": d.tx_hash }))
                .execute(&mut *tx)
                .await?
                .rows_affected()
                    == 1;
                if !inserted {
                    continue;
                }
                let conv = accounts::usdc_conversion();
                let usd = Money::new(cents, Currency::Usd);
                b = b
                    .transfer((&conv, Bucket::Available), (&target.0, target.1), usd)?
                    .transfer(
                        (&deposits_acct, Bucket::Available),
                        (&conv, Bucket::Available),
                        ledger_core::posting::usd_to_usdc(usd)?,
                    )?;
                out.push(id);
            }
            if dust > 0 {
                b = b.transfer(
                    (&deposits_acct, Bucket::Available),
                    (&accounts::fees(), Bucket::Available),
                    Money::new(dust, Currency::Usdc),
                )?;
            }
            if cents > 0 || dust > 0 {
                post_journal(&mut tx, &b.build()?).await?;
            }
        }
        let moved = sqlx::query(
            "UPDATE chain_cursors SET next_block = $3 WHERE name = $1 AND next_block = $2",
        )
        .bind(cursor)
        .bind(i64::try_from(expected).map_err(|_| StoreError::Invalid("block".into()))?)
        .bind(i64::try_from(next_block).map_err(|_| StoreError::Invalid("block".into()))?)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if moved != 1 {
            return Err(StoreError::Invalid("chain cursor moved; rescan".into()));
        }
        let mut recs = Vec::new();
        for id in &out {
            let r = load(&mut tx, id, false).await?;
            emit(&mut tx, &r).await?;
            recs.push(r);
        }
        tx.commit().await?;
        Ok(recs)
    }

    // ----------------------------------------------------------- treasury

    /// Record USDC placed in the payout vault as the treasury's opening float
    /// (owners' capital), inside the caller's transaction. `units` are USDC
    /// base units (6 decimals).
    pub async fn fund_usdc_treasury_in(
        &self,
        tx: &mut Tx<'_>,
        units: i64,
        note: &str,
    ) -> Result<()> {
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
        post_journal(tx, &j).await
    }

    /// Record the vault's lifetime payout counter the first time its USDC
    /// enters this ledger. Later calls keep the first value.
    pub async fn record_vault_baseline_in(
        &self,
        tx: &mut Tx<'_>,
        vault: &str,
        total_paid_units: &str,
    ) -> Result<()> {
        sqlx::query(
            "INSERT INTO vault_baselines (vault, total_paid_units) VALUES ($1, $2::numeric)
             ON CONFLICT (vault) DO NOTHING",
        )
        .bind(vault.to_ascii_lowercase())
        .bind(total_paid_units)
        .execute(&mut **tx)
        .await?;
        Ok(())
    }

    /// The vault's payout counter at the start of this ledger (0 if never recorded).
    pub async fn vault_baseline(&self, vault: &str) -> Result<i128> {
        let v: Option<String> = sqlx::query_scalar(
            "SELECT total_paid_units::text FROM vault_baselines WHERE vault = $1",
        )
        .bind(vault.to_ascii_lowercase())
        .fetch_optional(self.pool())
        .await?;
        Ok(v.and_then(|s| s.parse().ok()).unwrap_or(0))
    }

    pub async fn fund_usdc_treasury(&self, units: i64, note: &str) -> Result<()> {
        let mut tx = self.begin().await?;
        self.fund_usdc_treasury_in(&mut tx, units, note).await?;
        tx.commit().await?;
        Ok(())
    }
}

/// The review round of an inbound transfer: a failed return puts it back in
/// review, and approvals given before that do not carry over.
async fn inbound_round(tx: &mut Tx<'_>, id: &str) -> Result<i32> {
    let seq: i32 = sqlx::query_scalar("SELECT return_seq FROM inbound_transfers WHERE id = $1")
        .bind(id)
        .fetch_one(&mut **tx)
        .await?;
    Ok(seq)
}

async fn set_status(tx: &mut Tx<'_>, id: &str, status: &str, client: Option<&str>) -> Result<()> {
    sqlx::query(
        "UPDATE inbound_transfers SET status = $2, client_id = COALESCE($3, client_id), updated_at = now()
         WHERE id = $1",
    )
    .bind(id)
    .bind(status)
    .bind(client)
    .execute(&mut **tx)
    .await?;
    Ok(())
}
