//! Writing journals and reading balances.

use crate::model::{Balance, BalanceAmount, BalanceTransaction, List};
use crate::{Result, Store, StoreError, Tx};
use ledger_core::{AccountId, Bucket, Currency, Journal};
use sqlx::Row;
use std::collections::BTreeMap;

/// Append a journal and update the cached balances, inside the caller's
/// transaction. The journal was built by `JournalBuilder`, so it balances;
/// the database checks that again at commit.
///
/// Balance rows are updated in a fixed global order (account, bucket,
/// currency), so two transactions touching the same accounts always lock
/// them in the same order and cannot deadlock each other.
pub async fn post_journal(tx: &mut Tx<'_>, j: &Journal) -> Result<()> {
    sqlx::query("INSERT INTO journals (id, payment_id, description) VALUES ($1, $2, $3)")
        .bind(j.id.as_str())
        .bind(j.payment.as_ref().map(|p| p.as_str()))
        .bind(&j.description)
        .execute(&mut **tx)
        .await?;

    let mut deltas: BTreeMap<(String, &'static str, &'static str), i64> = BTreeMap::new();
    for e in j.entries() {
        sqlx::query(
            "INSERT INTO ledger_entries (journal_id, account_id, bucket, currency, amount)
             VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(j.id.as_str())
        .bind(e.account.as_str())
        .bind(e.bucket.as_str())
        .bind(e.amount.currency().code())
        .bind(e.amount.minor())
        .execute(&mut **tx)
        .await?;
        let d = deltas
            .entry((
                e.account.to_string(),
                e.bucket.as_str(),
                e.amount.currency().code(),
            ))
            .or_insert(0);
        *d = d
            .checked_add(e.amount.minor())
            .ok_or_else(|| StoreError::Invalid("balance delta overflow".into()))?;
    }

    for ((account, bucket, currency), delta) in deltas {
        if delta == 0 {
            continue;
        }
        sqlx::query(
            "INSERT INTO balances (account_id, bucket, currency, amount, version)
             VALUES ($1, $2, $3, $4, 1)
             ON CONFLICT (account_id, bucket, currency)
             DO UPDATE SET amount = balances.amount + EXCLUDED.amount,
                           version = balances.version + 1",
        )
        .bind(account)
        .bind(bucket)
        .bind(currency)
        .bind(delta)
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

/// Lock a client's balance row and return what the client can spend.
/// Client accounts are liabilities (credit-normal), so the sign flips.
pub async fn lock_client_available(tx: &mut Tx<'_>, client: &AccountId) -> Result<i64> {
    let raw: Option<i64> = sqlx::query_scalar(
        "SELECT amount FROM balances
         WHERE account_id = $1 AND bucket = 'available' AND currency = 'USD'
         FOR UPDATE",
    )
    .bind(client.as_str())
    .fetch_optional(&mut **tx)
    .await?;
    Ok(-raw.unwrap_or(0))
}

/// Raw (signed, debit-positive) cached balance of any account.
pub async fn raw_balance(
    store: &Store,
    account: &AccountId,
    bucket: Bucket,
    currency: Currency,
) -> Result<i64> {
    let v: Option<i64> = sqlx::query_scalar(
        "SELECT amount FROM balances WHERE account_id = $1 AND bucket = $2 AND currency = $3",
    )
    .bind(account.as_str())
    .bind(bucket.as_str())
    .bind(currency.code())
    .fetch_optional(store.pool())
    .await?;
    Ok(v.unwrap_or(0))
}

impl Store {
    pub async fn balance(&self, client: &AccountId) -> Result<Balance> {
        let get = |b: Bucket| raw_balance(self, client, b, Currency::Usd);
        Ok(Balance {
            object: "balance",
            available: vec![BalanceAmount {
                amount: -get(Bucket::Available).await?,
                currency: "usd",
            }],
            held: vec![BalanceAmount {
                amount: -get(Bucket::Held).await?,
                currency: "usd",
            }],
        })
    }

    /// Ledger entries on a client's account, newest first.
    pub async fn balance_transactions(
        &self,
        client: &AccountId,
        limit: usize,
        starting_after: Option<&str>,
    ) -> Result<List<BalanceTransaction>> {
        let cursor = match starting_after {
            Some(s) => Some(
                s.strip_prefix("txn_")
                    .and_then(|n| n.parse::<i64>().ok())
                    .ok_or_else(|| {
                        StoreError::Invalid("starting_after must be a txn_ id".into())
                    })?,
            ),
            None => None,
        };
        let rows = sqlx::query(
            "SELECT e.id, e.amount, e.bucket, e.journal_id, j.description, j.payment_id,
                    extract(epoch from e.created_at)::bigint AS created
             FROM ledger_entries e JOIN journals j ON j.id = e.journal_id
             WHERE e.account_id = $1 AND e.currency = 'USD' AND ($2::bigint IS NULL OR e.id < $2)
             ORDER BY e.id DESC LIMIT $3",
        )
        .bind(client.as_str())
        .bind(cursor)
        .bind(limit as i64 + 1)
        .fetch_all(self.pool())
        .await?;
        let data = rows
            .iter()
            .map(|r| {
                Ok(BalanceTransaction {
                    id: format!("txn_{}", r.try_get::<i64, _>("id")?),
                    object: "balance_transaction",
                    amount: -r.try_get::<i64, _>("amount")?,
                    currency: "usd",
                    bucket: r.try_get("bucket")?,
                    description: r.try_get("description")?,
                    journal: r.try_get("journal_id")?,
                    payment: r.try_get("payment_id")?,
                    created: r.try_get("created")?,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(List::page(data, limit))
    }
}
