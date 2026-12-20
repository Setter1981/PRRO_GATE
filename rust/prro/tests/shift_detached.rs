//! A new shift during a long outage ("variant A", design 2026-12-20), slice 1: migration 053 and
//! the shift transition service's detached moves. Nothing in production calls them yet — the
//! ingress still refuses a shift open on a register whose shift is closing in the offline drain.
//!
//! A DETACHED shift is a `shifts` row in `CLOSING_LOCAL_PENDING_DRAIN` (or, after an escalation,
//! `REQUIRES_MANUAL_RECONCILIATION`) whose id is NOT `node_state.current_shift_id` — derived,
//! never stored.
//!
//! * 053: the "one active shift per register" unique index no longer counts
//!   `CLOSING_LOCAL_PENDING_DRAIN`; it still refuses a second working shift. 053 arrives on a
//!   database that already holds 054 / 055; its reverse script round-trips on a clean ledger
//!   (the generic test in `migrations_undo.rs`) and is refused, changing nothing, on a ledger
//!   with a detached shift.
//!
//! Registers are invented numbers; every database is a temp file with the real migrations.

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::path::Path;
use std::str::FromStr;
use std::time::Duration;

use prro::db::migrations_undo::{undo_for_target, UndoError, UndoOutcome, UndoSet};
use prro::db::models::enums::ShiftState;
use prro::db::models::ids::ShiftId;
use prro::db::types::DbShiftId;
use sqlx::migrate::Migrator;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePool, SqlitePoolOptions};

const FN: &str = "4000005301";

/// The states the new index counts: being opened, open, closing online.
const WORKING: [ShiftState; 5] = [
    ShiftState::Created,
    ShiftState::Opening,
    ShiftState::OpenedLocalPendingDrain,
    ShiftState::Opened,
    ShiftState::Closing,
];

// ─── databases ──────────────────────────────────────────────────────────────────────────────

/// The gateway pools' pragmas (`db::open_pool`); one connection, so the way-back runner can run
/// beside it.
fn options(path: &Path) -> SqliteConnectOptions {
    SqliteConnectOptions::from_str(&format!("sqlite:{}", path.display()))
        .unwrap()
        .create_if_missing(true)
        .foreign_keys(true)
        .journal_mode(SqliteJournalMode::Wal)
        .busy_timeout(Duration::from_secs(5))
}

async fn pool_at(path: &Path) -> SqlitePool {
    SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options(path))
        .await
        .unwrap()
}

/// What a program carrying the embedded set LESS `dropped` does when it opens the database.
async fn migrate_without(pool: &SqlitePool, dropped: &[i64]) {
    let mut m: Migrator = sqlx::migrate!("./migrations");
    let list: Vec<_> = m
        .migrations
        .iter()
        .filter(|x| !dropped.contains(&x.version))
        .cloned()
        .collect();
    m.migrations = Cow::Owned(list);
    m.run(pool).await.unwrap();
}

/// A temp-file database with the whole embedded set (the gateway's own open) and `registers`.
async fn fresh(registers: &[&str]) -> (tempfile::TempDir, std::path::PathBuf, SqlitePool) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("detached.db");
    let pool = pool_at(&path).await;
    migrate_without(&pool, &[]).await;
    for fiscal_number in registers {
        add_register(&pool, fiscal_number).await;
    }
    (dir, path, pool)
}

async fn add_register(pool: &SqlitePool, fiscal_number: &str) {
    sqlx::query(
        "INSERT INTO fiscal_number_config(fiscal_number, tax_number, fiscal_mode) \
         VALUES (?, '12345678', 'test')",
    )
    .bind(fiscal_number)
    .execute(pool)
    .await
    .unwrap();
}

/// A raw `shifts` row (the schema is what is under test, not a writer).
async fn insert_shift(
    pool: &SqlitePool,
    fiscal_number: &str,
    id: ShiftId,
    state: ShiftState,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO shifts (shift_id, fiscal_number, state, open_mode, cash_balance_kop, \
            opened_by_cashier_id) VALUES (?, ?, ?, 'OFFLINE', 0, 'cashier-1')",
    )
    .bind(DbShiftId(id))
    .bind(fiscal_number)
    .bind(state.as_str())
    .execute(pool)
    .await
    .map(|_| ())
}

async fn seed_node_state(
    pool: &SqlitePool,
    fiscal_number: &str,
    shift_state: ShiftState,
    current: Option<ShiftId>,
) {
    sqlx::query(
        "INSERT INTO node_state (fiscal_number, mode, shift_state, current_shift_id, next_lnd, \
            backend_profile_id, transport_profile_id) VALUES (?, 'OFFLINE', ?, ?, 1, 'b', 't')",
    )
    .bind(fiscal_number)
    .bind(shift_state.as_str())
    .bind(current.map(DbShiftId))
    .execute(pool)
    .await
    .unwrap();
}

