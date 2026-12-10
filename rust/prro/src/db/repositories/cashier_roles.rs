//! `cashier_roles` — the cached role the tax service holds for each cashier of a register
//! (migration 042). Written only from the service's answer
//! (`services::cashier_roles::refresh_for_register`); read by the write path inside its own
//! transactions.
//!
//! A cashier with no row is an ordinary cashier: an unknown role never grants the senior's
//! permissions.

use sqlx::SqlitePool;

use crate::db::tx::WriteTxConn;

/// One cashier's role as last learnt from the tax service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CashierRole {
    pub fiscal_number: String,
    pub cashier_id: String,
    pub senior: bool,
    pub dps_status: Option<i64>,
    /// `CERT_SERIAL` | `SKI` | `NOT_LISTED`.
    pub matched_by: String,
    pub refreshed_at: String,
}

/// Is `cashier_id` a senior cashier of `fiscal_number`, as far as the cache knows?
pub async fn is_senior_tx(
    tx: &mut WriteTxConn<'_>,
    fiscal_number: &str,
    cashier_id: &str,
) -> sqlx::Result<bool> {
    let senior: Option<i64> = sqlx::query_scalar(
        "SELECT senior FROM cashier_roles WHERE fiscal_number = ? AND cashier_id = ?",
    )
    .bind(fiscal_number)
    .bind(cashier_id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(senior == Some(1))
}

/// Pool-bound sibling of [`is_senior_tx`] — the same question, for a read outside any
/// write transaction (the write path's pre-step for a Z on a shift in manual
/// reconciliation, `services::write_path::inline`).
pub async fn is_senior(
    pool: &SqlitePool,
    fiscal_number: &str,
    cashier_id: &str,
) -> sqlx::Result<bool> {
    let senior: Option<i64> = sqlx::query_scalar(
        "SELECT senior FROM cashier_roles WHERE fiscal_number = ? AND cashier_id = ?",
    )
    .bind(fiscal_number)
    .bind(cashier_id)
    .fetch_optional(pool)
    .await?;
    Ok(senior == Some(1))
}

/// Replace the cached roles of a register with what the service just answered — every
/// cashier in `roles`, and nobody else: a cashier who is no longer an operator of the
/// register loses their row. One transaction.
pub async fn replace_for_register(
    pool: &SqlitePool,
    fiscal_number: &str,
    roles: &[CashierRole],
) -> anyhow::Result<()> {
    let fiscal_number = fiscal_number.to_string();
    let roles = roles.to_vec();
    crate::db::tx::with_immediate(pool, move |tx| {
        Box::pin(async move {
            sqlx::query("DELETE FROM cashier_roles WHERE fiscal_number = ?")
                .bind(&fiscal_number)
                .execute(&mut **tx)
                .await?;
            for role in &roles {
                sqlx::query(
                    "INSERT INTO cashier_roles \
                     (fiscal_number, cashier_id, senior, dps_status, matched_by, refreshed_at) \
                     VALUES (?, ?, ?, ?, ?, ?)",
                )
                .bind(&fiscal_number)
                .bind(&role.cashier_id)
                .bind(i64::from(role.senior))
                .bind(role.dps_status)
                .bind(&role.matched_by)
                .bind(&role.refreshed_at)
                .execute(&mut **tx)
                .await?;
            }
            Ok::<(), anyhow::Error>(())
        })
    })
    .await
}

/// The cached roles of a register, by cashier.
pub async fn list(pool: &SqlitePool, fiscal_number: &str) -> sqlx::Result<Vec<CashierRole>> {
    let rows: Vec<(String, String, i64, Option<i64>, String, String)> = sqlx::query_as(
        "SELECT fiscal_number, cashier_id, senior, dps_status, matched_by, refreshed_at \
         FROM cashier_roles WHERE fiscal_number = ? ORDER BY cashier_id",
    )
    .bind(fiscal_number)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(
            |(fiscal_number, cashier_id, senior, dps_status, matched_by, refreshed_at)| {
                CashierRole {
                    fiscal_number,
                    cashier_id,
                    senior: senior == 1,
                    dps_status,
                    matched_by,
                    refreshed_at,
                }
            },
        )
        .collect())
}
