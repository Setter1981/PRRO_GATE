//! Migration 057 — `ux_fd_fn_zrn` no longer counts a Z a "not accepted" ruling took out of the
//! chain: `CANCELLED`, or in manual reconciliation AND ruled out (`chain_superseded_at`).
//!
//! * The upgrade of a database at 056, document state by document state: which rows hold their
//!   number. Two live or issued Z reports of one register never share one.
//! * The way back: refused by the reverse script's guard while a number is shared; otherwise 050's
//!   index is back, and a counter standing on a ruled-out Z's number is raised past it — the
//!   previous program could not sign a Z with that number.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use prro::db::migrations_undo::{undo_for_target, UndoError, UndoOutcome, UndoSet};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePool, SqlitePoolOptions};

const FN: &str = "4000000057";
const RMR: &str = "REQUIRES_MANUAL_RECONCILIATION";
const GUARD: &str = "a_ruled_out_z_number_was_carried_again_the_way_back_is_refused";

/// A database at 056 with the register, then — by the gateway's own open — at 057.
async fn upgraded(dir: &tempfile::TempDir) -> (PathBuf, SqlitePool) {
    let path = dir.path().join("upgrade.db");
    let opts = SqliteConnectOptions::from_str(&format!("sqlite:{}", path.display()))
        .unwrap()
        .create_if_missing(true)
        .foreign_keys(true);
    let old = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(opts)
        .await
        .unwrap();
    let mut m = sqlx::migrate!("./migrations");
    m.migrations = m
        .migrations
        .iter()
        .filter(|x| x.version != 57)
        .cloned()
        .collect::<Vec<_>>()
        .into();
    m.run(&old).await.unwrap();
    for sql in [
        "INSERT INTO fiscal_number_config(fiscal_number, tax_number, fiscal_mode) \
         VALUES ('4000000057', '12345678', 'test')",
        "INSERT INTO node_state(fiscal_number, mode, shift_state, next_lnd, \
            next_z_report_number) VALUES ('4000000057', 'ONLINE', 'CLOSED', 50, 7)",
    ] {
        sqlx::query(sql).execute(&old).await.unwrap();
    }
    // Before 057 a cancelled Z holds its number.
    insert_z(&old, 1, "CANCELLED", false, 3).await.unwrap();
    assert!(taken(insert_z(&old, 2, "ACK", false, 3).await));
    old.close().await;
    let pool = prro::db::open_pool(&path).await.unwrap();
    (path, pool)
}

/// A Z report at `lnd` in `state` with the number `z`; `ruled_out` — `chain_superseded_at` set.
async fn insert_z(
    pool: &SqlitePool,
    lnd: i64,
    state: &str,
    ruled_out: bool,
    z: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO fiscal_documents (document_id, request_id, fiscal_number, lnd, doc_type, \
            state, backend_profile_id, transport_profile_id, fs_mode, business_ts, payload_json, \
            payload_sha256_canonical, z_report_number, chain_superseded_at) \
         VALUES (randomblob(16), randomblob(16), ?, ?, 'Z_REPORT', ?, 'b', 't', 'ONLINE', \
            '2026-12-22T00:00:00Z', '{}', randomblob(32), ?, ?)",
    )
    .bind(FN)
    .bind(lnd)
    .bind(state)
    .bind(z)
    .bind(ruled_out.then_some("2026-12-22 00:00:00"))
    .execute(pool)
    .await
    .map(|_| ())
}

fn taken(r: Result<(), sqlx::Error>) -> bool {
    matches!(r, Err(sqlx::Error::Database(e)) if e.message().contains("UNIQUE"))
}

