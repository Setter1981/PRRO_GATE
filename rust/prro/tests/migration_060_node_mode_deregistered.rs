//! Migration 060 — `node_state.mode` learns `DEREGISTERED` and never leaves it.
//!
//! The table is rebuilt, so what a rebuild may lose is what is pinned here: on a database migrated
//! up to 059 with a register in EVERY mode, every column of every row filled with something other
//! than its default, the rows, the columns and the triggers are the same after it; the reverse
//! script gives the table back as it was, and is REFUSED while a register is deregistered.

use std::path::{Path, PathBuf};
use std::str::FromStr;

use prro::db::migrations_undo::{undo_for_target, UndoError, UndoOutcome, UndoSet};
use prro::db::models::enums::{NodeMode, ShiftState};
use prro::db::repositories::node_state;
use prro::db::tx::with_immediate;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePool, SqlitePoolOptions};

/// The modes `node_state` could hold before 060.
const MODES_BEFORE: [&str; 7] = [
    "ONLINE",
    "GOING_OFFLINE",
    "OFFLINE",
    "GOING_ONLINE",
    "BLOCKED",
    "STOP_MODE",
    "CRYPTO_DEGRADED",
];

const FINAL: &str = "node_state_deregistered_is_final";
const FINAL_SAYS: &str = "node_state.mode DEREGISTERED is final";
const GUARD: &str = "a_deregistered_register_exists_the_way_back_is_refused";

fn fiscal_number(i: usize) -> String {
    format!("40000006{i:02}")
}

async fn raw_pool(path: &Path) -> SqlitePool {
    let opts = SqliteConnectOptions::from_str(&format!("sqlite:{}", path.display()))
        .unwrap()
        .create_if_missing(true)
        .foreign_keys(true);
    SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(opts)
        .await
        .unwrap()
}

async fn migrator_up_to(last: i64) -> sqlx::migrate::Migrator {
    let mut m = sqlx::migrate::Migrator::new(Path::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/migrations"
    )))
    .await
    .unwrap();
    m.migrations = std::borrow::Cow::Owned(
        m.migrations
            .iter()
            .filter(|x| x.version <= last)
            .cloned()
            .collect(),
    );
    m
}

