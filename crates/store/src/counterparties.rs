//! Counterparties: beneficiaries saved once, screened at creation, then paid
//! by ID.
//!
//! The financial address is immutable. Saving the same address again
//! returns the existing counterparty (idempotent on the address, as well as
//! on the `Idempotency-Key`). A counterparty with a potential screening match
//! is `pending_review` and cannot be paid until compliance activates it;
//! ops can also `block` one at any time. Payments copy the beneficiary into
//! the payment, so the payment record never changes if a counterparty does.

use crate::idempotency::{IdemRequest, IdemStart, Stored};
use crate::inbound::ScreenResult;
use crate::model::{Counterparty, Direction, List};
use crate::payments::insert_outbox;
use crate::{new_suffix, Result, Store, StoreError, Tx};
use ledger_core::AccountId;
use rails::Beneficiary;
use serde_json::Value;
use sqlx::postgres::PgRow;
use sqlx::types::Json;
use sqlx::Row;

const COLS: &str =
    "id, beneficiary, status, blocked, metadata, extract(epoch from created_at)::bigint AS created";

/// What makes two beneficiaries "the same destination".
pub fn address_key(b: &Beneficiary) -> String {
    match b {
        Beneficiary::BankAccount {
            routing_number,
            account_number,
            ..
        } => format!(
            "aba:{routing_number}:{}",
            account_number.to_ascii_uppercase()
        ),
        Beneficiary::Wallet { address, .. } => format!("base:{}", address.to_ascii_lowercase()),
    }
}

fn from_row(r: &PgRow) -> Result<Counterparty> {
    let Json(beneficiary): Json<Beneficiary> = r.try_get("beneficiary")?;
    Ok(Counterparty {
        id: r.try_get("id")?,
        object: "counterparty",
        beneficiary,
        status: r.try_get("status")?,
        blocked: r.try_get("blocked")?,
        metadata: r.try_get("metadata")?,
        created: r.try_get("created")?,
    })
}

async fn load(tx: &mut Tx<'_>, id: &str, client: Option<&AccountId>) -> Result<Counterparty> {
    let row = sqlx::query(&format!(
        "SELECT {COLS} FROM counterparties WHERE id = $1 AND ($2::text IS NULL OR client_id = $2)"
    ))
    .bind(id)
    .bind(client.map(|c| c.as_str()))
    .fetch_optional(&mut **tx)
    .await?
    .ok_or(StoreError::NotFound)?;
    from_row(&row)
}

impl Store {
    /// `POST /v1/counterparties`. Returns `201` for a new counterparty and
    /// `200` with the existing one if the address was already saved.
    pub async fn create_counterparty(
        &self,
        client: &AccountId,
        idem: IdemRequest<'_>,
        beneficiary: &Beneficiary,
        metadata: &Value,
        screen: ScreenResult,
    ) -> Result<Stored> {
        let mut tx = match self.idem_begin(idem).await? {
            IdemStart::Replay(s) => return Ok(s),
            IdemStart::Fresh(tx) => tx,
        };
        let key = address_key(beneficiary);
        let existing: Option<String> = sqlx::query_scalar(
            "SELECT id FROM counterparties WHERE client_id = $1 AND address_key = $2",
        )
        .bind(client.as_str())
        .bind(&key)
        .fetch_optional(&mut *tx)
        .await?;
        let (status_code, cp) = match existing {
            Some(id) => (200, load(&mut tx, &id, None).await?),
            None => {
                let id = format!("cp_{}", new_suffix());
                let status = if screen.is_some() {
                    "pending_review"
                } else {
                    "active"
                };
                let inserted = sqlx::query(
                    "INSERT INTO counterparties (id, client_id, beneficiary, address_key, status, screening_note, metadata)
                     VALUES ($1, $2, $3, $4, $5, $6, $7)
                     ON CONFLICT (client_id, address_key) DO NOTHING",
                )
                .bind(&id)
                .bind(client.as_str())
                .bind(Json(beneficiary))
                .bind(&key)
                .bind(status)
                .bind(&screen)
                .bind(metadata)
                .execute(&mut *tx)
                .await?
                .rows_affected()
                    == 1;
                if inserted {
                    let cp = load(&mut tx, &id, None).await?;
                    emit(&mut tx, client.as_str(), &cp).await?;
                    (201, cp)
                } else {
                    // Created concurrently by another request: return that one.
                    let existing: String = sqlx::query_scalar(
                        "SELECT id FROM counterparties WHERE client_id = $1 AND address_key = $2",
                    )
                    .bind(client.as_str())
                    .bind(&key)
                    .fetch_one(&mut *tx)
                    .await?;
                    (200, load(&mut tx, &existing, None).await?)
                }
            }
        };
        let body = serde_json::to_value(&cp).map_err(|e| StoreError::Invalid(e.to_string()))?;
        Store::idem_finish(&mut tx, idem, status_code, &body).await?;
        tx.commit().await?;
        Ok(Stored {
            status: status_code,
            body,
            replayed: false,
        })
    }