async fn index_sql(pool: &SqlitePool) -> String {
    sqlx::query_scalar("SELECT sql FROM sqlite_master WHERE name = 'ux_fd_fn_zrn'")
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn next_z(pool: &SqlitePool) -> i64 {
    sqlx::query_scalar("SELECT next_z_report_number FROM node_state")
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Every Z row, byte for byte as far as the way back may touch it.
async fn z_rows(pool: &SqlitePool) -> Vec<(i64, String, Option<i64>, Option<String>)> {
    sqlx::query_as(
        "SELECT lnd, state, z_report_number, chain_superseded_at FROM fiscal_documents \
         ORDER BY lnd",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

/// The way back to the program without 057.
async fn back(path: &Path) -> Result<UndoOutcome, UndoError> {
    let set = UndoSet::embedded();
    let target: BTreeSet<i64> = set
        .migrations
        .iter()
        .map(|m| m.version)
        .filter(|v| *v != 57)
        .collect();
    undo_for_target(path, &target, &set).await
}

#[tokio::test]
async fn only_a_dead_z_gives_its_number_up() {
    let dir = tempfile::tempdir().unwrap();
    let (_path, pool) = upgraded(&dir).await;
    // The cancelled Z of before the upgrade: its number is free now.
    insert_z(&pool, 2, "ACK", false, 3).await.unwrap();
    let mut lnd = 10;
    for (state, ruled_out, holds) in [
        ("REJECTED", false, false),
        ("CANCELLED", false, false),
        (RMR, true, false),
        // Nobody ruled on it: the tax service may have it.
        (RMR, false, true),
        // The mark alone frees nothing: the state is named too.
        ("SENDING", true, true),
        ("PREPARED", false, true),
        ("SIGNED", false, true),
        ("ENCRYPTED", false, true),
        ("SENDING", false, true),
        ("SENT", false, true),
        ("KVT1", false, true),
        ("KVT2", false, true),
        ("ACK", false, true),
        ("OFFLINE_LOCAL_ACK", false, true),
        ("ERROR_RETRYABLE", false, true),
        ("ABORTED", false, true),
    ] {
        // A number of its own for every case.
        let number = 90 + lnd;
        insert_z(&pool, lnd, state, ruled_out, number)
            .await
            .unwrap();
        let live = insert_z(&pool, lnd + 1, "ACK", false, number).await;
        assert_eq!(taken(live), holds, "{state} ruled_out={ruled_out}");
        if !holds {
            // The dead row beside the live one: it cannot be made a second issued one.
            let risen = sqlx::query(
                "UPDATE fiscal_documents SET state = 'ACK', chain_superseded_at = NULL \
                 WHERE lnd = ?",
            )
            .bind(lnd)
            .execute(&pool)
            .await
            .map(|_| ());
            assert!(taken(risen), "{state}");
        }
        lnd += 2;
    }
}

#[tokio::test]
async fn the_way_back_is_refused_while_a_number_is_shared() {
    for (state, ruled_out) in [("CANCELLED", false), (RMR, true)] {
        let dir = tempfile::tempdir().unwrap();
        let (path, pool) = upgraded(&dir).await;
        insert_z(&pool, 5, state, ruled_out, 6).await.unwrap();
        insert_z(&pool, 6, "ACK", false, 6).await.unwrap();
        let (rows, index) = (z_rows(&pool).await, index_sql(&pool).await);
        let err = back(&path).await.expect_err("a shared number");
        assert!(
            matches!(&err, UndoError::Script { version: 57, .. }),
            "{err}"
        );
        assert!(err.to_string().contains(GUARD), "{err}");
        assert_eq!(z_rows(&pool).await, rows, "nothing changed");
        assert_eq!(index_sql(&pool).await, index);
        assert_eq!(next_z(&pool).await, 7);
        pool.close().await;
    }
}

/// A REJECTED document shares its number under 050 too: it does not refuse the way back.
#[tokio::test]
async fn the_way_back_puts_the_index_and_the_counter_back() {
    for (given_back, counter_after) in [(true, 7), (false, 7)] {
        let dir = tempfile::tempdir().unwrap();
        let (path, pool) = upgraded(&dir).await;
        insert_z(&pool, 4, "REJECTED", false, 5).await.unwrap();
        insert_z(&pool, 5, "ACK", false, 5).await.unwrap();
        insert_z(&pool, 6, RMR, true, 6).await.unwrap();
        if given_back {
            sqlx::query("UPDATE node_state SET next_z_report_number = 6")
                .execute(&pool)
                .await
                .unwrap();
        }
        let rows = z_rows(&pool).await;
        let outcome = back(&path).await.unwrap();
        assert!(
            matches!(&outcome, UndoOutcome::Reversed { versions, .. } if *versions == [57]),
            "{outcome:?}"
        );
        let index = index_sql(&pool).await;
        assert!(
            index.contains("state <> 'REJECTED'") && !index.contains("CANCELLED"),
            "{index}"
        );
        assert_eq!(z_rows(&pool).await, rows, "no document changed");
        assert_eq!(
            next_z(&pool).await,
            counter_after,
            "given_back={given_back}"
        );
        // The number the previous program would sign the next Z with is free under its index.
        insert_z(&pool, 7, "SENDING", false, counter_after)
            .await
            .unwrap();
        pool.close().await;
    }
}