/// A database of 059 with one register per mode, every column of its state row non-default.
async fn filled(dir: &tempfile::TempDir) -> (PathBuf, SqlitePool) {
    let path = dir.path().join("rebuild.db");
    let pool = raw_pool(&path).await;
    migrator_up_to(59).await.run(&pool).await.unwrap();
    for (i, mode) in MODES_BEFORE.iter().enumerate() {
        let n = i64::try_from(i).unwrap();
        sqlx::query(
            "INSERT INTO fiscal_number_config(fiscal_number, tax_number, fiscal_mode) \
             VALUES (?, '12345678', 'test')",
        )
        .bind(fiscal_number(i))
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO node_state (fiscal_number, mode, shift_state, current_shift_id, \
                current_offline_session_id, next_lnd, backend_profile_id, transport_profile_id, \
                readiness_state, recovery_stage, current_month_offline_seconds, \
                last_known_unsigned_xml_sha256, last_fs_ping_at, updated_at, \
                next_z_report_number, delivery_generation, active_delivery_reservation_id) \
             VALUES (?, ?, 'REQUIRES_MANUAL_RECONCILIATION', ?, ?, ?, ?, ?, 'DEGRADED', 'PHASE2', \
                ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(fiscal_number(i))
        .bind(mode)
        .bind(vec![0x10 + i as u8; 16])
        .bind(vec![0x20 + i as u8; 16])
        .bind(100 + n)
        .bind(format!("backend-{i}"))
        .bind(format!("transport-{i}"))
        .bind(3600 + n)
        .bind(vec![0x30 + i as u8; 32])
        .bind(format!("2026-12-0{}T01:02:03Z", i + 1))
        .bind(format!("2020-01-0{} 04:05:06", i + 1))
        .bind(50 + n)
        .bind(7 + n)
        .bind(vec![0x40 + i as u8; 16])
        .execute(&pool)
        .await
        .unwrap();
    }
    (path, pool)
}

/// The table's columns: name, type, NOT NULL, default, primary key — in order.
async fn columns(pool: &SqlitePool) -> Vec<(String, String, i64, Option<String>, i64)> {
    sqlx::query_as(
        "SELECT name, type, \"notnull\", dflt_value, pk FROM pragma_table_info('node_state') \
         ORDER BY cid",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

/// Every row, every column as SQLite quotes it.
async fn rows(pool: &SqlitePool) -> Vec<String> {
    let all = columns(pool)
        .await
        .iter()
        .map(|c| format!("quote(\"{}\")", c.0))
        .collect::<Vec<_>>()
        .join(" || '|' || ");
    sqlx::query_scalar(&format!(
        "SELECT {all} FROM node_state ORDER BY fiscal_number"
    ))
    .fetch_all(pool)
    .await
    .unwrap()
}

/// What hangs on the table besides itself, the text without its whitespace.
async fn objects(pool: &SqlitePool) -> Vec<(String, String)> {
    let raw: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT name, sql FROM sqlite_master \
         WHERE tbl_name = 'node_state' AND name <> 'node_state' ORDER BY name",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    raw.into_iter()
        .map(|(name, sql)| {
            let sql = sql.unwrap_or_default();
            (name, sql.split_whitespace().collect::<Vec<_>>().join(" "))
        })
        .collect()
}

async fn foreign_keys_are_clean(pool: &SqlitePool) {
    let broken: Vec<(String,)> = sqlx::query_as("SELECT \"table\" FROM pragma_foreign_key_check")
        .fetch_all(pool)
        .await
        .unwrap();
    assert_eq!(broken, vec![], "PRAGMA foreign_key_check");
}

fn the_program_without_060() -> std::collections::BTreeSet<i64> {
    UndoSet::embedded()
        .migrations
        .iter()
        .map(|m| m.version)
        .filter(|v| *v < 60)
        .collect()
}

#[tokio::test]
async fn a_register_in_every_mode_survives_the_rebuild_column_for_column() {
    let dir = tempfile::tempdir().unwrap();
    let (_path, pool) = filled(&dir).await;
    let (columns_before, rows_before, objects_before) =
        (columns(&pool).await, rows(&pool).await, objects(&pool).await);
    assert_eq!(rows_before.len(), MODES_BEFORE.len());
    for (i, column) in columns_before.iter().enumerate() {
        let default = column.3.as_deref().unwrap_or("NULL");
        for row in &rows_before {
            let value = row.split('|').nth(i).unwrap();
            assert_ne!(value, default, "{} is filled with its default", column.0);
        }
    }

    migrator_up_to(60).await.run(&pool).await.unwrap();

    assert_eq!(columns(&pool).await, columns_before);
    pretty_assertions::assert_eq!(rows(&pool).await, rows_before);
    let mut expected: Vec<String> = objects_before.iter().map(|o| o.0.clone()).collect();
    expected.push(FINAL.to_string());
    expected.sort();
    let after = objects(&pool).await;
    assert_eq!(
        after.iter().map(|o| o.0.clone()).collect::<Vec<_>>(),
        expected,
        "the triggers of 001, 033 and 034, and the new one"
    );
    for old in &objects_before {
        assert!(after.contains(old), "changed: {old:?}");
    }
    foreign_keys_are_clean(&pool).await;

    // The carried constraints still bite.
    for (sql, says) in [
        (
            "UPDATE node_state SET mode = 'GONE'",
            "CHECK constraint failed",
        ),
        (
            "UPDATE node_state SET shift_state = 'GONE'",
            "CHECK constraint failed",
        ),
        (
            "UPDATE node_state SET next_lnd = 0",
            "CHECK constraint failed",
        ),
        (
            "UPDATE node_state SET next_z_report_number = 0",
            "CHECK constraint failed",
        ),
        (
            "UPDATE node_state SET last_known_unsigned_xml_sha256 = x'00'",
            "CHECK constraint failed",
        ),
        (
            "UPDATE node_state SET delivery_generation = 1",
            "monotonic",
        ),
        (
            "UPDATE node_state SET active_delivery_reservation_id = x'00'",
            "must be NULL or 16 bytes",
        ),
        (
            "UPDATE node_state SET next_lnd = 'many'",
            "cannot store TEXT value in INTEGER column",
        ),
        (
            "UPDATE node_state SET fiscal_number = '4999999999' WHERE fiscal_number = '4000000600'",
            "FOREIGN KEY constraint failed",
        ),
    ] {
        let err = sqlx::query(sql).execute(&pool).await.expect_err(sql);
        assert!(err.to_string().contains(says), "{sql}: {err}");
    }
    pretty_assertions::assert_eq!(rows(&pool).await, rows_before, "every refusal left the rows");
}

#[tokio::test]
async fn the_way_back_gives_the_table_back() {
    let dir = tempfile::tempdir().unwrap();
    let (path, pool) = filled(&dir).await;
    let before = (columns(&pool).await, rows(&pool).await, objects(&pool).await);
    migrator_up_to(60).await.run(&pool).await.unwrap();

    let outcome = undo_for_target(&path, &the_program_without_060(), &UndoSet::embedded())
        .await
        .expect("no deregistered register: the way back passes");
    assert!(
        matches!(&outcome, UndoOutcome::Reversed { versions, .. } if *versions == [60]),
        "{outcome:?}"
    );
    pretty_assertions::assert_eq!(
        (columns(&pool).await, rows(&pool).await, objects(&pool).await),
        before
    );
    foreign_keys_are_clean(&pool).await;
    sqlx::query("UPDATE node_state SET mode = 'DEREGISTERED'")
        .execute(&pool)
        .await
        .expect_err("the previous structure does not know the mode");
}

#[tokio::test]
async fn the_way_back_is_refused_while_a_register_is_deregistered() {
    let dir = tempfile::tempdir().unwrap();
    let (path, pool) = filled(&dir).await;
    migrator_up_to(60).await.run(&pool).await.unwrap();
    // ONE of the seven is enough.
    sqlx::query("UPDATE node_state SET mode = 'DEREGISTERED' WHERE fiscal_number = ?")
        .bind(fiscal_number(3))
        .execute(&pool)
        .await
        .unwrap();
    let before = (columns(&pool).await, rows(&pool).await, objects(&pool).await);

    let err = undo_for_target(&path, &the_program_without_060(), &UndoSet::embedded())
        .await
        .expect_err("a deregistered register refuses the way back");
    assert!(
        matches!(&err, UndoError::Script { version: 60, file, .. }
            if file == "060_node_mode_deregistered.sql"),
        "{err}"
    );
    assert!(
        err.to_string().contains(GUARD),
        "the guard speaks first, before the old CHECK could: {err}"
    );
    pretty_assertions::assert_eq!(
        (columns(&pool).await, rows(&pool).await, objects(&pool).await),
        before,
        "nothing was changed"
    );
    let guard_table: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_master WHERE name = 'undo_060_guard'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(guard_table, 0);
}

/// Entered from every mode and left by nothing: not by a bare UPDATE, not by the two setters that
/// write over any mode, not by either initialiser.
#[tokio::test]
async fn the_database_refuses_every_way_out_of_the_mode() {
    let dir = tempfile::tempdir().unwrap();
    let (_path, pool) = filled(&dir).await;
    migrator_up_to(60).await.run(&pool).await.unwrap();
    let entered = sqlx::query("UPDATE node_state SET mode = 'DEREGISTERED'")
        .execute(&pool)
        .await
        .expect("entered from every mode");
    assert_eq!(entered.rows_affected(), 7);
    // The rest of the row is not frozen by the database, and the mode over itself is no change.
    sqlx::query("UPDATE node_state SET mode = 'DEREGISTERED', last_fs_ping_at = NULL")
        .execute(&pool)
        .await
        .unwrap();

    for mode in MODES_BEFORE {
        let err = sqlx::query("UPDATE node_state SET mode = ? WHERE fiscal_number = ?")
            .bind(mode)
            .bind(fiscal_number(0))
            .execute(&pool)
            .await
            .expect_err(mode);
        assert!(err.to_string().contains(FINAL_SAYS), "{mode}: {err}");
    }

    let register = fiscal_number(0);
    let refused = |what: &str, error: String| {
        assert!(error.contains(FINAL_SAYS), "{what}: {error}");
    };
    let err = node_state::upsert_initial(&pool, &register, NodeMode::Online, ShiftState::Closed, 1)
        .await
        .expect_err("upsert_initial");
    refused("upsert_initial", err.to_string());
    for what in [
        "set_mode_blocked_tx",
        "set_mode_stop_mode_tx",
        "upsert_initial_tx",
    ] {
        let register = register.clone();
        let err = with_immediate(&pool, move |tx| {
            Box::pin(async move {
                match what {
                    "set_mode_blocked_tx" => {
                        node_state::set_mode_blocked_tx(tx, &register).await?;
                    }
                    "set_mode_stop_mode_tx" => {
                        node_state::set_mode_stop_mode_tx(tx, &register).await?;
                    }
                    _ => {
                        node_state::upsert_initial_tx(
                            tx,
                            &register,
                            NodeMode::Online,
                            ShiftState::Closed,
                            1,
                        )
                        .await?;
                    }
                }
                Ok::<(), anyhow::Error>(())
            })
        })
        .await
        .expect_err(what);
        refused(what, format!("{err:#}"));
    }
    let still: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM node_state WHERE mode = 'DEREGISTERED'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(still, 7);
}