    pub async fn counterparty(&self, client: Option<&AccountId>, id: &str) -> Result<Counterparty> {
        let mut tx = self.begin().await?;
        let cp = load(&mut tx, id, client).await?;
        tx.commit().await?;
        Ok(cp)
    }

    pub async fn list_counterparties(
        &self,
        client: &AccountId,
        limit: usize,
        cursor: Option<(Direction, &str)>,
    ) -> Result<List<Counterparty>> {
        let (dir, at) = match cursor {
            Some((d, id)) => (d, Some(id)),
            None => (Direction::Older, None),
        };
        let (cmp, order) = match dir {
            Direction::Older => ("<", "DESC"),
            Direction::Newer => (">", "ASC"),
        };
        let rows = sqlx::query(&format!(
            "SELECT {COLS} FROM counterparties WHERE client_id = $1 AND ($2::text IS NULL OR id {cmp} $2)
             ORDER BY id {order} LIMIT $3"
        ))
        .bind(client.as_str())
        .bind(at)
        .bind(limit as i64 + 1)
        .fetch_all(self.pool())
        .await?;
        let data = rows.iter().map(from_row).collect::<Result<Vec<_>>>()?;
        Ok(List::page(data, limit, dir))
    }

    /// Compliance decision on a counterparty: `activate`, `reject`, `block`
    /// or `unblock`, recorded with the reviewer's name. Idempotent: repeating
    /// a decision changes nothing and writes no new event.
    pub async fn decide_counterparty(
        &self,
        id: &str,
        action: &str,
        reviewer: &str,
    ) -> Result<Counterparty> {
        let sql = match action {
            "activate" => "UPDATE counterparties SET status = 'active', updated_at = now() WHERE id = $1 AND status = 'pending_review'",
            "reject" => "UPDATE counterparties SET status = 'rejected', updated_at = now() WHERE id = $1 AND status = 'pending_review'",
            "block" => "UPDATE counterparties SET blocked = true, updated_at = now() WHERE id = $1 AND NOT blocked",
            "unblock" => "UPDATE counterparties SET blocked = false, updated_at = now() WHERE id = $1 AND blocked",
            other => return Err(StoreError::Invalid(format!("unknown action {other}"))),
        };
        let mut tx = self.begin().await?;
        let before = load(&mut tx, id, None).await?;
        let changed = sqlx::query(sql)
            .bind(id)
            .execute(&mut *tx)
            .await?
            .rows_affected()
            > 0;
        let after = load(&mut tx, id, None).await?;
        let idempotent_repeat = match action {
            "activate" => before.status == "active",
            "reject" => before.status == "rejected",
            _ => true,
        };
        if !changed && !idempotent_repeat {
            return Err(StoreError::Invalid(format!(
                "counterparty is {}; only a pending_review counterparty can be {action}d",
                before.status
            )));
        }
        if changed {
            sqlx::query(
                "INSERT INTO counterparty_actions (counterparty_id, action, reviewer) VALUES ($1, $2, $3)",
            )
            .bind(id)
            .bind(action)
            .bind(reviewer)
            .execute(&mut *tx)
            .await?;
            let client: String =
                sqlx::query_scalar("SELECT client_id FROM counterparties WHERE id = $1")
                    .bind(id)
                    .fetch_one(&mut *tx)
                    .await?;
            emit(&mut tx, &client, &after).await?;
        }
        tx.commit().await?;
        Ok(after)
    }
}

async fn emit(tx: &mut Tx<'_>, client: &str, cp: &Counterparty) -> Result<()> {
    let topic = if cp.blocked {
        "counterparty.blocked".to_owned()
    } else {
        format!("counterparty.{}", cp.status)
    };
    let payload = serde_json::to_value(cp).map_err(|e| StoreError::Invalid(e.to_string()))?;
    insert_outbox(tx, Some(client), &topic, &payload).await
}
