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
//! * `services::shift::transition`: the detaching open (`create_shift_beside_closing_tx`), the
//!   two row-only moves of a detached shift (`apply_detached_shift_transition`, edges 13 / 14)
//!   and its release back (`release_detached_shift_from_manual_reconciliation`); the read
//!   `shifts::detached_for_fn_tx`. Each refusal leaves the world as it was.
//! * `invariant_scan` on a ledger the real write path left (an offline Z) with the shift then
//!   detached: what the oracle says TODAY (slice 4 owns the oracle).
//!
//! Registers are invented numbers; every database is a temp file with the real migrations.

mod common;

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::path::Path;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use sha2::{Digest, Sha256};

use prro::app::App;
use prro::config::AppConfig;
use prro::crypto::session::SigningSession;
use prro::db::migrations_undo::{undo_for_target, UndoError, UndoOutcome, UndoSet};
use prro::db::models::enums::{DocState, FiscalMode, NodeMode, Protocol, ShiftState};
use prro::db::models::ids::{RequestId, ShiftId};
use prro::db::repositories::cash_carry_settings::CashCarryMode;
use prro::db::repositories::ingress_inbox::{self as inbox, InboxInsertOutcome, NewInboxEntry};
use prro::db::repositories::shifts::{self, TransitionOutcome};
use prro::db::repositories::{fiscal_number_config as fn_cfg, operators as ops_repo};
use prro::db::tx::with_immediate;
use prro::db::types::DbShiftId;
use prro::runtime::bindings::{BindingsRegistry, KeyLoadFailure, OperatorKeyLoader};
use prro::runtime::coding::Coding;
use prro::runtime::ingress::inline_binding::production_write_path_with_clock;
use prro::runtime::ingress::seam::{FiscalError, FiscalOutcome, WritePathEntry};
use prro::services::shift::transition as svc;
use prro::services::write_path::stage_sign::SigningContext;
use prro::transports::dps::channel::DpsChannel;
use prro::transports::dps::dto::CheckAck;
use sqlx::migrate::Migrator;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePool, SqlitePoolOptions};

use common::{ack, det_signing_ctx_for, StubDpsChannel};

const FN: &str = "4000005301";
const OTHER_FN: &str = "4000005302";
const CASHIER: &str = "cashier-1";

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
        let mut rows: Vec<String> = sqlx::query_scalar(&format!("SELECT {quoted} FROM \"{name}\""))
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

/// The named CHECK of the reverse script's guard: what a refused way back says.
const GUARD: &str = "a_detached_shift_exists_the_way_back_is_refused_until_the_drain_closes_it";

async fn has_guard_table(pool: &SqlitePool) -> bool {
    let n: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_master WHERE name = 'undo_053_guard'")
            .fetch_one(pool)
            .await
            .unwrap();
    n > 0
}

/// The way back from the database at `path` is REFUSED by the reverse script's guard, naming its
/// constraint, and the database is exactly as before: 053's index there, the old ones absent, no
/// guard table, 053 still applied.
async fn assert_way_back_refused(path: &Path, pool: &SqlitePool) {
    let before = snapshot(pool).await;
    let err = undo_for_target(path, &the_program_without_053(), &UndoSet::embedded())
        .await
        .expect_err("a detached shift refuses the way back");
    assert!(
        matches!(&err, UndoError::Script { version: 53, file, .. }
            if file == "053_shifts_detached_closing.sql"),
        "{err}"
    );
    assert!(
        err.to_string().contains(GUARD),
        "the guard speaks first: {err}"
    );
    pretty_assertions::assert_eq!(snapshot(pool).await, before, "nothing was changed");
    assert_eq!(
        unique_partial_shift_indexes(pool).await,
        vec!["ux_shifts_one_working_per_fn".to_string()]
    );
    assert!(!has_guard_table(pool).await, "the guard table rolled back");
    assert!(applied(pool).await.contains(&53));
}

/// The way back from the database at `path` PASSES: 053 reversed, the two old indexes back, no
/// guard table left, every shift and projection row as it was.
async fn assert_way_back_passes(path: &Path, pool: &SqlitePool) {
    let rows_before = (
        rows_of(pool, "shifts").await,
        rows_of(pool, "node_state").await,
    );
    let outcome = undo_for_target(path, &the_program_without_053(), &UndoSet::embedded())
        .await
        .unwrap_or_else(|e| panic!("the way back must pass here: {e}"));
    assert!(
        matches!(&outcome, UndoOutcome::Reversed { versions, .. } if *versions == [53]),
        "{outcome:?}"
    );
    assert!(!applied(pool).await.contains(&53));
    assert_eq!(
        unique_partial_shift_indexes(pool).await,
        vec![
            "uq_active_shift_per_fiscal".to_string(),
            "ux_shifts_one_open_per_fn".to_string()
        ]
    );
    assert!(!has_guard_table(pool).await, "the guard table is gone");
    assert_eq!(
        (
            rows_of(pool, "shifts").await,
            rows_of(pool, "node_state").await
        ),
        rows_before
    );
}

/// On a ledger with a detached shift (a closing-in-drain row beside the register's current
/// working shift) the reverse script's guard refuses: the runner's transaction rolls back,
/// nothing changes. Once the drain has closed the detached shift the way back opens and gives the
/// two old indexes back.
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
    assert_way_back_refused(&path, &pool).await;

    // The drain closed the detached shift (edge 13): the way back opens.
    sqlx::query("UPDATE shifts SET state = 'CLOSED' WHERE shift_id = ?")
        .bind(DbShiftId(detached))
        .execute(&pool)
        .await
        .unwrap();
    assert_way_back_passes(&path, &pool).await;
    pool.close().await;
}

