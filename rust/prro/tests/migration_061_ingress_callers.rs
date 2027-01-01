//! Migration 061 — `ingress_caller_settings` and `caller_keys`: who may call a register's listener.
//! Pinned on an UPGRADE of a database migrated up to 060 that already holds a register: it has no
//! row, so it is called as before, and the tables refuse what no setting and no key may be. The
//! reverse script is round-tripped with every other one in `migrations_undo.rs`; here it is REFUSED
//! while a register answers the network, asks a key on this computer, or speaks HTTPS.

use std::path::PathBuf;
use std::str::FromStr;

use prro::db::migrations_undo::{undo_for_target, UndoError, UndoOutcome, UndoSet};
use prro::db::repositories::ingress_callers::{self, CallerSettings};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePool, SqlitePoolOptions};

const FN: &str = "4000000061";
const OTHER: &str = "4000000062";

async fn raw_pool(path: &std::path::Path) -> SqlitePool {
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

/// The real migration set up to and including `last`.
async fn migrate_up_to(pool: &SqlitePool, last: i64) {
    let mut m = sqlx::migrate::Migrator::new(std::path::Path::new(concat!(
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
    m.run(pool).await.unwrap();
}

async fn insert_key(pool: &SqlitePool, fiscal_number: &str, id: &str, hash: &str) -> bool {
    sqlx::query(
        "INSERT INTO caller_keys (fiscal_number, key_id, label, key_sha256, created_at) \
         VALUES (?, ?, 'till', ?, '2026-12-31T00:00:00Z')",
    )
    .bind(fiscal_number)
    .bind(id)
    .bind(hash)
    .execute(pool)
    .await
    .is_ok()
}

async fn insert_settings(pool: &SqlitePool, network: i64, key: i64, origins: &str) -> bool {
    sqlx::query(
        "INSERT INTO ingress_caller_settings \
         (fiscal_number, accept_network, key_required, allowed_origins, updated_at) \
         VALUES (?, ?, ?, ?, '2026-12-31T00:00:00Z')",
    )
    .bind(FN)
    .bind(network)
    .bind(key)
    .bind(origins)
    .execute(pool)
    .await
    .is_ok()
}

#[tokio::test]
async fn upgrade_from_060_leaves_a_register_as_it_was_and_the_tables_refuse_nonsense() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("upgrade.db");
    let old = raw_pool(&path).await;
    migrate_up_to(&old, 60).await;
    for fiscal_number in [FN, OTHER] {
        sqlx::query(
            "INSERT INTO fiscal_number_config(fiscal_number, tax_number, fiscal_mode) \
             VALUES (?, '12345678', 'test')",
        )
        .bind(fiscal_number)
        .execute(&old)
        .await
        .unwrap();
    }
    old.close().await;

    // The gateway opens it: 061 is applied.
    let pool = prro::db::open_pool(&path).await.unwrap();
    let settings = ingress_callers::settings(&pool, FN).await.unwrap();
    assert_eq!(settings, CallerSettings::default());
    assert!(!settings.asks_for_a_key());
    assert!(ingress_callers::network_registers(&pool)
        .await
        .unwrap()
        .is_empty());
    assert!(ingress_callers::list_keys(&pool, FN)
        .await
        .unwrap()
        .is_empty());

    for (network, key, origins) in [(2, 0, "[]"), (0, -1, "[]"), (0, 0, "{}"), (0, 0, "[")] {
        assert!(!insert_settings(&pool, network, key, origins).await);
    }
    assert!(insert_settings(&pool, 1, 0, "[\"https://shop.example\"]").await);
    let settings = ingress_callers::settings(&pool, FN).await.unwrap();
    assert!(settings.asks_for_a_key(), "on the network always");
    assert_eq!(settings.allowed_origins, ["https://shop.example"]);
    // HTTPS is off until somebody turns it on.
    assert!(!settings.tls);
    for (tls, taken) in [(2, false), (-1, false), (1, true)] {
        let set = sqlx::query("UPDATE ingress_caller_settings SET tls = ?")
            .bind(tls)
            .execute(&pool)
            .await;
        assert_eq!(set.is_ok(), taken, "{tls}");
    }
    let over_https = ingress_callers::tls_registers(&pool).await.unwrap();
    assert!(over_https.contains(FN) && over_https.len() == 1);
    let settings = ingress_callers::settings(&pool, FN).await.unwrap();
    assert!(settings.tls && settings.asks_for_a_key(), "HTTPS is no key");

    let hash = "0a".repeat(32);
    for wrong in ["", "0a", &"0A".repeat(32), &"0g".repeat(32)] {
        assert!(!insert_key(&pool, FN, "k1", wrong).await, "{wrong:?}");
    }
    assert!(!insert_key(&pool, "4999999999", "k1", &hash).await);
    assert!(insert_key(&pool, FN, "k1", &hash).await);
    assert!(
        !insert_key(&pool, OTHER, "k1", &hash).await,
        "one key, one register"
    );
    assert!(!insert_key(&pool, FN, "k1", &"0b".repeat(32)).await);
    // An id is the register's own.
    assert!(insert_key(&pool, OTHER, "k1", &"0c".repeat(32)).await);
    assert_eq!(
        ingress_callers::live_key_hashes(&pool, FN).await.unwrap(),
        [hash]
    );

    // The rows do not keep their register from being deleted, and go with it.
    sqlx::query("DELETE FROM fiscal_number_config WHERE fiscal_number = ?")
        .bind(FN)
        .execute(&pool)
        .await
        .unwrap();
    let left: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT COUNT(*) FROM ingress_caller_settings), (SELECT COUNT(*) FROM caller_keys)",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(left, (0, 1));
}

// ---------------------------------------------------------------------------
// The way back
// ---------------------------------------------------------------------------

const GUARD: &str =
    "a_register_accepts_the_network_or_asks_a_key_or_speaks_https_the_way_back_is_refused";

/// A database of 061 with two registers, a key each. `FN` has all three settings off; `OTHER` has
/// what is given: ONE register is enough to refuse.
async fn in_use(
    dir: &tempfile::TempDir,
    network: i64,
    key: i64,
    https: i64,
) -> (PathBuf, SqlitePool) {
    let path = dir.path().join("way_back.db");
    let pool = raw_pool(&path).await;
    migrate_up_to(&pool, 61).await;
    for (fiscal_number, hash, set) in [
        (FN, "0a".repeat(32), [0, 0, 0]),
        (OTHER, "0b".repeat(32), [network, key, https]),
    ] {
        sqlx::query(
            "INSERT INTO fiscal_number_config(fiscal_number, tax_number, fiscal_mode) \
             VALUES (?, '12345678', 'test')",
        )
        .bind(fiscal_number)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO ingress_caller_settings \
             (fiscal_number, accept_network, key_required, allowed_origins, tls, updated_at) \
             VALUES (?, ?, ?, '[\"https://shop.example\"]', ?, '2026-12-31T00:00:00Z')",
        )
        .bind(fiscal_number)
        .bind(set[0])
        .bind(set[1])
        .bind(set[2])
        .execute(&pool)
        .await
        .unwrap();
        assert!(insert_key(&pool, fiscal_number, "k1", &hash).await);
    }
    (path, pool)
}

/// The database's whole structure, and every row of the two tables as SQLite quotes it.
async fn whole(pool: &SqlitePool) -> (Vec<(String, Option<String>)>, Vec<String>, Vec<String>) {
    let structure = sqlx::query_as("SELECT name, sql FROM sqlite_master ORDER BY name")
        .fetch_all(pool)
        .await
        .unwrap();
    let settings = sqlx::query_scalar(
        "SELECT quote(fiscal_number) || quote(accept_network) || quote(key_required) \
             || quote(allowed_origins) || quote(tls) || quote(updated_at) \
         FROM ingress_caller_settings ORDER BY fiscal_number",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    let keys = sqlx::query_scalar(
        "SELECT quote(fiscal_number) || quote(key_id) || quote(label) || quote(key_sha256) \
             || quote(created_at) || quote(revoked_at) \
         FROM caller_keys ORDER BY fiscal_number, key_id",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    (structure, settings, keys)
}

async fn go_back(path: &std::path::Path) -> Result<UndoOutcome, UndoError> {
    let set = UndoSet::embedded();
    let knows = set
        .migrations
        .iter()
        .map(|m| m.version)
        .filter(|v| *v < 61)
        .collect();
    undo_for_target(path, &knows, &set).await
}

/// The way back is refused by the guard, and nothing of the database is changed.
async fn refused_and_nothing_changed(path: &std::path::Path, pool: &SqlitePool) {
    let before = whole(pool).await;
    assert_eq!((before.1.len(), before.2.len()), (2, 2), "{before:?}");
    let outcome = go_back(path).await;
    let Err(err) = outcome else {
        panic!("the way back was not refused: {outcome:?}");
    };
    assert!(
        matches!(&err, UndoError::Script { version: 61, file, .. }
            if file == "061_ingress_callers.sql"),
        "{err}"
    );
    assert!(err.to_string().contains(GUARD), "{err}");
    // The structure too: both tables are there, and no guard table is left behind.
    pretty_assertions::assert_eq!(whole(pool).await, before, "nothing was changed");
    assert!(before.0.iter().all(|o| o.0 != "undo_061_guard"));
}

#[tokio::test]
async fn the_way_back_is_refused_while_a_register_answers_the_network() {
    let dir = tempfile::tempdir().unwrap();
    let (path, pool) = in_use(&dir, 1, 0, 0).await;
    refused_and_nothing_changed(&path, &pool).await;
}

#[tokio::test]
async fn the_way_back_is_refused_while_a_register_asks_a_key_on_this_computer() {
    let dir = tempfile::tempdir().unwrap();
    let (path, pool) = in_use(&dir, 0, 1, 0).await;
    refused_and_nothing_changed(&path, &pool).await;
}

#[tokio::test]
async fn the_way_back_is_refused_while_a_register_speaks_https() {
    let dir = tempfile::tempdir().unwrap();
    let (path, pool) = in_use(&dir, 0, 0, 1).await;
    refused_and_nothing_changed(&path, &pool).await;
}

/// Keys and allowed pages refuse nothing: they go with the tables.
#[tokio::test]
async fn the_way_back_is_open_once_all_three_are_off_for_every_register() {
    let dir = tempfile::tempdir().unwrap();
    let (path, pool) = in_use(&dir, 1, 1, 1).await;
    for off in ["accept_network", "key_required", "tls"] {
        refused_and_nothing_changed(&path, &pool).await;
        sqlx::query(&format!("UPDATE ingress_caller_settings SET {off} = 0"))
            .execute(&pool)
            .await
            .unwrap();
    }
    open_and_the_tables_gone(&path, &pool).await;
}

/// `OTHER` gets a state row in `ONLINE`.
async fn give_a_state(pool: &SqlitePool) {
    sqlx::query(
        "INSERT INTO node_state (fiscal_number, mode, shift_state, next_lnd) \
         VALUES (?, 'ONLINE', 'CLOSED', 1)",
    )
    .bind(OTHER)
    .execute(pool)
    .await
    .unwrap();
}

async fn set_mode(pool: &SqlitePool, mode: &str) {
    let set = sqlx::query("UPDATE node_state SET mode = ? WHERE fiscal_number = ?")
        .bind(mode)
        .bind(OTHER)
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(set.rows_affected(), 1, "{mode}");
}

/// Its requirement cannot be turned off any more, so it must not close the way back for good; in
/// every other mode the requirement refuses.
#[tokio::test]
async fn the_key_requirement_of_a_deregistered_register_alone_does_not_refuse_the_way_back() {
    let dir = tempfile::tempdir().unwrap();
    let (path, pool) = in_use(&dir, 0, 1, 0).await;
    give_a_state(&pool).await;
    for mode in [
        "ONLINE",
        "GOING_OFFLINE",
        "OFFLINE",
        "GOING_ONLINE",
        "BLOCKED",
        "STOP_MODE",
        "CRYPTO_DEGRADED",
    ] {
        set_mode(&pool, mode).await;
        refused_and_nothing_changed(&path, &pool).await;
    }
    set_mode(&pool, "DEREGISTERED").await;
    open_and_the_tables_gone(&path, &pool).await;
}

#[tokio::test]
async fn the_way_back_is_refused_while_a_deregistered_register_answers_the_network() {
    let dir = tempfile::tempdir().unwrap();
    let (path, pool) = in_use(&dir, 1, 0, 0).await;
    give_a_state(&pool).await;
    set_mode(&pool, "DEREGISTERED").await;
    refused_and_nothing_changed(&path, &pool).await;
}

#[tokio::test]
async fn the_way_back_is_refused_while_a_deregistered_register_speaks_https() {
    let dir = tempfile::tempdir().unwrap();
    let (path, pool) = in_use(&dir, 0, 0, 1).await;
    give_a_state(&pool).await;
    set_mode(&pool, "DEREGISTERED").await;
    refused_and_nothing_changed(&path, &pool).await;
}

/// The way back passes: both tables are gone, the registers are not.
async fn open_and_the_tables_gone(path: &std::path::Path, pool: &SqlitePool) {
    let outcome = go_back(path).await.expect("nothing is in use");
    assert!(
        matches!(&outcome, UndoOutcome::Reversed { versions, .. } if *versions == [61]),
        "{outcome:?}"
    );
    let left: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM sqlite_master \
         WHERE tbl_name IN ('ingress_caller_settings', 'caller_keys', 'undo_061_guard')",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    assert!(left.is_empty(), "{left:?}");
    let registers: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM fiscal_number_config")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(registers, 2);
}
