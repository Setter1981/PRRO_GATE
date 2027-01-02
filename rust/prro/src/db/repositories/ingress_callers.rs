//! Repository for `ingress_caller_settings` and `caller_keys` (MAIN database, `migrations/061`): who
//! may call a register's listener.
//!
//! What they mean for a request is decided in ONE place, `runtime::ingress::callers`; where a listener
//! answers — in `runtime::page_listeners`. Written by the actions of `admin_w4_z0` only, inside their
//! `BEGIN IMMEDIATE` transaction with the audit row.

use std::collections::{HashMap, HashSet};

use sqlx::{Sqlite, SqlitePool};

use crate::db::tx::WriteTxConn;

/// How many of a register's keys may be live at a time (one per calling program, and room for a
/// change of a key without a stop).
pub const MAX_LIVE_KEYS: usize = 8;

/// Who may call a register's listener. No row — the default: this computer only, no key, no page.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CallerSettings {
    /// The listener answers on the network too.
    pub accept_network: bool,
    /// A key is required also on a listener of this computer only.
    pub key_required: bool,
    /// The origins of the web pages that may call, in the form `callers::origin_form` gives.
    pub allowed_origins: Vec<String>,
    /// The listener speaks HTTPS (`runtime::ingress::tls`); never instead of a key.
    pub tls: bool,
}

impl CallerSettings {
    /// Whether the listener asks every caller for a key: by its settings, never by where the
    /// caller is — a layer in front of the gateway makes every caller look local.
    pub fn asks_for_a_key(&self) -> bool {
        self.accept_network || self.key_required
    }
}

/// The settings in force of `fiscal_number`, on a pool or inside a transaction. A list of origins
/// that is no list of texts (nobody's action writes one) allows no page.
pub async fn settings<'e, E>(executor: E, fiscal_number: &str) -> sqlx::Result<CallerSettings>
where
    E: sqlx::Executor<'e, Database = Sqlite>,
{
    let row: Option<(bool, bool, String, bool)> = sqlx::query_as(
        "SELECT accept_network, key_required, allowed_origins, tls FROM ingress_caller_settings \
         WHERE fiscal_number = ?",
    )
    .bind(fiscal_number)
    .fetch_optional(executor)
    .await?;
    Ok(row
        .map(
            |(accept_network, key_required, allowed_origins, tls)| CallerSettings {
                accept_network,
                key_required,
                allowed_origins: serde_json::from_str(&allowed_origins).unwrap_or_default(),
                tls,
            },
        )
        .unwrap_or_default())
}

/// The registers whose listener answers on the network.
pub async fn network_registers(pool: &SqlitePool) -> sqlx::Result<HashSet<String>> {
    let rows: Vec<String> = sqlx::query_scalar(
        "SELECT fiscal_number FROM ingress_caller_settings WHERE accept_network = 1",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().collect())
}

/// The registers whose listener speaks HTTPS.
pub async fn tls_registers(pool: &SqlitePool) -> sqlx::Result<HashSet<String>> {
    let rows: Vec<String> =
        sqlx::query_scalar("SELECT fiscal_number FROM ingress_caller_settings WHERE tls = 1")
            .fetch_all(pool)
            .await?;
    Ok(rows.into_iter().collect())
}

/// When each register's settings were last written.
pub async fn written_at(pool: &SqlitePool) -> sqlx::Result<HashMap<String, String>> {
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT fiscal_number, updated_at FROM ingress_caller_settings")
            .fetch_all(pool)
            .await?;
    Ok(rows.into_iter().collect())
}

/// Write the register's settings (one statement, in the caller's write transaction).
pub async fn upsert_settings(
    tx: &mut WriteTxConn<'_>,
    fiscal_number: &str,
    settings: &CallerSettings,
    updated_at: &str,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO ingress_caller_settings \
         (fiscal_number, accept_network, key_required, allowed_origins, tls, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?) \
         ON CONFLICT (fiscal_number) DO UPDATE SET accept_network = excluded.accept_network, \
         key_required = excluded.key_required, allowed_origins = excluded.allowed_origins, \
         tls = excluded.tls, updated_at = excluded.updated_at",
    )
    .bind(fiscal_number)
    .bind(settings.accept_network)
    .bind(settings.key_required)
    .bind(serde_json::json!(settings.allowed_origins).to_string())
    .bind(settings.tls)
    .bind(updated_at)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// A caller's key as it is shown: never the key, nor its hash.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct CallerKey {
    pub key_id: String,
    pub label: String,
    pub created_at: String,
    /// `None` — the key is live.
    pub revoked_at: Option<String>,
}

/// The register's keys, live and revoked, in the order they were made.
pub async fn list_keys(pool: &SqlitePool, fiscal_number: &str) -> sqlx::Result<Vec<CallerKey>> {
    sqlx::query_as(
        "SELECT key_id, label, created_at, revoked_at FROM caller_keys \
         WHERE fiscal_number = ? ORDER BY rowid",
    )
    .bind(fiscal_number)
    .fetch_all(pool)
    .await
}

/// The hashes of the register's OWN live keys, on a pool or inside a transaction.
pub async fn live_key_hashes<'e, E>(executor: E, fiscal_number: &str) -> sqlx::Result<Vec<String>>
where
    E: sqlx::Executor<'e, Database = Sqlite>,
{
    sqlx::query_scalar(
        "SELECT key_sha256 FROM caller_keys WHERE fiscal_number = ? AND revoked_at IS NULL",
    )
    .bind(fiscal_number)
    .fetch_all(executor)
    .await
}

/// Add a key and return its id: `k` and the register's next number. A revoked key keeps its row, so
/// an id is never given twice.
pub async fn insert_key(
    tx: &mut WriteTxConn<'_>,
    fiscal_number: &str,
    label: &str,
    key_sha256: &str,
    created_at: &str,
) -> sqlx::Result<String> {
    let made: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM caller_keys WHERE fiscal_number = ?")
        .bind(fiscal_number)
        .fetch_one(&mut **tx)
        .await?;
    let key_id = format!("k{}", made + 1);
    sqlx::query(
        "INSERT INTO caller_keys (fiscal_number, key_id, label, key_sha256, created_at) \
         VALUES (?, ?, ?, ?, ?)",
    )
    .bind(fiscal_number)
    .bind(&key_id)
    .bind(label)
    .bind(key_sha256)
    .bind(created_at)
    .execute(&mut **tx)
    .await?;
    Ok(key_id)
}

/// Revoke a live key; returns its label. `None` — the register has no such live key.
pub async fn revoke_key(
    tx: &mut WriteTxConn<'_>,
    fiscal_number: &str,
    key_id: &str,
    revoked_at: &str,
) -> sqlx::Result<Option<String>> {
    sqlx::query_scalar(
        "UPDATE caller_keys SET revoked_at = ? \
         WHERE fiscal_number = ? AND key_id = ? AND revoked_at IS NULL RETURNING label",
    )
    .bind(revoked_at)
    .bind(fiscal_number)
    .bind(key_id)
    .fetch_optional(&mut **tx)
    .await
}
