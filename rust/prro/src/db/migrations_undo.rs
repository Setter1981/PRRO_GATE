//! The way back for the databases' STRUCTURE: a reverse script per migration, the gate that
//! keeps every new migration covered, and the runner that applies the scripts (design
//! `update-way-back.md`, mechanism 1; slice A1).
//!
//! The operator's rule (2026-12-20): every release has a way back. The reverse of a structure
//! change puts the structure back; data that lived only in the new structure is not kept; every
//! document stays. Once a document was issued under a new program, the backup taken before its
//! install lacks documents the tax service holds — so the way back works on the LIVE database.
//!
//! Both chains, each with its own set ([`UndoSet::embedded_for`]): the main database
//! (`migrations/`, reverse scripts in `migrations-undo/`) and the secure database
//! (`migrations_secure/`, reverse scripts in `migrations_secure-undo/`).
//!
//! * The reverse scripts: `<version>_<name>.sql` in the chain's undo folder, the same file name
//!   as the migration each reverses, embedded at build time like the migrations (the same
//!   `sqlx::migrate!` file-name rule). `rust/prro/migrations-undo/README.md` holds the rules for
//!   whoever adds a migration to either chain.
//! * [`FLOOR_0_2_1`] / [`FLOOR_SECURE_0_2_1`]: each chain's migrations in release 0.2.1. No
//!   rollback goes below them, so they need no reverse script.
//! * [`IRREVERSIBLE`] / [`IRREVERSIBLE_SECURE`]: migrations above the floor that have no way
//!   back, each with its reason — one list per chain, as the versions of the two chains are
//!   separate numberings.
//! * [`gate`]: every migration above the floor has a reverse script or an IRREVERSIBLE entry —
//!   never both, never neither. A test runs it on both embedded sets, so a new migration without
//!   either fails the suite.
//! * [`undo_for_target`]: the runner — one for both: it is given the file and the set.
//!
//! Nothing in the running gateway calls the runner (slice A1): it is a database tool and knows
//! nothing about updates. Its caller — the rollback after confirmation, a later slice — writes
//! the log / audit line from what it returns.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use sqlx::migrate::{Migration, Migrator};
use sqlx::sqlite::{SqliteConnectOptions, SqliteConnection, SqliteSynchronous};
use sqlx::{Connection, Row};
use thiserror::Error;

use super::restore::DatabaseKind;

/// The exact SET of the main database's migration versions shipped in release 0.2.1 — the
/// first release that updates itself on a site, so the oldest program a rollback can return to.
///
/// Provenance: the repository at the commit of version 0.2.1 (`21d46d16`, "Version 0.2.1 for
/// the gateway and the tools shipped with it", #586 — the version bump of
/// `rust/prro/Cargo.toml`), `git ls-tree --name-only 21d46d16 rust/prro/migrations/`.
///
/// A set, not "everything up to 055": 003–024 were squashed into the baseline, 049 / 051 / 053
/// were unused or reserved in 0.2.1, and a later migration may still take one of those numbers —
/// it is then above the floor and needs its way back like any other (053, the detached shifts'
/// index, is the first: `migrations-undo/053_shifts_detached_closing.sql`).
pub const FLOOR_0_2_1: &[i64] = &[
    1, 2, 25, 26, 27, 28, 29, 30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 40, 41, 42, 43, 44, 45, 46,
    47, 48, 50, 52, 54, 55,
];

/// The exact SET of the secure database's migration versions shipped in release 0.2.1.
///
/// Provenance: as for [`FLOOR_0_2_1`], at `21d46d16`:
/// `git ls-tree --name-only 21d46d16 rust/prro/migrations_secure/` — `020_operators`,
/// `021_w4_z0_config_tables`, `022_operators_primary_role`, `043_ui_credentials`,
/// `047_operator_next_key`. Its own numbering: a free number of this chain (023, 044, …) taken
/// later is above this floor.
pub const FLOOR_SECURE_0_2_1: &[i64] = &[20, 21, 22, 43, 47];

/// Main-database migrations above the floor that have no way back: `(version, reason)`. Such a
/// migration makes its release IRREVERSIBLE (published only on the operator's separate word).
/// Empty today.
pub const IRREVERSIBLE: &[(i64, &str)] = &[];

/// The same for the secure database's chain. Empty today.
pub const IRREVERSIBLE_SECURE: &[(i64, &str)] = &[];