/// The UNIQUE partial indexes on `shifts`, by name.
async fn unique_partial_shift_indexes(pool: &SqlitePool) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT name FROM pragma_index_list('shifts') WHERE \"unique\" = 1 AND partial = 1 \
         ORDER BY name",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

/// The stored CREATE text of `index`, whitespace collapsed.
async fn index_sql(pool: &SqlitePool, index: &str) -> String {
    let sql: String = sqlx::query_scalar("SELECT sql FROM sqlite_master WHERE name = ?")
        .bind(index)
        .fetch_one(pool)
        .await
        .unwrap();
    sql.split_whitespace().collect::<Vec<_>>().join(" ")
}

async fn applied(pool: &SqlitePool) -> Vec<i64> {
    sqlx::query_scalar("SELECT version FROM _sqlx_migrations ORDER BY rowid")
        .fetch_all(pool)
        .await
        .unwrap()
}

/// The schema and every table's rows, each as SQLite quotes it, sorted.
async fn snapshot(pool: &SqlitePool) -> Vec<String> {
    let objects: Vec<(String, String, Option<String>)> =
        sqlx::query_as("SELECT type, name, sql FROM sqlite_master ORDER BY type, name")
            .fetch_all(pool)
            .await
            .unwrap();
    let mut out = Vec::new();
    for (kind, name, sql) in &objects {
        out.push(format!("{kind} {name}: {}", sql.as_deref().unwrap_or("")));
        if kind != "table" {
            continue;
        }
        let columns: Vec<String> =
            sqlx::query_scalar("SELECT name FROM pragma_table_info(?) ORDER BY cid")
                .bind(name)
                .fetch_all(pool)
                .await
                .unwrap();
        let quoted = columns
            .iter()
            .map(|c| format!("quote(\"{c}\")"))
            .collect::<Vec<_>>()
            .join(" || '|' || ");
        let mut rows: Vec<String> =
            sqlx::query_scalar(&format!("SELECT {quoted} FROM \"{name}\""))
                .fetch_all(pool)
                .await
                .unwrap();
        rows.sort();
        out.extend(rows.into_iter().map(|r| format!("{name} | {r}")));
    }
    out
}

// ─── 053: the index ─────────────────────────────────────────────────────────────────────────

/// After 053 ONE unique partial index guards the register's working shift, on
/// `shifts(fiscal_number)`, over the old list less `CLOSING_LOCAL_PENDING_DRAIN`; the two old
/// ones are gone.
#[tokio::test]
async fn after_053_one_index_counts_the_working_shifts_only() {
    let (_dir, _path, pool) = fresh(&[]).await;
    assert_eq!(
        unique_partial_shift_indexes(&pool).await,
        vec!["ux_shifts_one_working_per_fn".to_string()]
    );
    assert_eq!(
        index_sql(&pool, "ux_shifts_one_working_per_fn").await,
        "CREATE UNIQUE INDEX ux_shifts_one_working_per_fn ON shifts(fiscal_number) WHERE state \
         IN ( 'CREATED', 'OPENING', 'OPENED_LOCAL_PENDING_DRAIN', 'OPENED', 'CLOSING' )"
    );
}

/// A second working shift of the same register is still refused by the schema, whatever the two
/// working states (OPENED beside OPENED, CREATED beside OPENED, …); another register is free.
#[tokio::test]
async fn a_second_working_shift_of_a_register_is_still_refused() {
    let (_dir, _path, pool) = fresh(&[]).await;
    let mut n = 0;
    for first in WORKING {
        for second in WORKING {
            n += 1;
            let register = format!("40000530{n:02}");
            add_register(&pool, &register).await;
            insert_shift(&pool, &register, ShiftId::new(), first)
                .await
                .unwrap();
            let err = insert_shift(&pool, &register, ShiftId::new(), second)
                .await
                .expect_err("a second working shift of one register");
            assert!(
                err.to_string().contains("UNIQUE constraint failed"),
                "{first:?} beside {second:?}: {err}"
            );
        }
    }
    // The index is per register.
    add_register(&pool, "4000005399").await;
    insert_shift(&pool, "4000005399", ShiftId::new(), ShiftState::Opened)
        .await
        .unwrap();
}

