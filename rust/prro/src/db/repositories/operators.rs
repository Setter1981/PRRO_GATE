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
//! primary and its senior cashier; every later one is additional. [`insert`] decides
//! that inside one statement, so callers never pass the flag and cannot get it wrong.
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
/// The two legal roles of an operator (operator ruling 2026-12-06). Stored by
/// migration 022; the rules that depend on it (who may close another's shift, who may
/// do cash in / cash out) are slice P2.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OperatorRole {
    Cashier,
    Senior,
}

impl OperatorRole {
    pub fn as_str(self) -> &'static str {
        match self {
            OperatorRole::Cashier => "CASHIER",
            OperatorRole::Senior => "SENIOR",
        }
    }

    pub fn from_sql_str(s: &str) -> Option<Self> {
        match s {
            "CASHIER" => Some(OperatorRole::Cashier),
            "SENIOR" => Some(OperatorRole::Senior),
            _ => None,
        }
    }
}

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
    pub role: OperatorRole,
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
            .field("role", &self.role)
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

    /// A stored `role` is not one of the values the 022 CHECK allows — the
    /// row was written by something other than this repository.
    #[error("operators row {id} carries an unknown role")]
    UnknownRole { id: i64 },

    /// Any other sqlx error (IO, type, etc.).  Boxed via `#[from]`.
    #[error("database error: {0}")]
    Db(#[from] sqlx::Error),
}

/// Insert a new operator row.  `is_active` defaults to 1 (active) per
/// migration 020 DDL.  Returns [`OperatorsRepoError::DuplicateActive`]
/// when the partial unique index rejects a second active row for the
/// same fiscal_number.
pub async fn insert(pool: &SqlitePool, new: &NewOperator) -> Result<(), OperatorsRepoError> {
    insert_with_role(pool, new, OperatorRole::Cashier).await
}

/// Insert an operator, giving it `additional_role` if the register already has an active
/// operator.
///
/// The FIRST active operator of a fiscal_number is always its primary and its senior
/// cashier, whatever `additional_role` says (operator ruling: the primary is normally
/// the senior). Both facts are derived inside the INSERT itself, so "is there already an
/// active operator" and the write cannot disagree.
pub async fn insert_with_role(
    pool: &SqlitePool,
    new: &NewOperator,
    additional_role: OperatorRole,
) -> Result<(), OperatorsRepoError> {
    let result = sqlx::query(
        "INSERT INTO operators \
            (operator_id, fiscal_number, name, key_path, key_pass_enc, is_primary, role) \
         SELECT ?1, ?2, ?3, ?4, ?5, \
                CASE WHEN EXISTS (SELECT 1 FROM operators \
                                   WHERE fiscal_number = ?2 AND is_active = 1) \
                     THEN 0 ELSE 1 END, \
                CASE WHEN EXISTS (SELECT 1 FROM operators \
                                   WHERE fiscal_number = ?2 AND is_active = 1) \
                     THEN ?6 ELSE 'SENIOR' END",
    )
    .bind(&new.operator_id)
    .bind(&new.fiscal_number)
    .bind(&new.name)
    .bind(&new.key_path)
    .bind(&new.key_pass_enc)
    .bind(additional_role.as_str())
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
                key_pass_enc, is_active, created_at, is_primary, role \
         FROM operators \
         WHERE fiscal_number = ? AND is_active = 1 AND is_primary = 1 \
         LIMIT 1",
    )
    .bind(fn_id)
    .fetch_optional(pool)
    .await?;
    row.map(TryInto::try_into).transpose()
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
                key_pass_enc, is_active, created_at, is_primary, role \
         FROM operators \
         WHERE fiscal_number = ? AND operator_id = ? AND is_active = 1 \
         LIMIT 1",
    )
    .bind(fn_id)
    .bind(operator_id)
    .fetch_optional(pool)
    .await?;
    row.map(TryInto::try_into).transpose()
}

/// List every operator row regardless of `is_active`.  Ordering is
/// unspecified at the SQL layer; callers must sort if order matters.
pub async fn list_all(pool: &SqlitePool) -> Result<Vec<OperatorRow>, OperatorsRepoError> {
    let rows = sqlx::query_as::<_, OperatorRowRaw>(
        "SELECT id, operator_id, fiscal_number, name, key_path, \
                key_pass_enc, is_active, created_at, is_primary, role \
         FROM operators \
         ORDER BY id",
    )
    .fetch_all(pool)
    .await?;
    rows.into_iter().map(TryInto::try_into).collect()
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
    role: String,
}

impl TryFrom<OperatorRowRaw> for OperatorRow {
    type Error = OperatorsRepoError;

    fn try_from(r: OperatorRowRaw) -> Result<Self, Self::Error> {
        let role = OperatorRole::from_sql_str(&r.role)
            .ok_or(OperatorsRepoError::UnknownRole { id: r.id })?;
        Ok(Self {
            id: r.id,
            operator_id: r.operator_id,
            fiscal_number: r.fiscal_number,
            name: r.name,
            key_path: r.key_path,
            key_pass_enc: r.key_pass_enc,
            is_active: r.is_active != 0,
            created_at: r.created_at,
            is_primary: r.is_primary != 0,
            role,
        })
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