/// This program's migrations (the same set `db::open_pool` applies).
static MIGRATIONS: Migrator = sqlx::migrate!("./migrations");
/// The reverse scripts. Held as a `Migrator` only because that is how `sqlx::migrate!` embeds
/// a folder; it is never run as one — [`UndoSet::embedded_for`] hands out the scripts alone.
static REVERSE_SCRIPTS: Migrator = sqlx::migrate!("./migrations-undo");
/// The secure database's migrations (the same set `db::open_secure_pool` applies).
static SECURE_MIGRATIONS: Migrator = sqlx::migrate!("./migrations_secure");
/// The secure chain's reverse scripts (never run as a `Migrator` either).
static SECURE_REVERSE_SCRIPTS: Migrator = sqlx::migrate!("./migrations_secure-undo");

/// The 0.2.1 floor of `kind`'s chain: [`FLOOR_0_2_1`] or [`FLOOR_SECURE_0_2_1`].
pub fn floor_0_2_1(kind: DatabaseKind) -> &'static [i64] {
    match kind {
        DatabaseKind::Main => FLOOR_0_2_1,
        DatabaseKind::Secure => FLOOR_SECURE_0_2_1,
    }
}

/// The same wait as the gateway's pools (`db::open_pool`).
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// What the gate and the runner work from. The production values are
/// [`UndoSet::embedded_for`] each chain; tests build their own (made-up migrations and scripts).
///
/// A reverse script is held as an sqlx [`Migration`] (the type `sqlx::migrate!` embeds a folder
/// as): its `version` and `description` (the file name's part after the version, `_` read as a
/// space — sqlx's rule) name the migration it reverses, `sql` is the script.
#[derive(Debug, Clone)]
pub struct UndoSet {
    /// The forward migrations THIS program carries.
    pub migrations: Vec<Migration>,
    /// The reverse scripts.
    pub scripts: Vec<Migration>,
    /// Migrations with no way back, with the reason.
    pub irreversible: Vec<(i64, String)>,
}

impl UndoSet {
    /// The main database's set: [`UndoSet::embedded_for`] `DatabaseKind::Main`.
    pub fn embedded() -> Self {
        Self::embedded_for(DatabaseKind::Main)
    }

    /// The migrations, reverse scripts and IRREVERSIBLE list of `kind`'s chain compiled into
    /// this program.
    pub fn embedded_for(kind: DatabaseKind) -> Self {
        let (migrations, scripts, irreversible) = match kind {
            DatabaseKind::Main => (&MIGRATIONS, &REVERSE_SCRIPTS, IRREVERSIBLE),
            DatabaseKind::Secure => (
                &SECURE_MIGRATIONS,
                &SECURE_REVERSE_SCRIPTS,
                IRREVERSIBLE_SECURE,
            ),
        };
        Self {
            migrations: migrations.iter().cloned().collect(),
            scripts: scripts.iter().cloned().collect(),
            irreversible: irreversible
                .iter()
                .map(|(version, reason)| (*version, (*reason).to_string()))
                .collect(),
        }
    }

    /// The reverse script of `migration`: the same version AND the same name.
    fn script_for(&self, migration: &Migration) -> Option<&Migration> {
        self.scripts
            .iter()
            .find(|s| s.version == migration.version && s.description == migration.description)
    }

    fn irreversible_reason(&self, version: i64) -> Option<&str> {
        self.irreversible
            .iter()
            .find(|(v, _)| *v == version)
            .map(|(_, reason)| reason.as_str())
    }

    /// This program's migration an applied row is — the same version AND checksum, as sqlx
    /// itself compares them.
    fn known(&self, row: &LedgerRow) -> Option<&Migration> {
        self.migrations
            .iter()
            .find(|m| m.version == row.version && *m.checksum == *row.checksum)
    }
}

/// The file name a migration (or its reverse script) has: `056_foo.sql`.
fn file_name(version: i64, description: &str) -> String {
    format!("{version:03}_{}.sql", description.replace(' ', "_"))
}