/// A register with a `detached` row in `detached_state` beside a current row in
/// `current_state` (its projection says so).
async fn register_with(
    pool: &SqlitePool,
    fiscal_number: &str,
    detached_state: ShiftState,
    current_state: ShiftState,
) {
    insert_shift(pool, fiscal_number, ShiftId::new(), detached_state)
        .await
        .unwrap();
    let current = ShiftId::new();
    insert_shift(pool, fiscal_number, current, current_state)
        .await
        .unwrap();
    seed_node_state(pool, fiscal_number, current_state, Some(current)).await;
}

/// Refused by the guard: a detached closing-in-drain shift beside an OPENED current shift (the
/// old indexes would refuse too — the guard speaks first).
#[tokio::test]
async fn the_way_back_is_refused_for_a_detached_closing_shift_beside_an_open_one() {
    let (_dir, path, pool) = fresh(&[FN]).await;
    register_with(
        &pool,
        FN,
        ShiftState::ClosingLocalPendingDrain,
        ShiftState::Opened,
    )
    .await;
    assert_way_back_refused(&path, &pool).await;
}

/// Refused by the guard: a detached shift in manual reconciliation beside an OPENED current
/// shift (the old indexes never counted that state).
#[tokio::test]
async fn the_way_back_is_refused_for_a_detached_shift_in_manual_reconciliation() {
    let (_dir, path, pool) = fresh(&[FN]).await;
    register_with(
        &pool,
        FN,
        ShiftState::RequiresManualReconciliation,
        ShiftState::Opened,
    )
    .await;
    assert_way_back_refused(&path, &pool).await;
}

/// Refused by the guard: a lone detached closing-in-drain shift beside a CLOSED current shift.
#[tokio::test]
async fn the_way_back_is_refused_for_a_lone_detached_shift_beside_a_closed_current_one() {
    let (_dir, path, pool) = fresh(&[FN]).await;
    register_with(
        &pool,
        FN,
        ShiftState::ClosingLocalPendingDrain,
        ShiftState::Closed,
    )
    .await;
    assert_way_back_refused(&path, &pool).await;
}

/// Refused by the guard: a detached closing-in-drain shift beside a current shift in manual
/// reconciliation.
#[tokio::test]
async fn the_way_back_is_refused_for_a_detached_shift_beside_an_escalated_current_one() {
    let (_dir, path, pool) = fresh(&[FN]).await;
    register_with(
        &pool,
        FN,
        ShiftState::ClosingLocalPendingDrain,
        ShiftState::RequiresManualReconciliation,
    )
    .await;
    assert_way_back_refused(&path, &pool).await;
}

/// Refused by the guard: two registers, only the SECOND has a detached shift (the first's
/// current shift is closing in the drain — today's ordinary offline Z, not detached).
#[tokio::test]
async fn the_way_back_is_refused_when_only_another_register_has_a_detached_shift() {
    let (_dir, path, pool) = fresh(&[FN, OTHER_FN]).await;
    insert_shift(&pool, FN, ShiftId::new(), ShiftState::Closed)
        .await
        .unwrap();
    let first_current = ShiftId::new();
    insert_shift(
        &pool,
        FN,
        first_current,
        ShiftState::ClosingLocalPendingDrain,
    )
    .await
    .unwrap();
    seed_node_state(
        &pool,
        FN,
        ShiftState::ClosingLocalPendingDrain,
        Some(first_current),
    )
    .await;
    register_with(
        &pool,
        OTHER_FN,
        ShiftState::ClosingLocalPendingDrain,
        ShiftState::Closed,
    )
    .await;
    assert_way_back_refused(&path, &pool).await;
}

/// Refused by the guard: a register whose projection points at no shift (NULL) — no shift is
/// current, so its closing-in-drain row counts as detached (the safe side).
#[tokio::test]
async fn the_way_back_is_refused_when_the_projection_points_at_no_shift() {
    let (_dir, path, pool) = fresh(&[FN]).await;
    insert_shift(
        &pool,
        FN,
        ShiftId::new(),
        ShiftState::ClosingLocalPendingDrain,
    )
    .await
    .unwrap();
    seed_node_state(&pool, FN, ShiftState::Closed, None).await;
    assert_way_back_refused(&path, &pool).await;
}

/// Refused by the guard: a register with no `node_state` row — no shift is current, so its
/// closing-in-drain row counts as detached (the safe side).
#[tokio::test]
async fn the_way_back_is_refused_for_a_register_without_a_projection() {
    let (_dir, path, pool) = fresh(&[FN]).await;
    insert_shift(
        &pool,
        FN,
        ShiftId::new(),
        ShiftState::ClosingLocalPendingDrain,
    )
    .await
    .unwrap();
    assert_way_back_refused(&path, &pool).await;
}

/// Passes, no guard table left: an empty ledger (registers, no shift, no projection).
#[tokio::test]
async fn the_way_back_passes_on_an_empty_ledger() {
    let (_dir, path, pool) = fresh(&[FN, OTHER_FN]).await;
    assert_way_back_passes(&path, &pool).await;
}

