//! W2 PR-B — repository for `operators` table (cashier EDS-key registry).
//!
//! Lives in the **secure** SQLite pool (`var/secure.db` per
//! `DatabaseCfg.secure_db_path`), distinct from the main ledger.  See
//! `migrations_secure/020_operators.sql` for the DDL.
//!
//! Repo policy mirrors the M1 reference shape (see
//! `fiscal_number_config.rs`): typed input struct on INSERT, typed
//! errors on conflict, plain `sqlx::query()` runtime-bound for ergonomic
//! BLOB binding (compile-time `sqlx::query!` is not applied here because
//! the secure pool is opened from a separate migration directory which
//! sqlx's `prepare`-based offline cache does not currently span).
//!
//! ## Several operators per register (migration 022)
//!
//! A register has one PRIMARY operator and any number of additional ones, each with
//! their own key. The FIRST active operator inserted for a fiscal_number becomes its
//! primary; every later one is additional. [`insert`] decides that inside one statement,
//! so callers never pass the flag and cannot get it wrong.
//!
//! There is no role here. Cashier vs senior cashier is fixed when the register's form
//! 5-ПРРО is filed and is reported by DPS per operator; caching it is slice P2.
//!
//! ## Typed-error contract
//!
//! `insert` distinguishes the structural "this cashier is already active on this
//! fiscal_number" violation (caught by the partial unique index
//! `operators_active_op_fn_uidx`) from generic database errors so callers
//! (admin CLI, bindings registry) can render an operator-friendly
//! message rather than leaking raw sqlite text.

use sqlx::SqlitePool;
use thiserror::Error;

/// Snapshot of an `operators` row.
///
/// `Debug` is **hand-written, not derived (RS-1 F2, 2026-05-30):** the row
/// carries `operator_id` (cashier INN = PII), `name` (cashier identity), and
/// `key_pass_enc` (the key password under reversible [`Coding`] encoding).
/// Only `audit_log` may carry those values — a `tracing::debug!(?row)` must
/// never leak the INN or recoverable password material.
///
/// [`Coding`]: crate::runtime::coding::Coding
#[derive(Clone, PartialEq)]
pub struct OperatorRow {
    pub id: i64,
    pub operator_id: String,
    pub fiscal_number: String,
    pub name: String,
    pub key_path: String,
    pub key_pass_enc: Vec<u8>,
    pub is_active: bool,
    pub created_at: String,
    /// The register's primary operator: signs whatever no cashier is named for.
    pub is_primary: bool,
}

impl std::fmt::Debug for OperatorRow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OperatorRow")
            .field("id", &self.id)
            .field("operator_id", &"<redacted>")
            .field("fiscal_number", &self.fiscal_number)
            .field("name", &"<redacted>")
            .field("key_path", &self.key_path)
            .field("key_pass_enc", &"<redacted>")
            .field("is_active", &self.is_active)
            .field("created_at", &self.created_at)
            .field("is_primary", &self.is_primary)
            .finish()
    }
}

/// Payload for [`insert`].  `is_active` is intentionally not exposed —
/// every fresh row starts active; rotation is a future-PR concern.
///
/// `Debug` is hand-written for the same reason as [`OperatorRow`] (redacts the
/// INN, cashier name, and reversibly-encoded password).
#[derive(Clone)]
pub struct NewOperator {
    pub operator_id: String,
    pub fiscal_number: String,
    pub name: String,
    pub key_path: String,
    pub key_pass_enc: Vec<u8>,
}

impl std::fmt::Debug for NewOperator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NewOperator")
            .field("operator_id", &"<redacted>")
            .field("fiscal_number", &self.fiscal_number)
            .field("name", &"<redacted>")
            .field("key_path", &self.key_path)
            .field("key_pass_enc", &"<redacted>")
            .finish()
    }
}

/// Typed errors surfaced by the repository.
#[derive(Debug, Error)]
pub enum OperatorsRepoError {
    /// Caught by the partial unique index `operators_active_op_fn_uidx`
    /// (migration 022): THIS cashier (`operator_id`) is already active on
    /// this fiscal_number.  A different cashier on the same register is not
    /// a duplicate — it is an additional operator.  Carries the FN (never
    /// the INN) so the CLI can render a deterministic message.
    #[error("this cashier is already active on fiscal_number {0}")]
    DuplicateActive(String),