/// One thing the gate found wrong. Each names the file (in the chain's migrations folder, or in
/// its undo folder for a reverse script).
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum GateViolation {
    #[error(
        "migration {file} is above the floor and has neither a reverse script of the same name \
         nor an IRREVERSIBLE entry"
    )]
    Neither { version: i64, file: String },
    #[error(
        "migration {file} has both a reverse script and an IRREVERSIBLE entry — one of them is \
         wrong"
    )]
    Both { version: i64, file: String },
    #[error(
        "reverse script {file} is for a migration of the floor — no rollback goes below the \
         floor"
    )]
    ScriptForFloorMigration { version: i64, file: String },
    #[error("reverse script {file} has no migration of version {version}")]
    ScriptWithoutMigration { version: i64, file: String },
    #[error("reverse script {script} is not named like its migration {migration}")]
    ScriptNameDiffers {
        version: i64,
        script: String,
        migration: String,
    },
    #[error("more than one reverse script for version {version}")]
    DuplicateScript { version: i64 },
    #[error("IRREVERSIBLE entry {version} names no migration above the floor")]
    IrreversibleNotAboveFloor { version: i64 },
    #[error("migration {version} of the floor is not among this program's migrations")]
    FloorMigrationMissing { version: i64 },
}

/// The gate: every migration of `set` that is not in `floor` has a reverse script or an
/// IRREVERSIBLE entry — never both, never neither; every reverse script belongs to a migration
/// above the floor with the same name; every IRREVERSIBLE entry names a migration above the
/// floor; every floor version is among the migrations.
///
/// `Ok` carries the versions whose reverse script the generic round-trip test must cover (above
/// the floor, with a script), in the migrations' order; `Err` every violation found.
pub fn gate(set: &UndoSet, floor: &[i64]) -> Result<Vec<i64>, Vec<GateViolation>> {
    let mut violations = Vec::new();
    let mut must_round_trip = Vec::new();
    for &version in floor {
        if !set.migrations.iter().any(|m| m.version == version) {
            violations.push(GateViolation::FloorMigrationMissing { version });
        }
    }
    for m in &set.migrations {
        if floor.contains(&m.version) {
            continue;
        }
        let file = file_name(m.version, &m.description);
        let version = m.version;
        match (
            set.script_for(m).is_some(),
            set.irreversible_reason(version).is_some(),
        ) {
            (true, false) => must_round_trip.push(version),
            (false, true) => {}
            (true, true) => violations.push(GateViolation::Both { version, file }),
            (false, false) => violations.push(GateViolation::Neither { version, file }),
        }
    }
    for (i, s) in set.scripts.iter().enumerate() {
        let version = s.version;
        let file = file_name(version, &s.description);
        if set.scripts[..i]
            .iter()
            .any(|earlier| earlier.version == version)
        {
            violations.push(GateViolation::DuplicateScript { version });
            continue;
        }
        match set.migrations.iter().find(|m| m.version == version) {
            None => violations.push(GateViolation::ScriptWithoutMigration { version, file }),
            Some(_) if floor.contains(&version) => {
                violations.push(GateViolation::ScriptForFloorMigration { version, file })
            }
            Some(m) if m.description != s.description => {
                violations.push(GateViolation::ScriptNameDiffers {
                    version,
                    script: file,
                    migration: file_name(m.version, &m.description),
                })
            }
            Some(_) => {}
        }
    }
    for &(version, _) in &set.irreversible {
        if floor.contains(&version) || !set.migrations.iter().any(|m| m.version == version) {
            violations.push(GateViolation::IrreversibleNotAboveFloor { version });
        }
    }
    if violations.is_empty() {
        Ok(must_round_trip)
    } else {
        Err(violations)
    }
}

/// What [`undo_for_target`] did, for the caller's log / audit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UndoOutcome {
    /// Every applied migration is known to the target: nothing was run, nothing written.
    Nothing,
    /// These migrations were reversed, in this order (newest first), in one committed
    /// transaction. `wal_checkpointed`: the main file holds the result and `-wal` is empty
    /// (`false`: a reader kept the checkpoint from finishing — the result is committed all the
    /// same, in `-wal`; see [`undo_for_target`]).
    Reversed {
        versions: Vec<i64>,
        wal_checkpointed: bool,
    },
}