/// Passes: the register's CURRENT shift is closing in the drain (today's ordinary offline Z) —
/// not detached.
#[tokio::test]
async fn the_way_back_passes_with_a_current_shift_closing_in_the_drain() {
    let (_dir, path, pool) = fresh(&[FN]).await;
    insert_shift(&pool, FN, ShiftId::new(), ShiftState::Closed)
        .await
        .unwrap();
    let current = ShiftId::new();
    insert_shift(&pool, FN, current, ShiftState::ClosingLocalPendingDrain)
        .await
        .unwrap();
    seed_node_state(
        &pool,
        FN,
        ShiftState::ClosingLocalPendingDrain,
        Some(current),
    )
    .await;
    assert_way_back_passes(&path, &pool).await;
}

/// Passes: the register's CURRENT shift is in manual reconciliation — not detached.
#[tokio::test]
async fn the_way_back_passes_with_a_current_shift_in_manual_reconciliation() {
    let (_dir, path, pool) = fresh(&[FN]).await;
    let current = ShiftId::new();
    insert_shift(&pool, FN, current, ShiftState::RequiresManualReconciliation)
        .await
        .unwrap();
    seed_node_state(
        &pool,
        FN,
        ShiftState::RequiresManualReconciliation,
        Some(current),
    )
    .await;
    assert_way_back_passes(&path, &pool).await;
}

/// Passes: closed shifts only.
#[tokio::test]
async fn the_way_back_passes_with_closed_shifts_only() {
    let (_dir, path, pool) = fresh(&[FN]).await;
    insert_shift(&pool, FN, ShiftId::new(), ShiftState::Closed)
        .await
        .unwrap();
    let last = ShiftId::new();
    insert_shift(&pool, FN, last, ShiftState::Closed)
        .await
        .unwrap();
    seed_node_state(&pool, FN, ShiftState::Closed, Some(last)).await;
    assert_way_back_passes(&path, &pool).await;
}

// ─── the transition service: helpers ────────────────────────────────────────────────────────

/// A `shifts` row with an opening drawer of `cash_kop`.
async fn seed_shift(
    pool: &SqlitePool,
    fiscal_number: &str,
    id: ShiftId,
    state: ShiftState,
    cash_kop: i64,
) {
    sqlx::query(
        "INSERT INTO shifts (shift_id, fiscal_number, state, open_mode, cash_balance_kop, \
            opened_by_cashier_id) VALUES (?, ?, ?, 'OFFLINE', ?, ?)",
    )
    .bind(DbShiftId(id))
    .bind(fiscal_number)
    .bind(state.as_str())
    .bind(cash_kop)
    .bind(CASHIER)
    .execute(pool)
    .await
    .unwrap();
}

/// A counted cash sale of `kop` bound to `shift`.
async fn seed_cash_sale(pool: &SqlitePool, shift: ShiftId, lnd: i64, kop: i64) {
    sqlx::query(
        "INSERT INTO fiscal_documents(document_id, request_id, fiscal_number, shift_id, lnd, \
            doc_type, state, backend_profile_id, transport_profile_id, fs_mode, business_ts, \
            payload_json, payload_sha256_canonical) \
         VALUES (?, ?, ?, ?, ?, 'SELL', 'ACK', 'b', 't', 'ONLINE', '2026-12-20T10:00:00Z', ?, ?)",
    )
    .bind(ShiftId::new().as_bytes().to_vec())
    .bind(ShiftId::new().as_bytes().to_vec())
    .bind(FN)
    .bind(DbShiftId(shift))
    .bind(lnd)
    .bind(format!(
        r#"{{"payments":[{{"type_code":"0","sum_kop":{kop}}}]}}"#
    ))
    .bind(vec![0u8; 32])
    .execute(pool)
    .await
    .unwrap();
}

/// Every row of `table`, each as SQLite quotes its columns, sorted.
async fn rows_of(pool: &SqlitePool, table: &str) -> Vec<String> {
    let columns: Vec<String> =
        sqlx::query_scalar("SELECT name FROM pragma_table_info(?) ORDER BY cid")
            .bind(table)
            .fetch_all(pool)
            .await
            .unwrap();
    let quoted = columns
        .iter()
        .map(|c| format!("quote(\"{c}\")"))
        .collect::<Vec<_>>()
        .join(" || '|' || ");
    let mut rows: Vec<String> = sqlx::query_scalar(&format!("SELECT {quoted} FROM \"{table}\""))
        .fetch_all(pool)
        .await
        .unwrap();
    rows.sort();
    rows
}

/// What a refused call must leave as it was: the shift rows, the projection, the audit rows.
async fn world(pool: &SqlitePool) -> Vec<Vec<String>> {
    vec![
        rows_of(pool, "shifts").await,
        rows_of(pool, "node_state").await,
        rows_of(pool, "audit_log").await,
    ]
}

/// One shift row as SQLite quotes it.
async fn shift_row(pool: &SqlitePool, id: ShiftId) -> String {
    let hex: String = id.as_bytes().iter().map(|b| format!("{b:02X}")).collect();
    let needle = format!("X'{hex}'|");
    let rows = rows_of(pool, "shifts").await;
    rows.into_iter()
        .find(|r| r.starts_with(&needle))
        .unwrap_or_else(|| panic!("shift {hex} not found"))
}

async fn state_of(pool: &SqlitePool, id: ShiftId) -> ShiftState {
    let s: String = sqlx::query_scalar("SELECT state FROM shifts WHERE shift_id = ?")
        .bind(DbShiftId(id))
        .fetch_one(pool)
        .await
        .unwrap();
    ShiftState::from_sql_str(&s).unwrap()
}

async fn cash_of(pool: &SqlitePool, id: ShiftId) -> i64 {
    sqlx::query_scalar("SELECT cash_balance_kop FROM shifts WHERE shift_id = ?")
        .bind(DbShiftId(id))
        .fetch_one(pool)
        .await
        .unwrap()
}

