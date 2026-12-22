//! Migration 057 — `ux_fd_fn_zrn` no longer counts a Z a "not accepted" ruling took out of the
//! chain: `CANCELLED`, or in manual reconciliation AND ruled out (`chain_superseded_at`).
//!
//! * The upgrade of a database at 056, document state by document state: which rows hold their
//!   number. Two live or issued Z reports of one register never share one.
//! * The way back is never refused: a dead Z loses its number where 050's index would collide on it
//!   — another Z carries it, or the counter hands it out next — and nowhere else; no signed byte and
//!   no counter moves.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use prro::db::migrations_undo::{undo_for_target, UndoOutcome, UndoSet};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePool, SqlitePoolOptions};

const FN: &str = "4000000057";
/// Another register of the same database: its numbers are its own.
const OTHER: &str = "4000000058";
const RMR: &str = "REQUIRES_MANUAL_RECONCILIATION";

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
        "INSERT INTO fiscal_number_config(fiscal_number, tax_number, fiscal_mode) \
         VALUES ('4000000058', '12345678', 'test')",
        "INSERT INTO node_state(fiscal_number, mode, shift_state, next_lnd, \
            next_z_report_number) VALUES ('4000000058', 'ONLINE', 'CLOSED', 50, 2)",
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
    insert_z_of(pool, FN, lnd, state, ruled_out, z).await
}

/// [`insert_z`] on the register `fiscal_number`, with its signed document.
async fn insert_z_of(
    pool: &SqlitePool,
    fiscal_number: &str,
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
    .bind(fiscal_number)
    .bind(lnd)
    .bind(state)
    .bind(z)
    .bind(ruled_out.then_some("2026-12-22 00:00:00"))
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO document_files (document_id, kind, content) \
         SELECT document_id, 'SIGNED_XML', CAST(? AS BLOB) FROM fiscal_documents \
         WHERE fiscal_number = ? AND lnd = ?",
    )
    .bind(format!("<Z NO=\"{z}\"/> signed at {lnd}"))
    .bind(fiscal_number)
    .bind(lnd)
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
    sqlx::query_scalar("SELECT next_z_report_number FROM node_state WHERE fiscal_number = ?")
        .bind(FN)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Every Z row as (register, lnd, state, number, the ruling's mark, its signed bytes).
type ZRow = (String, i64, String, Option<i64>, Option<String>, Vec<u8>);

async fn z_rows(pool: &SqlitePool) -> Vec<ZRow> {
    sqlx::query_as(
        "SELECT d.fiscal_number, d.lnd, d.state, d.z_report_number, d.chain_superseded_at, \
            f.content FROM fiscal_documents d \
         JOIN document_files f ON f.document_id = d.document_id AND f.kind = 'SIGNED_XML' \
         ORDER BY d.fiscal_number, d.lnd",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

/// The way back to the program without 057, never refused: 050's index is back, the counter has not
/// moved, the Z rows are as they were but for the number of `FN`'s `cleared` (by lnd), and the number
/// the previous program signs its next Z with is free.
async fn back_clears(path: &Path, pool: &SqlitePool, cleared: &[i64]) {
    let mut rows = z_rows(pool).await;
    let counter = next_z(pool).await;
    for row in &mut rows {
        if row.0 == FN && cleared.contains(&row.1) {
            row.3 = None;
        }
    }
    let outcome = back(path).await;
    assert!(
        matches!(&outcome, UndoOutcome::Reversed { versions, .. } if *versions == [57]),
        "{outcome:?}"
    );
    let index = index_sql(pool).await;
    assert!(
        index.contains("state <> 'REJECTED'") && !index.contains("CANCELLED"),
        "{index}"
    );
    assert_eq!(z_rows(pool).await, rows);
    assert_eq!(next_z(pool).await, counter);
    insert_z(pool, 40, "SENDING", false, counter).await.unwrap();
}

/// The way back to the program without 057.
async fn back(path: &Path) -> UndoOutcome {
    let set = UndoSet::embedded();
    let target: BTreeSet<i64> = set
        .migrations
        .iter()
        .map(|m| m.version)
        .filter(|v| *v != 57)
        .collect();
    undo_for_target(path, &target, &set)
        .await
        .expect("the way back is never refused")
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

/// A dead Z and the Z that carried its number after it: the way back passes, the dead one's column is
/// cleared. (The name is from when a guard refused it; tests are not renamed.)
#[tokio::test]
async fn the_way_back_is_refused_while_a_number_is_shared() {
    for (state, ruled_out) in [("CANCELLED", false), (RMR, true)] {
        let dir = tempfile::tempdir().unwrap();
        let (path, pool) = upgraded(&dir).await;
        insert_z(&pool, 5, state, ruled_out, 6).await.unwrap();
        insert_z(&pool, 6, "ACK", false, 6).await.unwrap();
        back_clears(&path, &pool, &[5]).await;
        pool.close().await;
    }
}

/// Given back and not used yet: the counter stands on the dead Zs' lowest number. They are cleared,
/// the counter stays — the previous program's next Z carries the number, no gap. A REJECTED document
/// shares its number under 050 too and keeps it.
#[tokio::test]
async fn the_way_back_puts_the_index_and_the_counter_back() {
    let dir = tempfile::tempdir().unwrap();
    let (path, pool) = upgraded(&dir).await;
    insert_z(&pool, 4, "REJECTED", false, 5).await.unwrap();
    insert_z(&pool, 5, "ACK", false, 5).await.unwrap();
    insert_z(&pool, 6, RMR, true, 6).await.unwrap();
    insert_z(&pool, 7, "CANCELLED", false, 7).await.unwrap();
    sqlx::query("UPDATE node_state SET next_z_report_number = 6 WHERE fiscal_number = ?")
        .bind(FN)
        .execute(&pool)
        .await
        .unwrap();
    back_clears(&path, &pool, &[6, 7]).await;
    pool.close().await;
}

/// The give-back was refused (the counter is past the number): a gap, and the dead Z's column is its
/// record — kept. Another register's Z with that number, or its low counter, does not count.
#[tokio::test]
async fn a_number_left_as_a_gap_is_kept_on_the_way_back() {
    for (state, ruled_out) in [("CANCELLED", false), (RMR, true)] {
        let dir = tempfile::tempdir().unwrap();
        let (path, pool) = upgraded(&dir).await;
        insert_z(&pool, 5, state, ruled_out, 6).await.unwrap();
        insert_z_of(&pool, OTHER, 1, "ACK", false, 6).await.unwrap();
        back_clears(&path, &pool, &[]).await;
        pool.close().await;
    }
}

/// A number given back, carried again by a Z that was ruled out as well, and then left as a gap: two
/// dead Zs hold it and no live one does. The last keeps it — without that rule 050's index could not
/// be created.
#[tokio::test]
async fn of_two_dead_zs_with_one_number_the_last_keeps_it_on_the_way_back() {
    let dir = tempfile::tempdir().unwrap();
    let (path, pool) = upgraded(&dir).await;
    insert_z(&pool, 5, RMR, true, 6).await.unwrap();
    insert_z(&pool, 6, "CANCELLED", false, 6).await.unwrap();
    back_clears(&path, &pool, &[5]).await;
    pool.close().await;
}