    /// Any other sqlx error (IO, type, etc.).  Boxed via `#[from]`.
    #[error("database error: {0}")]
    Db(#[from] sqlx::Error),
}

/// Insert a new operator row.  `is_active` defaults to 1 (active) per
/// migration 020 DDL.  Returns [`OperatorsRepoError::DuplicateActive`]
/// when the partial unique index rejects a second active row for the
/// same fiscal_number.
pub async fn insert(pool: &SqlitePool, new: &NewOperator) -> Result<(), OperatorsRepoError> {
    // The FIRST active operator of a fiscal_number is its primary. Derived inside the
    // INSERT itself, so "is there already an active operator" and the write cannot disagree.
    let result = sqlx::query(
        "INSERT INTO operators \
            (operator_id, fiscal_number, name, key_path, key_pass_enc, is_primary) \
         SELECT ?1, ?2, ?3, ?4, ?5, \
                CASE WHEN EXISTS (SELECT 1 FROM operators \
                                   WHERE fiscal_number = ?2 AND is_active = 1) \
                     THEN 0 ELSE 1 END",
    )
    .bind(&new.operator_id)
    .bind(&new.fiscal_number)
    .bind(&new.name)
    .bind(&new.key_path)
    .bind(&new.key_pass_enc)
    .execute(pool)
    .await;

    match result {
        Ok(_) => Ok(()),
        Err(e) if is_unique_violation(&e) => Err(OperatorsRepoError::DuplicateActive(
            new.fiscal_number.clone(),
        )),
        Err(e) => Err(OperatorsRepoError::Db(e)),
    }
}

/// Find the currently-active operator row for a given fiscal_number.
/// Returns `None` if no row matches (either no cashier ever registered
/// or all historical rows are `is_active = 0`).
pub async fn find_by_fiscal_number(
    pool: &SqlitePool,
    fn_id: &str,
) -> Result<Option<OperatorRow>, OperatorsRepoError> {
    let row = sqlx::query_as::<_, OperatorRowRaw>(
        "SELECT id, operator_id, fiscal_number, name, key_path, \
                key_pass_enc, is_active, created_at, is_primary \
         FROM operators \
         WHERE fiscal_number = ? AND is_active = 1 AND is_primary = 1 \
         LIMIT 1",
    )
    .bind(fn_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(Into::into))
}

/// The active row of ONE cashier on a register, if any. Used to refuse registering the
/// same cashier twice before any side effect.
pub async fn find_active_operator(
    pool: &SqlitePool,
    fn_id: &str,
    operator_id: &str,
) -> Result<Option<OperatorRow>, OperatorsRepoError> {
    let row = sqlx::query_as::<_, OperatorRowRaw>(
        "SELECT id, operator_id, fiscal_number, name, key_path, \
                key_pass_enc, is_active, created_at, is_primary \
         FROM operators \
         WHERE fiscal_number = ? AND operator_id = ? AND is_active = 1 \
         LIMIT 1",
    )
    .bind(fn_id)
    .bind(operator_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(Into::into))
}

/// Point an ACTIVE operator row at another key file. Returns whether a row was changed
/// (`false`: no active row with this `id`). Only `key_path` moves — the cashier, the register
/// and the stored password stay what they are.
pub async fn set_key_path(
    pool: &SqlitePool,
    id: i64,
    key_path: &str,
) -> Result<bool, OperatorsRepoError> {
    let changed = sqlx::query("UPDATE operators SET key_path = ? WHERE id = ? AND is_active = 1")
        .bind(key_path)
        .bind(id)
        .execute(pool)
        .await?
        .rows_affected();
    Ok(changed == 1)
}

/// List every operator row regardless of `is_active`.  Ordering is
/// unspecified at the SQL layer; callers must sort if order matters.
pub async fn list_all(pool: &SqlitePool) -> Result<Vec<OperatorRow>, OperatorsRepoError> {
    let rows = sqlx::query_as::<_, OperatorRowRaw>(
        "SELECT id, operator_id, fiscal_number, name, key_path, \
                key_pass_enc, is_active, created_at, is_primary \
         FROM operators \
         ORDER BY id",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(Into::into).collect())
}

// ─────────────── the staged NEXT key (migration 047, `crate::cashier_keys`) ───────────────

/// A cashier's key staged to replace the current one at the next switch.
///
/// `Debug` is hand-written: `key_pass_enc` is the password under reversible encoding.
#[derive(Clone, PartialEq)]
pub struct StagedKey {
    pub key_path: String,
    pub key_pass_enc: Vec<u8>,
    /// RFC 3339 UTC.
    pub staged_at: String,
    /// RFC 3339 UTC, as read at staging; `None` when the loader gave no date (tests).
    pub valid_to: Option<String>,
    /// Why the last switch attempt could not load it; `None` — no failed attempt.
    pub problem: Option<String>,
}

impl std::fmt::Debug for StagedKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StagedKey")
            .field("key_path", &self.key_path)
            .field("key_pass_enc", &"<redacted>")
            .field("staged_at", &self.staged_at)
            .field("valid_to", &self.valid_to)
            .field("problem", &self.problem)
            .finish()
    }
}