/// Why [`undo_for_target`] refused. Whatever the variant, NOTHING was changed: every check runs
/// before the commit, and an error before the commit rolls the transaction back.
///
/// (No variant may be named like a type the compile-fail tests print — `Sqlite`, say: rustc
/// then stops shortening that type's path in their expected output.)
#[derive(Debug, Error)]
pub enum UndoError {
    #[error("opening {path}: {source} — nothing was changed")]
    Open { path: PathBuf, source: sqlx::Error },
    /// A database step of the runner failed (`step` names it).
    #[error("{step}: {source} — nothing was changed")]
    DatabaseStep {
        step: &'static str,
        source: sqlx::Error,
    },
    #[error("_sqlx_migrations has rows that are not a clean success: {0:?} — nothing was changed")]
    UnsuccessfulMigration(Vec<i64>),
    #[error(
        "the database has applied migrations this program does not know: {0:?} — nothing was \
         changed"
    )]
    UnknownToThisProgram(Vec<i64>),
    #[error("migration {version} has no way back ({reason}) — nothing was changed")]
    Irreversible { version: i64, reason: String },
    #[error("migration {file} has no reverse script — nothing was changed")]
    NoScript { version: i64, file: String },
    #[error("reverse script {file} failed: {source} — nothing was changed")]
    Script {
        version: i64,
        file: String,
        source: sqlx::Error,
    },
    #[error(
        "_sqlx_migrations is not what it was less the reversed rows (a reverse script touched \
         it) — nothing was changed"
    )]
    MigrationLedgerChanged,
    #[error(
        "foreign_key_check found {} violation(s): {} — nothing was changed",
        .0.len(),
        .0.join("; ")
    )]
    ForeignKeyCheck(Vec<String>),
    #[error("integrity_check: {} — nothing was changed", .0.join("; "))]
    IntegrityCheck(Vec<String>),
}

fn sqlite(step: &'static str) -> impl FnOnce(sqlx::Error) -> UndoError {
    move |source| UndoError::DatabaseStep { step, source }
}

/// Reverse every migration applied to the database at `db` that the target program does not
/// know (`target_knows`: the versions it carries), newest first, in ONE transaction. Returns
/// the versions reversed, in order — the caller logs / audits them; the runner writes no audit
/// row.
///
/// Refuses, changing nothing, when:
/// * `_sqlx_migrations` has a row that is not a clean success
///   ([`UndoError::UnsuccessfulMigration`]);
/// * the database has an applied migration THIS program (`set.migrations`) does not know — by
///   version and checksum, as sqlx compares them ([`UndoError::UnknownToThisProgram`]);
/// * a migration to reverse is IRREVERSIBLE, or has no reverse script of the same version and
///   name ([`UndoError::Irreversible`], [`UndoError::NoScript`]).
///
/// The work, on the runner's OWN connection (not a pool's: it changes a connection-level
/// pragma): `PRAGMA foreign_keys = OFF` (it cannot change inside a transaction, and a reverse
/// script may rebuild a table others refer to), then `BEGIN IMMEDIATE`; for each migration to
/// reverse, newest first, its script, then the deletion of its `_sqlx_migrations` row; then
/// `_sqlx_migrations` must be exactly what it was less those rows, `PRAGMA foreign_key_check`
/// must return no row and `PRAGMA integrity_check` must say `ok`; then `COMMIT`. Any error
/// before the commit rolls the transaction back: the file is as it was. A commit hook refuses
/// every commit but the runner's own, so a `COMMIT` a script should not hold fails the undo
/// instead of committing half of it. `integrity_check` reads the whole file inside that write
/// transaction, and how long it takes on a large ledger is NOT measured: the caller (a later
/// slice) must measure it before relying on it.
///
/// "Newest" is the migration applied last — the order `_sqlx_migrations`' rows were written
/// in. Within one install that is the descending version (sqlx applies in ascending order);
/// across installs it stays the exact reverse when a lower number arrived later (a release
/// that takes 049 after 055 was applied).
///
/// Nothing to reverse → [`UndoOutcome::Nothing`], nothing written.
///
/// Writers: the caller guarantees nobody else writes (the service is stopped). If somebody
/// does, `BEGIN IMMEDIATE` waits up to the busy timeout (5 s) for the write lock and then
/// refuses ([`UndoError::DatabaseStep`], step `begin immediate`), changing nothing; once the
/// runner holds the lock, other writers wait for it. Readers are not blocked (WAL) and see the
/// old structure until the commit.
///
/// The WAL: the commit lands in `<db>-wal`. A program that opens the SAME path sees it without
/// a checkpoint — SQLite reads the `-wal` of a file it opens. But the database is the file
/// plus its `-wal`, and the caller hands it over: a copy or rename of the file alone would lose
/// the undo, and closing the last connection cannot be relied on to merge the WAL first (seen in
/// this project: closing an sqlx pool is not a barrier for the files; two connections closing
/// at once left the data only in `-wal`). So after the commit the runner checkpoints with
/// `TRUNCATE` — the main file then holds the result and `-wal` is empty — and says whether that
/// completed ([`UndoOutcome::Reversed`]'s `wal_checkpointed`). The caller still moves the
/// database only as file + `-wal` + `-shm`.
///
/// No network, no crypto.
pub async fn undo_for_target(
    db: &Path,
    target_knows: &BTreeSet<i64>,
    set: &UndoSet,
) -> Result<UndoOutcome, UndoError> {
    let open = |source| UndoError::Open {
        path: db.to_path_buf(),
        source,
    };
    let options = SqliteConnectOptions::from_str(&format!("sqlite:{}", db.display()))
        .map_err(open)?
        .create_if_missing(false)
        .synchronous(SqliteSynchronous::Full)
        .busy_timeout(BUSY_TIMEOUT);
    let mut conn = SqliteConnection::connect_with(&options)
        .await
        .map_err(open)?;
    let result = undo_on(&mut conn, target_knows, set).await;
    // The transaction is over either way: committed, or rolled back when it was dropped.
    let _ = conn.close().await;
    result
}