/// A shift closing in the offline drain stands beside a working shift of its register, and two
/// of them beside a third (shift 2 closed offline as well, shift 3 opened).
#[tokio::test]
async fn a_shift_closing_in_the_drain_stands_beside_a_working_shift() {
    let (_dir, _path, pool) = fresh(&[]).await;
    let mut n = 0;
    for working in WORKING {
        n += 1;
        let register = format!("40000531{n:02}");
        add_register(&pool, &register).await;
        insert_shift(
            &pool,
            &register,
            ShiftId::new(),
            ShiftState::ClosingLocalPendingDrain,
        )
        .await
        .unwrap();
        insert_shift(&pool, &register, ShiftId::new(), working)
            .await
            .unwrap_or_else(|e| panic!("{working:?} beside a closing-in-drain shift: {e}"));
    }
    add_register(&pool, FN).await;
    for state in [
        ShiftState::ClosingLocalPendingDrain,
        ShiftState::ClosingLocalPendingDrain,
        ShiftState::Created,
    ] {
        insert_shift(&pool, FN, ShiftId::new(), state)
            .await
            .unwrap_or_else(|e| panic!("{state:?}: {e}"));
    }
}

/// sqlx applies an unapplied LOWER number on a database that already holds the higher ones: a
/// database migrated by a program without 053 (054 / 055 applied) gets 053 last when the
/// program with it opens it, and its indexes are then as designed.
#[tokio::test]
async fn migration_053_arrives_on_a_database_that_already_has_054_and_055() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("late_053.db");
    let pool = pool_at(&path).await;
    migrate_without(&pool, &[53]).await;
    let before = applied(&pool).await;
    assert!(!before.contains(&53));
    assert!(before.contains(&54) && before.contains(&55), "{before:?}");
    assert_eq!(
        unique_partial_shift_indexes(&pool).await,
        vec![
            "uq_active_shift_per_fiscal".to_string(),
            "ux_shifts_one_open_per_fn".to_string()
        ]
    );

    migrate_without(&pool, &[]).await;
    let after = applied(&pool).await;
    assert_eq!(after[..before.len()], before[..], "nothing else re-applied");
    assert_eq!(after[before.len()..], [53], "053 applied last");
    assert_eq!(
        unique_partial_shift_indexes(&pool).await,
        vec!["ux_shifts_one_working_per_fn".to_string()]
    );
    pool.close().await;
}

// ─── 053: the way back ──────────────────────────────────────────────────────────────────────

/// Every version the embedded set carries, less 053: the program a rollback returns to.
fn the_program_without_053() -> BTreeSet<i64> {
    UndoSet::embedded()
        .migrations
        .iter()
        .map(|m| m.version)
        .filter(|v| *v != 53)
        .collect()
}

/// On a ledger with a detached shift (a closing-in-drain row beside the register's current
/// working shift) the old indexes cannot be created: the reverse script fails, the runner's
/// transaction rolls back, nothing changes. Once the drain has closed the detached shift the way
/// back opens and gives the two old indexes back.
#[tokio::test]
async fn the_way_back_is_refused_while_a_detached_shift_exists() {
    let (_dir, path, pool) = fresh(&[FN]).await;
    let detached = ShiftId::new();
    let current = ShiftId::new();
    insert_shift(&pool, FN, detached, ShiftState::ClosingLocalPendingDrain)
        .await
        .unwrap();
    insert_shift(&pool, FN, current, ShiftState::Created)
        .await
        .unwrap();
    seed_node_state(&pool, FN, ShiftState::Created, Some(current)).await;
    let before = snapshot(&pool).await;

    let err = undo_for_target(&path, &the_program_without_053(), &UndoSet::embedded())
        .await
        .expect_err("a detached shift keeps the old indexes from being created");
    assert!(
        matches!(&err, UndoError::Script { version: 53, file, .. }
            if file == "053_shifts_detached_closing.sql"),
        "{err}"
    );
    assert!(err.to_string().contains("UNIQUE"), "{err}");
    pretty_assertions::assert_eq!(snapshot(&pool).await, before, "nothing was changed");

    // The drain closed the detached shift (edge 13): the way back opens.
    sqlx::query("UPDATE shifts SET state = 'CLOSED' WHERE shift_id = ?")
        .bind(DbShiftId(detached))
        .execute(&pool)
        .await
        .unwrap();
    let outcome = undo_for_target(&path, &the_program_without_053(), &UndoSet::embedded())
        .await
        .unwrap();
    assert!(
        matches!(&outcome, UndoOutcome::Reversed { versions, .. } if *versions == [53]),
        "{outcome:?}"
    );
    assert!(!applied(&pool).await.contains(&53));
    assert_eq!(
        unique_partial_shift_indexes(&pool).await,
        vec![
            "uq_active_shift_per_fiscal".to_string(),
            "ux_shifts_one_open_per_fn".to_string()
        ]
    );
    pool.close().await;
}