#[derive(sqlx::FromRow)]
struct StagedKeyRaw {
    next_key_path: Option<String>,
    next_key_pass_enc: Option<Vec<u8>>,
    next_staged_at: Option<String>,
    next_valid_to: Option<String>,
    next_problem: Option<String>,
}

impl StagedKeyRaw {
    fn into_staged(self) -> Option<StagedKey> {
        Some(StagedKey {
            key_path: self.next_key_path?,
            key_pass_enc: self.next_key_pass_enc?,
            staged_at: self.next_staged_at?,
            valid_to: self.next_valid_to,
            problem: self.next_problem,
        })
    }
}

/// The key staged on the ACTIVE row `id`, if any.
pub async fn staged_key(
    pool: &SqlitePool,
    id: i64,
) -> Result<Option<StagedKey>, OperatorsRepoError> {
    let raw = sqlx::query_as::<_, StagedKeyRaw>(
        "SELECT next_key_path, next_key_pass_enc, next_staged_at, next_valid_to, next_problem \
         FROM operators WHERE id = ? AND is_active = 1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    Ok(raw.and_then(StagedKeyRaw::into_staged))
}

/// Stage `key_path` / `key_pass_enc` as the next key of the ACTIVE row `id`, replacing any
/// key staged before (and its problem). Returns whether a row was changed (`false`: no
/// active row with this `id`).
pub async fn stage_next_key(
    pool: &SqlitePool,
    id: i64,
    key_path: &str,
    key_pass_enc: &[u8],
    staged_at: &str,
    valid_to: Option<&str>,
) -> Result<bool, OperatorsRepoError> {
    let changed = sqlx::query(
        "UPDATE operators SET next_key_path = ?, next_key_pass_enc = ?, next_staged_at = ?, \
                next_valid_to = ?, next_problem = NULL \
         WHERE id = ? AND is_active = 1",
    )
    .bind(key_path)
    .bind(key_pass_enc)
    .bind(staged_at)
    .bind(valid_to)
    .bind(id)
    .execute(pool)
    .await?
    .rows_affected();
    Ok(changed == 1)
}

/// Record (or clear) why the staged key of the active row `id` could not be switched to.
pub async fn set_next_problem(
    pool: &SqlitePool,
    id: i64,
    problem: Option<&str>,
) -> Result<bool, OperatorsRepoError> {
    let changed = sqlx::query(
        "UPDATE operators SET next_problem = ? \
         WHERE id = ? AND is_active = 1 AND next_key_path IS NOT NULL",
    )
    .bind(problem)
    .bind(id)
    .execute(pool)
    .await?
    .rows_affected();
    Ok(changed == 1)
}

/// Every ACTIVE row that has a staged key, with it, in `id` order.
pub async fn list_staged(
    pool: &SqlitePool,
) -> Result<Vec<(OperatorRow, StagedKey)>, OperatorsRepoError> {
    let ids: Vec<i64> = sqlx::query_scalar(
        "SELECT id FROM operators WHERE is_active = 1 AND next_key_path IS NOT NULL ORDER BY id",
    )
    .fetch_all(pool)
    .await?;
    let mut out = Vec::with_capacity(ids.len());
    for id in ids {
        let row = sqlx::query_as::<_, OperatorRowRaw>(
            "SELECT id, operator_id, fiscal_number, name, key_path, \
                    key_pass_enc, is_active, created_at, is_primary \
             FROM operators WHERE id = ? AND is_active = 1",
        )
        .bind(id)
        .fetch_optional(pool)
        .await?;
        if let (Some(row), Some(staged)) = (row, staged_key(pool, id).await?) {
            out.push((row.into(), staged));
        }
    }
    Ok(out)
}

/// THE switch, in one `BEGIN IMMEDIATE` transaction of the secure database: the active row
/// `id` — only while the key staged on it is still exactly `expected` (path and encoded
/// password: the key the caller loaded and checked) — is deactivated, its staged columns
/// cleared, and a new ACTIVE row is inserted for the same cashier, register, name and primary
/// flag with the staged key. Returns the new row's id, or `None` when nothing was switched
/// (the row is no longer active, or another key is staged on it now).
///
/// No crypto, no file and no network inside: the caller has loaded the key before.
pub async fn switch_to_next_key(
    pool: &SqlitePool,
    id: i64,
    expected: &StagedKey,
) -> Result<Option<i64>, OperatorsRepoError> {
    let path = expected.key_path.clone();
    let pass = expected.key_pass_enc.clone();
    let result = crate::db::tx::with_immediate(pool, move |tx| {
        Box::pin(async move {
            let row: Option<(String, String, String, i64)> = sqlx::query_as(
                "SELECT operator_id, fiscal_number, name, is_primary FROM operators \
                 WHERE id = ? AND is_active = 1 AND next_key_path = ? AND next_key_pass_enc = ?",
            )
            .bind(id)
            .bind(&path)
            .bind(&pass)
            .fetch_optional(&mut **tx)
            .await?;
            let Some((operator_id, fiscal_number, name, is_primary)) = row else {
                return Ok(None);
            };
            sqlx::query(
                "UPDATE operators SET is_active = 0, next_key_path = NULL, \
                        next_key_pass_enc = NULL, next_staged_at = NULL, next_valid_to = NULL, \
                        next_problem = NULL \
                 WHERE id = ? AND is_active = 1",
            )
            .bind(id)
            .execute(&mut **tx)
            .await?;
            // A primary change staged for him goes with him to the new row.
            let next_primary: i64 =
                sqlx::query_scalar("SELECT next_primary FROM operators WHERE id = ?")
                    .bind(id)
                    .fetch_one(&mut **tx)
                    .await?;
            sqlx::query("UPDATE operators SET next_primary = 0 WHERE id = ?")
                .bind(id)
                .execute(&mut **tx)
                .await?;
            let new_id = sqlx::query(
                "INSERT INTO operators \
                    (operator_id, fiscal_number, name, key_path, key_pass_enc, is_primary, \
                     next_primary) \
                 VALUES (?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(&operator_id)
            .bind(&fiscal_number)
            .bind(&name)
            .bind(&path)
            .bind(&pass)
            .bind(is_primary)
            .bind(next_primary)
            .execute(&mut **tx)
            .await?
            .last_insert_rowid();
            Ok(Some(new_id))
        })
    })
    .await;
    result.map_err(|e| match e.downcast::<sqlx::Error>() {
        Ok(db) => OperatorsRepoError::Db(db),
        Err(other) => OperatorsRepoError::Db(sqlx::Error::Protocol(other.to_string())),
    })
}

// ─────────────── the register's NEXT primary (migration 047) ───────────────

fn tx_error(e: anyhow::Error) -> OperatorsRepoError {
    match e.downcast::<sqlx::Error>() {
        Ok(db) => OperatorsRepoError::Db(db),
        Err(other) => OperatorsRepoError::Db(sqlx::Error::Protocol(other.to_string())),
    }
}

/// The active row staged to become the primary of `fiscal_number`: `(id, operator_id)`.
pub async fn staged_primary(
    pool: &SqlitePool,
    fiscal_number: &str,
) -> Result<Option<(i64, String)>, OperatorsRepoError> {
    Ok(sqlx::query_as(
        "SELECT id, operator_id FROM operators \
         WHERE fiscal_number = ? AND is_active = 1 AND next_primary = 1",
    )
    .bind(fiscal_number)
    .fetch_optional(pool)
    .await?)
}

/// Every register with a staged primary change, in order.
pub async fn registers_with_staged_primary(
    pool: &SqlitePool,
) -> Result<Vec<String>, OperatorsRepoError> {
    Ok(sqlx::query_scalar(
        "SELECT DISTINCT fiscal_number FROM operators \
         WHERE is_active = 1 AND next_primary = 1 ORDER BY fiscal_number",
    )
    .fetch_all(pool)
    .await?)
}

/// Stage the ACTIVE row `id` of `fiscal_number` as its next primary (replacing any other
/// staged one), in one transaction. Returns whether the row was staged.
pub async fn stage_primary(
    pool: &SqlitePool,
    fiscal_number: &str,
    id: i64,
) -> Result<bool, OperatorsRepoError> {
    let fiscal_number = fiscal_number.to_string();
    crate::db::tx::with_immediate(pool, move |tx| {
        Box::pin(async move {
            sqlx::query("UPDATE operators SET next_primary = 0 WHERE fiscal_number = ?")
                .bind(&fiscal_number)
                .execute(&mut **tx)
                .await?;
            let n = sqlx::query(
                "UPDATE operators SET next_primary = 1 \
                 WHERE id = ? AND fiscal_number = ? AND is_active = 1 AND is_primary = 0",
            )
            .bind(id)
            .bind(&fiscal_number)
            .execute(&mut **tx)
            .await?
            .rows_affected();
            if n != 1 {
                anyhow::bail!("the cashier is no longer an active non-primary operator");
            }
            Ok(true)
        })
    })
    .await
    .map_err(tx_error)
}

/// Cancel the staged primary change of `fiscal_number`. Returns whether one was staged.
pub async fn cancel_staged_primary(
    pool: &SqlitePool,
    fiscal_number: &str,
) -> Result<bool, OperatorsRepoError> {
    let n = sqlx::query(
        "UPDATE operators SET next_primary = 0 \
         WHERE fiscal_number = ? AND is_active = 1 AND next_primary = 1",
    )
    .bind(fiscal_number)
    .execute(pool)
    .await?
    .rows_affected();
    Ok(n > 0)
}

/// Make the ACTIVE row `id` the primary of `fiscal_number` now, in one transaction: the
/// current primary steps down, any staged change is cleared. Returns the previous primary's
/// `operator_id`, or `None` when nothing was changed (the row is not an active non-primary
/// operator of the register).
pub async fn set_primary_now(
    pool: &SqlitePool,
    fiscal_number: &str,
    id: i64,
) -> Result<Option<String>, OperatorsRepoError> {
    let fiscal_number = fiscal_number.to_string();
    crate::db::tx::with_immediate(pool, move |tx| {
        Box::pin(async move {
            let target: Option<i64> = sqlx::query_scalar(
                "SELECT id FROM operators \
                 WHERE id = ? AND fiscal_number = ? AND is_active = 1 AND is_primary = 0",
            )
            .bind(id)
            .bind(&fiscal_number)
            .fetch_optional(&mut **tx)
            .await?;
            if target.is_none() {
                return Ok(None);
            }
            let previous: Option<String> = sqlx::query_scalar(
                "SELECT operator_id FROM operators \
                 WHERE fiscal_number = ? AND is_active = 1 AND is_primary = 1",
            )
            .bind(&fiscal_number)
            .fetch_optional(&mut **tx)
            .await?;
            sqlx::query(
                "UPDATE operators SET is_primary = 0, next_primary = 0 \
                 WHERE fiscal_number = ? AND is_active = 1",
            )
            .bind(&fiscal_number)
            .execute(&mut **tx)
            .await?;
            sqlx::query("UPDATE operators SET is_primary = 1 WHERE id = ?")
                .bind(id)
                .execute(&mut **tx)
                .await?;
            Ok(Some(previous.unwrap_or_default()))
        })
    })
    .await
    .map_err(tx_error)
}

/// Deactivate the ACTIVE row `id` (kept as history, its staged key cleared) and, when
/// `promote` names another active row of the same register, make that one the primary — in
/// one `BEGIN IMMEDIATE` transaction. Returns whether the row was deactivated.
pub async fn deactivate(
    pool: &SqlitePool,
    id: i64,
    promote: Option<i64>,
) -> Result<bool, OperatorsRepoError> {
    let result = crate::db::tx::with_immediate(pool, move |tx| {
        Box::pin(async move {
            let done = sqlx::query(
                "UPDATE operators SET is_active = 0, next_key_path = NULL, \
                        next_key_pass_enc = NULL, next_staged_at = NULL, next_valid_to = NULL, \
                        next_problem = NULL \
                 WHERE id = ? AND is_active = 1",
            )
            .bind(id)
            .execute(&mut **tx)
            .await?
            .rows_affected();
            if done != 1 {
                return Ok(false);
            }
            if let Some(other) = promote {
                // Promoted, he no longer waits to become the primary: a change staged for
                // him is done (PRRO_GATE-0b3).
                let promoted = sqlx::query(
                    "UPDATE operators SET is_primary = 1, next_primary = 0 \
                     WHERE id = ? AND is_active = 1 AND fiscal_number = \
                           (SELECT fiscal_number FROM operators WHERE id = ?)",
                )
                .bind(other)
                .bind(id)
                .execute(&mut **tx)
                .await?
                .rows_affected();
                if promoted != 1 {
                    anyhow::bail!("the cashier to become primary is no longer active");
                }
            }
            Ok(true)
        })
    })
    .await;
    result.map_err(|e| match e.downcast::<sqlx::Error>() {
        Ok(db) => OperatorsRepoError::Db(db),
        Err(other) => OperatorsRepoError::Db(sqlx::Error::Protocol(other.to_string())),
    })
}

/// Raw sqlx row → `OperatorRow` conversion intermediate.  `is_active`
/// arrives as `i64`; convert to `bool` at the boundary.
#[derive(sqlx::FromRow)]
struct OperatorRowRaw {
    id: i64,
    operator_id: String,
    fiscal_number: String,
    name: String,
    key_path: String,
    key_pass_enc: Vec<u8>,
    is_active: i64,
    created_at: String,
    is_primary: i64,
}

impl From<OperatorRowRaw> for OperatorRow {
    fn from(r: OperatorRowRaw) -> Self {
        Self {
            id: r.id,
            operator_id: r.operator_id,
            fiscal_number: r.fiscal_number,
            name: r.name,
            key_path: r.key_path,
            key_pass_enc: r.key_pass_enc,
            is_active: r.is_active != 0,
            created_at: r.created_at,
            is_primary: r.is_primary != 0,
        }
    }
}

/// Distinguish a sqlite UNIQUE constraint violation from other database
/// errors.  Used to map the partial-unique-index hit on
/// `(fiscal_number, is_active=1)` to [`OperatorsRepoError::DuplicateActive`].
///
/// Delegates to sqlx 0.8's typed [`sqlx::error::DatabaseError::is_unique_violation`]
/// rather than parsing extended-code strings — the typed API maps both
/// `SQLITE_CONSTRAINT_UNIQUE` (2067) and `SQLITE_CONSTRAINT_PRIMARYKEY`
/// (1555) to `ErrorKind::UniqueViolation`.  This module previously only
/// expected the UNIQUE flavor; the PRIMARYKEY case is also benign in
/// our schema (the surrogate `id INTEGER PRIMARY KEY` auto-allocates,
/// so a PK collision would itself be a "duplicate cashier" semantically).
fn is_unique_violation(e: &sqlx::Error) -> bool {
    matches!(e, sqlx::Error::Database(db) if db.is_unique_violation())
}