async fn undo_on(
    conn: &mut SqliteConnection,
    target_knows: &BTreeSet<i64>,
    set: &UndoSet,
) -> Result<UndoOutcome, UndoError> {
    let allow_commit = Arc::new(AtomicBool::new(false));
    refuse_foreign_commits(conn, Arc::clone(&allow_commit))
        .await
        .map_err(sqlite("commit hook"))?;
    sqlx::query("PRAGMA foreign_keys = OFF")
        .execute(&mut *conn)
        .await
        .map_err(sqlite("foreign_keys = OFF"))?;
    // Dropped without a commit (any `?` below, or nothing to reverse) = rolled back.
    let mut tx = conn
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(sqlite("begin immediate"))?;
    let Some(versions) = reverse_in(&mut tx, target_knows, set).await? else {
        return Ok(UndoOutcome::Nothing);
    };
    allow_commit.store(true, Ordering::SeqCst);
    tx.commit().await.map_err(sqlite("commit"))?;
    let wal_checkpointed = checkpoint(conn).await;
    Ok(UndoOutcome::Reversed {
        versions,
        wal_checkpointed,
    })
}

/// Refuse every commit on `conn` while `allow` is not set — it is set right before the
/// runner's own `COMMIT`. A refused commit becomes a rollback and its statement fails.
async fn refuse_foreign_commits(
    conn: &mut SqliteConnection,
    allow: Arc<AtomicBool>,
) -> Result<(), sqlx::Error> {
    let mut handle = conn.lock_handle().await?;
    handle.set_commit_hook(move || allow.load(Ordering::SeqCst));
    Ok(())
}

/// Inside the transaction: the refusals, the scripts, the row deletions and the checks.
/// `None` = nothing to reverse (nothing was written).
async fn reverse_in(
    conn: &mut SqliteConnection,
    target_knows: &BTreeSet<i64>,
    set: &UndoSet,
) -> Result<Option<Vec<i64>>, UndoError> {
    let ledger = read_ledger(conn).await?;
    let unclean: Vec<i64> = ledger
        .iter()
        .filter(|r| !r.clean)
        .map(|r| r.version)
        .collect();
    if !unclean.is_empty() {
        return Err(UndoError::UnsuccessfulMigration(unclean));
    }
    let mut unknown = Vec::new();
    let mut applied = Vec::new();
    for row in &ledger {
        match set.known(row) {
            Some(migration) => applied.push((row, migration)),
            None => unknown.push(row.version),
        }
    }
    if !unknown.is_empty() {
        return Err(UndoError::UnknownToThisProgram(unknown));
    }
    // Newest first: the reverse of the order the rows were written in.
    let mut plan = Vec::new();
    for (row, migration) in applied.into_iter().rev() {
        if target_knows.contains(&row.version) {
            continue;
        }
        let version = row.version;
        if let Some(reason) = set.irreversible_reason(version) {
            return Err(UndoError::Irreversible {
                version,
                reason: reason.to_string(),
            });
        }
        let file = file_name(version, &migration.description);
        let Some(script) = set.script_for(migration) else {
            return Err(UndoError::NoScript { version, file });
        };
        plan.push((version, file, script));
    }
    if plan.is_empty() {
        return Ok(None);
    }
    for (version, file, script) in &plan {
        sqlx::raw_sql(&script.sql)
            .execute(&mut *conn)
            .await
            .map_err(|source| UndoError::Script {
                version: *version,
                file: file.clone(),
                source,
            })?;
        sqlx::query("DELETE FROM _sqlx_migrations WHERE version = ?")
            .bind(*version)
            .execute(&mut *conn)
            .await
            .map_err(sqlite("deleting a _sqlx_migrations row"))?;
    }
    let versions: Vec<i64> = plan.iter().map(|(version, ..)| *version).collect();
    let expected: Vec<LedgerRow> = ledger
        .into_iter()
        .filter(|r| !versions.contains(&r.version))
        .collect();
    if read_ledger(conn).await? != expected {
        return Err(UndoError::MigrationLedgerChanged);
    }
    check_foreign_keys(conn).await?;
    check_integrity(conn).await?;
    Ok(Some(versions))
}