/// The register's projection: `(shift_state, current_shift_id)`.
async fn projection(pool: &SqlitePool, fiscal_number: &str) -> (String, Option<Vec<u8>>) {
    sqlx::query_as("SELECT shift_state, current_shift_id FROM node_state WHERE fiscal_number = ?")
        .bind(fiscal_number)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn detached(pool: &SqlitePool, fiscal_number: &str) -> Vec<ShiftId> {
    let fiscal_number = fiscal_number.to_string();
    with_immediate(pool, move |tx| {
        Box::pin(async move {
            Ok(shifts::detached_for_fn_tx(tx, &fiscal_number)
                .await?
                .into_iter()
                .map(|r| r.shift_id)
                .collect())
        })
    })
    .await
    .unwrap()
}

async fn open_beside_in(
    pool: &SqlitePool,
    fiscal_number: &str,
    new: ShiftId,
    closing: ShiftId,
    open_mode: &'static str,
) -> anyhow::Result<()> {
    let fiscal_number = fiscal_number.to_string();
    with_immediate(pool, move |tx| {
        Box::pin(async move {
            svc::create_shift_beside_closing_tx(
                tx,
                &fiscal_number,
                new,
                closing,
                open_mode,
                CASHIER,
                500,
                CashCarryMode::Carry,
            )
            .await
        })
    })
    .await
}

async fn open_beside(pool: &SqlitePool, new: ShiftId, closing: ShiftId) -> anyhow::Result<()> {
    open_beside_in(pool, FN, new, closing, "OFFLINE").await
}

async fn detached_move(
    pool: &SqlitePool,
    fiscal_number: &str,
    id: ShiftId,
    from: ShiftState,
    to: ShiftState,
) -> anyhow::Result<TransitionOutcome> {
    let fiscal_number = fiscal_number.to_string();
    with_immediate(pool, move |tx| {
        Box::pin(async move {
            svc::apply_detached_shift_transition(tx, &fiscal_number, id, from, to).await
        })
    })
    .await
}

async fn release_detached(
    pool: &SqlitePool,
    fiscal_number: &str,
    id: ShiftId,
) -> anyhow::Result<TransitionOutcome> {
    let fiscal_number = fiscal_number.to_string();
    with_immediate(pool, move |tx| {
        Box::pin(async move {
            svc::release_detached_shift_from_manual_reconciliation(tx, &fiscal_number, id).await
        })
    })
    .await
}

/// A move of the CURRENT shift, through the ordinary service (it mirrors the projection).
async fn current_move(pool: &SqlitePool, id: ShiftId, from: ShiftState, to: ShiftState) {
    let outcome = with_immediate(pool, move |tx| {
        Box::pin(async move { svc::apply_shift_transition(tx, FN, id, from, to).await })
    })
    .await
    .unwrap();
    assert_eq!(outcome, TransitionOutcome::Applied, "{from:?} → {to:?}");
}

/// `result` is an `Err` whose text holds `needle`, and the world is still `before`.
async fn assert_refused<T: std::fmt::Debug>(
    pool: &SqlitePool,
    before: &[Vec<String>],
    result: anyhow::Result<T>,
    needle: &str,
) {
    let err = result.expect_err("refused");
    let text = format!("{err:#}");
    assert!(text.contains(needle), "expected {needle:?} in: {text}");
    assert_eq!(
        world(pool).await,
        before,
        "a refusal writes nothing: {text}"
    );
}

/// A register whose current shift `closing` is closing in the offline drain.
async fn register_closing_in_drain() -> (tempfile::TempDir, SqlitePool, ShiftId) {
    let (dir, _path, pool) = fresh(&[FN, OTHER_FN]).await;
    let closing = ShiftId::new();
    seed_shift(
        &pool,
        FN,
        closing,
        ShiftState::ClosingLocalPendingDrain,
        1_000,
    )
    .await;
    seed_node_state(
        &pool,
        FN,
        ShiftState::ClosingLocalPendingDrain,
        Some(closing),
    )
    .await;
    (dir, pool, closing)
}

// ─── the detaching open ─────────────────────────────────────────────────────────────────────

/// From a register whose current shift is closing in the drain: the new row `CREATED` as
/// `create_shift_in_mode_tx` mints it, the projection on the new shift, the old row untouched
/// and reported detached, one Info audit row naming both.
#[tokio::test]
async fn the_detaching_open_makes_the_new_shift_current_and_detaches_the_old() {
    let (_dir, pool, closing) = register_closing_in_drain().await;
    let old_row = shift_row(&pool, closing).await;
    let new = ShiftId::new();

    open_beside(&pool, new, closing).await.unwrap();

    let (state, open_mode, cash, cash_mode, opener): (String, String, i64, String, String) =
        sqlx::query_as(
            "SELECT state, open_mode, cash_balance_kop, opening_cash_mode, opened_by_cashier_id \
             FROM shifts WHERE shift_id = ?",
        )
        .bind(DbShiftId(new))
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        (state.as_str(), open_mode.as_str(), cash, cash_mode.as_str()),
        ("CREATED", "OFFLINE", 500, "CARRY")
    );
    assert_eq!(opener, CASHIER);
    assert_eq!(
        projection(&pool, FN).await,
        ("CREATED".to_string(), Some(new.as_bytes().to_vec()))
    );
    assert_eq!(
        shift_row(&pool, closing).await,
        old_row,
        "the old row is not written"
    );
    assert_eq!(detached(&pool, FN).await, vec![closing]);

    let audit: Vec<(String, String, String, Option<String>, String)> = sqlx::query_as(
        "SELECT entity_type, entity_id, severity, actor, event_payload_json FROM audit_log \
         WHERE event_type = 'SHIFT_DETACHED_PENDING_DRAIN'",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    let hex =
        |id: ShiftId| -> String { id.as_bytes().iter().map(|b| format!("{b:02x}")).collect() };
    assert_eq!(audit.len(), 1, "{audit:?}");
    let (entity_type, entity_id, severity, actor, payload) = &audit[0];
    assert_eq!(
        (entity_type.as_str(), entity_id.as_str(), severity.as_str()),
        ("shift", hex(closing).as_str(), "INFO")
    );
    assert_eq!(actor, &None);
    let payload: serde_json::Value = serde_json::from_str(payload).unwrap();
    assert_eq!(
        payload,
        serde_json::json!({
            "fiscal_number": FN,
            "detached_shift_id": hex(closing),
            "new_shift_id": hex(new),
        })
    );
}

/// Refused, nothing written: from a register whose current shift is CLOSED, OPENED or OLPD.
#[tokio::test]
async fn the_detaching_open_is_refused_unless_the_current_shift_is_closing_in_the_drain() {
    for state in [
        ShiftState::Closed,
        ShiftState::Opened,
        ShiftState::OpenedLocalPendingDrain,
    ] {
        let (_dir, _path, pool) = fresh(&[FN]).await;
        let current = ShiftId::new();
        seed_shift(&pool, FN, current, state, 0).await;
        seed_node_state(&pool, FN, state, Some(current)).await;
        let before = world(&pool).await;
        assert_refused(
            &pool,
            &before,
            open_beside(&pool, ShiftId::new(), current).await,
            "not CLOSING_LOCAL_PENDING_DRAIN",
        )
        .await;
    }
}

/// Refused, nothing written: the online open mode.
#[tokio::test]
async fn the_detaching_open_is_refused_in_the_online_mode() {
    let (_dir, pool, closing) = register_closing_in_drain().await;
    let before = world(&pool).await;
    assert_refused(
        &pool,
        &before,
        open_beside_in(&pool, FN, ShiftId::new(), closing, "ONLINE").await,
        "only in the OFFLINE mode",
    )
    .await;
}

/// Refused, nothing written: an `<old>` that is not the register's current shift — one that does
/// not exist, and a closing-in-drain row of the register that is already detached (the
/// projection CAS keys on the pointer).
#[tokio::test]
async fn the_detaching_open_is_refused_for_a_shift_that_is_not_the_current_one() {
    let (_dir, pool, closing) = register_closing_in_drain().await;
    let before = world(&pool).await;
    assert_refused(
        &pool,
        &before,
        open_beside(&pool, ShiftId::new(), ShiftId::new()).await,
        "does not exist",
    )
    .await;

    let older = ShiftId::new();
    seed_shift(&pool, FN, older, ShiftState::ClosingLocalPendingDrain, 0).await;
    assert_eq!(detached(&pool, FN).await, vec![older]);
    let before = world(&pool).await;
    assert_refused(
        &pool,
        &before,
        open_beside(&pool, ShiftId::new(), older).await,
        "the register's current shift is not that closing shift",
    )
    .await;
    assert_eq!(
        projection(&pool, FN).await,
        (
            "CLOSING_LOCAL_PENDING_DRAIN".to_string(),
            Some(closing.as_bytes().to_vec())
        )
    );
}

/// Refused, nothing written: the shift to detach is another register's.
#[tokio::test]
async fn the_detaching_open_is_refused_for_another_registers_shift() {
    let (_dir, pool, _closing) = register_closing_in_drain().await;
    let foreign = ShiftId::new();
    seed_shift(
        &pool,
        OTHER_FN,
        foreign,
        ShiftState::ClosingLocalPendingDrain,
        0,
    )
    .await;
    seed_node_state(
        &pool,
        OTHER_FN,
        ShiftState::ClosingLocalPendingDrain,
        Some(foreign),
    )
    .await;
    let before = world(&pool).await;
    assert_refused(
        &pool,
        &before,
        open_beside(&pool, ShiftId::new(), foreign).await,
        &format!("belongs to register {OTHER_FN}"),
    )
    .await;
}

/// Refused, nothing written: the row says closing-in-drain but the projection does not (a
/// mirror drift) — the projection CAS keys on the projection's state too.
#[tokio::test]
async fn the_detaching_open_is_refused_when_the_projection_is_not_closing_in_the_drain() {
    let (_dir, _path, pool) = fresh(&[FN]).await;
    let closing = ShiftId::new();
    seed_shift(&pool, FN, closing, ShiftState::ClosingLocalPendingDrain, 0).await;
    seed_node_state(&pool, FN, ShiftState::Opened, Some(closing)).await;
    let before = world(&pool).await;
    assert_refused(
        &pool,
        &before,
        open_beside(&pool, ShiftId::new(), closing).await,
        "CLOSING_LOCAL_PENDING_DRAIN→CREATED CAS",
    )
    .await;
}

/// Two detached shifts in a row: shift 2 opens beside shift 1, goes through the ordinary edges
/// to closing-in-drain (edge 2, edge 7), shift 3 opens beside it — both detached, oldest first.
#[tokio::test]
async fn two_detached_shifts_in_a_row() {
    let (_dir, pool, first) = register_closing_in_drain().await;
    let second = ShiftId::new();
    open_beside(&pool, second, first).await.unwrap();
    current_move(
        &pool,
        second,
        ShiftState::Created,
        ShiftState::OpenedLocalPendingDrain,
    )
    .await;
    current_move(
        &pool,
        second,
        ShiftState::OpenedLocalPendingDrain,
        ShiftState::ClosingLocalPendingDrain,
    )
    .await;
    let third = ShiftId::new();
    open_beside(&pool, third, second).await.unwrap();

    assert_eq!(detached(&pool, FN).await, vec![first, second]);
    assert_eq!(
        projection(&pool, FN).await,
        ("CREATED".to_string(), Some(third.as_bytes().to_vec()))
    );
    let events: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM audit_log WHERE event_type = 'SHIFT_DETACHED_PENDING_DRAIN'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(events, 2);
}

// ─── the moves of a detached shift ──────────────────────────────────────────────────────────

/// A register with a detached shift (opening 1 000, a 15 000 cash sale) and a current shift
/// opened beside it and moved to OLPD (its own 7 000 cash sale): `(pool, detached, current)`.
async fn register_with_a_detached_shift() -> (tempfile::TempDir, SqlitePool, ShiftId, ShiftId) {
    let (dir, pool, old) = register_closing_in_drain().await;
    seed_cash_sale(&pool, old, 1, 15_000).await;
    let current = ShiftId::new();
    open_beside(&pool, current, old).await.unwrap();
    current_move(
        &pool,
        current,
        ShiftState::Created,
        ShiftState::OpenedLocalPendingDrain,
    )
    .await;
    seed_cash_sale(&pool, current, 2, 7_000).await;
    (dir, pool, old, current)
}

/// Detached edge 13: the row `CLOSED`, its closing drawer stored from ITS OWN documents
/// (1 000 + 15 000 — not the current shift's 7 000), the current shift's row and the projection
/// byte-identical.
#[tokio::test]
async fn detached_edge_13_closes_the_row_with_its_own_drawer_and_leaves_the_projection() {
    let (_dir, pool, old, current) = register_with_a_detached_shift().await;
    let node_before = rows_of(&pool, "node_state").await;
    let current_before = shift_row(&pool, current).await;

    let outcome = detached_move(
        &pool,
        FN,
        old,
        ShiftState::ClosingLocalPendingDrain,
        ShiftState::Closed,
    )
    .await
    .unwrap();

    assert_eq!(outcome, TransitionOutcome::Applied);
    assert_eq!(state_of(&pool, old).await, ShiftState::Closed);
    assert_eq!(cash_of(&pool, old).await, 16_000, "1 000 + its own 15 000");
    assert_eq!(shift_row(&pool, current).await, current_before);
    assert_eq!(rows_of(&pool, "node_state").await, node_before);
    assert_eq!(detached(&pool, FN).await, Vec::<ShiftId>::new());
}

/// Detached edge 14 and the release back: the row moves CLPD → manual reconciliation → CLPD,
/// stays detached throughout, its drawer and the projection untouched.
#[tokio::test]
async fn detached_edge_14_and_the_release_back_move_the_row_only() {
    let (_dir, pool, old, current) = register_with_a_detached_shift().await;
    let node_before = rows_of(&pool, "node_state").await;
    let current_before = shift_row(&pool, current).await;

    let escalated = detached_move(
        &pool,
        FN,
        old,
        ShiftState::ClosingLocalPendingDrain,
        ShiftState::RequiresManualReconciliation,
    )
    .await
    .unwrap();
    assert_eq!(escalated, TransitionOutcome::Applied);
    assert_eq!(
        state_of(&pool, old).await,
        ShiftState::RequiresManualReconciliation
    );
    assert_eq!(detached(&pool, FN).await, vec![old]);
    assert_eq!(cash_of(&pool, old).await, 1_000, "no drawer on edge 14");

    let released = release_detached(&pool, FN, old).await.unwrap();
    assert_eq!(released, TransitionOutcome::Applied);
    assert_eq!(
        state_of(&pool, old).await,
        ShiftState::ClosingLocalPendingDrain
    );
    assert_eq!(detached(&pool, FN).await, vec![old]);
    assert_eq!(cash_of(&pool, old).await, 1_000);
    assert_eq!(shift_row(&pool, current).await, current_before);
    assert_eq!(rows_of(&pool, "node_state").await, node_before);
}

/// Every detached function refuses the register's CURRENT shift (it moves with the ordinary
/// service, which mirrors the projection), writing nothing.
#[tokio::test]
async fn every_detached_function_refuses_the_current_shift() {
    let (_dir, pool, closing) = register_closing_in_drain().await;
    let before = world(&pool).await;
    for to in [ShiftState::Closed, ShiftState::RequiresManualReconciliation] {
        assert_refused(
            &pool,
            &before,
            detached_move(&pool, FN, closing, ShiftState::ClosingLocalPendingDrain, to).await,
            "is the register's current shift",
        )
        .await;
    }

    let (_dir2, _path, pool) = fresh(&[FN]).await;
    let escalated = ShiftId::new();
    seed_shift(
        &pool,
        FN,
        escalated,
        ShiftState::RequiresManualReconciliation,
        0,
    )
    .await;
    seed_node_state(
        &pool,
        FN,
        ShiftState::RequiresManualReconciliation,
        Some(escalated),
    )
    .await;
    let before = world(&pool).await;
    assert_refused(
        &pool,
        &before,
        release_detached(&pool, FN, escalated).await,
        "is the register's current shift",
    )
    .await;
}

/// A detached shift moves by edge 13 or 14 only: any other move — whitelisted (edge 18
/// CLPD → OLPD, edge 8 OPENED → CLOSING) or not (CLPD → OPENED, OPENED → CLOSED) — is refused,
/// on a not-current row, writing nothing. A move whose `from` is not the row's state is a
/// `Conflict`, and the release of a row that is not in manual reconciliation too.
#[tokio::test]
async fn a_detached_shift_moves_by_edge_13_or_14_only() {
    let (_dir, pool, old, _current) = register_with_a_detached_shift().await;
    let before = world(&pool).await;
    for (from, to) in [
        (
            ShiftState::ClosingLocalPendingDrain,
            ShiftState::OpenedLocalPendingDrain,
        ),
        (ShiftState::ClosingLocalPendingDrain, ShiftState::Opened),
    ] {
        assert_refused(
            &pool,
            &before,
            detached_move(&pool, FN, old, from, to).await,
            "a detached shift moves only",
        )
        .await;
    }
    assert_eq!(
        release_detached(&pool, FN, old).await.unwrap(),
        TransitionOutcome::Conflict {
            observed: ShiftState::ClosingLocalPendingDrain
        }
    );
    assert_eq!(world(&pool).await, before);

    // A not-current OPENED row (the projection on a closed shift — a drift, built to reach it).
    let (_dir2, _path, pool) = fresh(&[FN]).await;
    let closed = ShiftId::new();
    let stray = ShiftId::new();
    seed_shift(&pool, FN, closed, ShiftState::Closed, 0).await;
    seed_shift(&pool, FN, stray, ShiftState::Opened, 0).await;
    seed_node_state(&pool, FN, ShiftState::Closed, Some(closed)).await;
    let before = world(&pool).await;
    for (from, to) in [
        (ShiftState::Opened, ShiftState::Closing),
        (ShiftState::Opened, ShiftState::Closed),
    ] {
        assert_refused(
            &pool,
            &before,
            detached_move(&pool, FN, stray, from, to).await,
            "a detached shift moves only",
        )
        .await;
    }
    assert_eq!(
        detached_move(
            &pool,
            FN,
            stray,
            ShiftState::ClosingLocalPendingDrain,
            ShiftState::Closed
        )
        .await
        .unwrap(),
        TransitionOutcome::Conflict {
            observed: ShiftState::Opened
        }
    );
    assert_eq!(world(&pool).await, before);
}

/// The detached moves refuse another register's row, and a register without a projection.
#[tokio::test]
async fn the_detached_moves_refuse_another_registers_shift() {
    let (_dir, pool, old, _current) = register_with_a_detached_shift().await;
    seed_node_state(&pool, OTHER_FN, ShiftState::Closed, None).await;
    let before = world(&pool).await;
    assert_refused(
        &pool,
        &before,
        detached_move(
            &pool,
            OTHER_FN,
            old,
            ShiftState::ClosingLocalPendingDrain,
            ShiftState::Closed,
        )
        .await,
        &format!("belongs to register {FN}"),
    )
    .await;
    assert_refused(
        &pool,
        &before,
        release_detached(&pool, OTHER_FN, old).await,
        &format!("belongs to register {FN}"),
    )
    .await;

    let (_dir2, _path, pool) = fresh(&[FN]).await;
    let lone = ShiftId::new();
    seed_shift(&pool, FN, lone, ShiftState::ClosingLocalPendingDrain, 0).await;
    let before = world(&pool).await;
    assert_refused(
        &pool,
        &before,
        detached_move(
            &pool,
            FN,
            lone,
            ShiftState::ClosingLocalPendingDrain,
            ShiftState::Closed,
        )
        .await,
        "no node_state row",
    )
    .await;
}

// ─── invariant_scan on a ledger the write path left ─────────────────────────────────────────

const SCAN_FN: &str = "4000005311";
const SELL_PAYLOAD: &str = r#"{"items":[{"code":"item-1","name":"Test item","price_kop":15000,"quantity_thousandths":1000,"sum_kop":15000}],"payments":[{"name":"Cash","sum_kop":15000,"type_code":"0"}]}"#;
const FIXTURE_CERT_DER: &[u8] = include_bytes!("fixtures/SELF_SIGNED_ENC_6929.cer");

struct FixtureLoader;
#[async_trait]
impl OperatorKeyLoader for FixtureLoader {
    async fn load(
        &self,
        operator_id: &str,
        _key_path: &Path,
        _password: &[u8],
    ) -> Result<SigningContext, KeyLoadFailure> {
        let mut ctx = det_signing_ctx_for(operator_id);
        ctx.session = SigningSession::new_for_test(
            operator_id.to_string(),
            [7u8; 32],
            FIXTURE_CERT_DER.to_vec(),
        );
        Ok(ctx)
    }
}

fn scan_entry(op: &str, payload: &str, idem: &str, total: Option<i64>) -> NewInboxEntry {
    NewInboxEntry {
        request_id: *RequestId::new().as_bytes(),
        fiscal_number: SCAN_FN.into(),
        protocol: Protocol::Rest,
        operation_type: op.into(),
        idempotency_key: idem.into(),
        payload_json: payload.into(),
        payload_sha256_canonical: Sha256::digest(payload.as_bytes()).into(),
        correlation_id: None,
        signed_by_cashier_id: Some(CASHIER.into()),
        driver_id: Some("drv-test".into()),
        business_ts: Some("2026-12-20T12:00:00Z".into()),
        total_sum_kop: total,
    }
}

async fn drive(
    wp: &dyn WritePathEntry,
    pool: &SqlitePool,
    e: NewInboxEntry,
) -> Result<FiscalOutcome, FiscalError> {
    let row = match inbox::insert(pool, &e).await.unwrap() {
        InboxInsertOutcome::Created(row) => row,
        other => panic!("expected a fresh inbox row, got {other:?}"),
    };
    wp.fiscalize(&row).await
}

/// The real write path: an online shift open, the link lost, an offline cash sale and an
/// offline Z — the shift is closing in the drain, its Z `OFFLINE_LOCAL_ACK` in the open offline
/// session, exactly as the write path leaves it. The scan is clean there. Then the shift is
/// detached (`create_shift_beside_closing_tx`, the new shift `CREATED`): what the oracle says
/// about that ledger TODAY is pinned below — slice 4 owns the oracle and changes this pin
/// consciously.
#[tokio::test]
async fn invariant_scan_on_a_ledger_with_a_detached_shift_today() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir
        .path()
        .join("scan.db")
        .display()
        .to_string()
        .replace('\\', "/");
    let toml = format!(
        "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"{db}\"\n\
         secure_db_path = \"{db}_secure\"\n\n[admin_ui]\nenabled = false\n\
         listen = \"127.0.0.1:8445\"\n"
    );
    let app = App::boot(AppConfig::from_toml(&toml).unwrap())
        .await
        .unwrap();
    fn_cfg::insert(
        app.db(),
        &fn_cfg::NewFnConfig {
            fiscal_number: SCAN_FN.into(),
            tax_number: "12345678".into(),
            vat_payer_inn: None,
            fiscal_mode: FiscalMode::Test,
            org_name: None,
            point_name: None,
            org_address: None,
            tsp_enabled: false,
            offline_enabled: true,
            national_check_enabled: false,
            min_offline_codes: 0,
            max_offline_codes: 0,
        },
    )
    .await
    .unwrap();
    ops_repo::insert(
        app.db_secure(),
        &ops_repo::NewOperator {
            operator_id: CASHIER.into(),
            fiscal_number: SCAN_FN.into(),
            name: "Cashier".into(),
            key_path: "/nonexistent/k1.dat".into(),
            key_pass_enc: Coding::encode(b"made-up").unwrap(),
        },
    )
    .await
    .unwrap();
    let dps: Arc<dyn DpsChannel> = Arc::new(
        StubDpsChannel::with_queue(vec![Ok(ack("DPS-SFN-OPEN"))]).with_last_chk_queue(vec![Ok(
            CheckAck {
                id: "DPS-SFN-OPEN".into(),
                id_sign: vec![],
                data_sign: vec![0xDE; 64],
            },
        )]),
    );
    let registry = BindingsRegistry::build_from_db(app.db_secure(), app.db(), dps, &FixtureLoader)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO node_state (fiscal_number, mode, shift_state, current_shift_id, next_lnd, \
            backend_profile_id, transport_profile_id) VALUES (?, ?, ?, NULL, 1, 'b', 't')",
    )
    .bind(SCAN_FN)
    .bind(NodeMode::Online.as_str())
    .bind(ShiftState::Closed.as_str())
    .execute(app.db())
    .await
    .unwrap();
    let wp = production_write_path_with_clock(
        app.clone(),
        Arc::new(registry),
        Arc::new(prro::services::time_budget::FixedClock::from_rfc3339(
            "2026-12-20T12:30:00Z",
        )),
    );

    let open = drive(
        &*wp,
        app.db(),
        scan_entry("SHIFT_OPEN", r#"{"opening_sum_kop":0}"#, "scan-open", None),
    )
    .await
    .expect("online shift open");
    assert_eq!(open.document_state, DocState::Ack);
    prro::admin::go_offline(app.db(), SCAN_FN, "the link is lost")
        .await
        .unwrap();
    let codes: Vec<String> = (0..10).map(|i| format!("SCAN-CODE-{i}")).collect();
    prro::admin::seed_dps_offline_codes(app.db(), SCAN_FN, &codes)
        .await
        .unwrap();
    let sale = drive(
        &*wp,
        app.db(),
        scan_entry("SELL", SELL_PAYLOAD, "scan-sell", Some(15_000)),
    )
    .await
    .expect("offline sale");
    assert_eq!(sale.document_state, DocState::OfflineLocalAck);
    let z = drive(&*wp, app.db(), scan_entry("Z_REPORT", "{}", "scan-z", None))
        .await
        .expect("offline Z");
    assert_eq!(z.document_state, DocState::OfflineLocalAck);
    let (state, current) = projection(app.db(), SCAN_FN).await;
    assert_eq!(state, "CLOSING_LOCAL_PENDING_DRAIN");
    let closing = ShiftId::from_bytes(current.unwrap().try_into().unwrap());

    let at_the_offline_z = prro::db::invariant_scan::scan(app.db()).await.unwrap();
    eprintln!("TRACE scan at the offline Z: {at_the_offline_z:?}");
    assert_eq!(
        at_the_offline_z,
        vec![],
        "the write path's own ledger is clean"
    );

    let new = ShiftId::new();
    with_immediate(app.db(), move |tx| {
        Box::pin(async move {
            svc::create_shift_beside_closing_tx(
                tx,
                SCAN_FN,
                new,
                closing,
                "OFFLINE",
                CASHIER,
                0,
                CashCarryMode::Reset,
            )
            .await
        })
    })
    .await
    .unwrap();
    let with_a_detached_shift = prro::db::invariant_scan::scan(app.db()).await.unwrap();
    eprintln!("TRACE scan with a detached shift: {with_a_detached_shift:?}");
    assert_eq!(
        with_a_detached_shift,
        vec![],
        "today's oracle on a ledger with a detached shift"
    );
}
