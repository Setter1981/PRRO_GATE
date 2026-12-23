//! Repository for `register_listeners` (MAIN database, `migrations/058`): the listeners made on
//! the settings page, at most one per register.
//!
//! What the rows mean beside the config file's listeners is decided in ONE place,
//! `runtime::page_listeners`. Written by [`upsert`] only, inside the caller's `BEGIN IMMEDIATE`
//! transaction (`admin_w4_z0::save_listener`, with its audit row).

use sqlx::SqlitePool;

use crate::db::tx::WriteTxConn;

/// The kind of listener the settings page makes, spelled as in the config file's `type`.
pub const KIND_REST_HTTP: &str = "rest_http";

/// One stored listener, as written (nothing here is checked against the config file).
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct RegisterListener {
    pub fiscal_number: String,
    pub kind: String,
    pub listen_addr: String,
    pub port: u16,
}

/// Every stored listener, by fiscal number.
pub async fn list_all(pool: &SqlitePool) -> sqlx::Result<Vec<RegisterListener>> {
    sqlx::query_as(
        "SELECT fiscal_number, kind, listen_addr, port FROM register_listeners \
         ORDER BY fiscal_number",
    )
    .fetch_all(pool)
    .await
}

/// Write the register's listener (one statement, in the caller's write transaction). Another
/// register's port is refused by the table (UNIQUE), as is an unknown register (foreign key).
pub async fn upsert(
    tx: &mut WriteTxConn<'_>,
    row: &RegisterListener,
    updated_at: &str,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO register_listeners (fiscal_number, kind, listen_addr, port, updated_at) \
         VALUES (?, ?, ?, ?, ?) \
         ON CONFLICT (fiscal_number) DO UPDATE SET kind = excluded.kind, \
         listen_addr = excluded.listen_addr, port = excluded.port, \
         updated_at = excluded.updated_at",
    )
    .bind(&row.fiscal_number)
    .bind(&row.kind)
    .bind(&row.listen_addr)
    .bind(row.port)
    .bind(updated_at)
    .execute(&mut **tx)
    .await?;
    Ok(())
}