/// One row of `_sqlx_migrations`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct LedgerRow {
    version: i64,
    description: String,
    checksum: Vec<u8>,
    /// `success = 1`.
    clean: bool,
    /// The whole row as SQLite quotes it — what the post-condition compares.
    whole: String,
}

/// `_sqlx_migrations` in the order its rows were written (`rowid`: the table's key is
/// `version BIGINT PRIMARY KEY`, not an alias of the rowid, so the rowid is the insertion
/// order).
async fn read_ledger(conn: &mut SqliteConnection) -> Result<Vec<LedgerRow>, UndoError> {
    let rows = sqlx::query(
        "SELECT version, description, checksum, success = 1, \
                quote(version) || ',' || quote(description) || ',' || quote(installed_on) \
                || ',' || quote(success) || ',' || quote(checksum) || ',' \
                || quote(execution_time) \
         FROM _sqlx_migrations ORDER BY rowid",
    )
    .fetch_all(&mut *conn)
    .await
    .map_err(sqlite("reading _sqlx_migrations"))?;
    rows.iter()
        .map(|r| {
            Ok(LedgerRow {
                version: r.try_get(0)?,
                description: r.try_get(1)?,
                checksum: r.try_get(2)?,
                clean: r.try_get(3)?,
                whole: r.try_get(4)?,
            })
        })
        .collect::<Result<_, sqlx::Error>>()
        .map_err(sqlite("reading _sqlx_migrations"))
}

async fn check_foreign_keys(conn: &mut SqliteConnection) -> Result<(), UndoError> {
    let rows = sqlx::query("PRAGMA foreign_key_check")
        .fetch_all(&mut *conn)
        .await
        .map_err(sqlite("foreign_key_check"))?;
    if rows.is_empty() {
        return Ok(());
    }
    Err(UndoError::ForeignKeyCheck(
        rows.iter()
            .map(|r| {
                let table: String = r.try_get(0).unwrap_or_default();
                let rowid: Option<i64> = r.try_get(1).unwrap_or_default();
                let parent: String = r.try_get(2).unwrap_or_default();
                let rowid = rowid.map_or_else(|| "?".to_string(), |v| v.to_string());
                format!("{table} row {rowid} refers to a missing {parent} row")
            })
            .collect(),
    ))
}

async fn check_integrity(conn: &mut SqliteConnection) -> Result<(), UndoError> {
    let rows: Vec<String> = sqlx::query_scalar("PRAGMA integrity_check")
        .fetch_all(&mut *conn)
        .await
        .map_err(sqlite("integrity_check"))?;
    if rows == ["ok"] {
        Ok(())
    } else {
        Err(UndoError::IntegrityCheck(rows))
    }
}

/// Merge the WAL into the main file and empty it. `true` = done; `false` = a reader kept it
/// from finishing within the busy timeout (or it failed) — the result is committed either way.
async fn checkpoint(conn: &mut SqliteConnection) -> bool {
    match sqlx::query_as::<_, (i64, i64, i64)>("PRAGMA wal_checkpoint(TRUNCATE)")
        .fetch_one(&mut *conn)
        .await
    {
        Ok((busy, _, _)) => busy == 0,
        Err(_) => false,
    }
}
