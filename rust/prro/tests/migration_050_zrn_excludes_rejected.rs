//! Migration 050 — `ux_fd_fn_zrn` no longer counts a `REJECTED` document (operator decision
//! 2026-12-13: a definitely refused Z's number is given back and the retry carries it).
//!
//! Pins the index on an UPGRADE of a database migrated up to 047 (049 absent — taken by an
//! unmerged branch; 048 applied with 050 by the gateway's open): before 050 a refused Z's number
//! blocks an issued Z with the same number; after it a second `REJECTED` N is allowed and a
//! second issued (or in-flight) N is still refused.  And an out-of-order apply: a database that
//! has 050 but lacks a lower version (here 047, standing in for 045 / 049 landing later) takes
//! the lower one afterwards.

use std::str::FromStr;

use sqlx::sqlite::{SqliteConnectOptions, SqlitePool, SqlitePoolOptions};

const FN: &str = "4000000050";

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

/// The real migration set, filtered by `keep`.
async fn migrate_subset(pool: &SqlitePool, keep: impl Fn(i64) -> bool) {
    let mut m = sqlx::migrate::Migrator::new(std::path::Path::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/migrations"
    )))
    .await
    .unwrap();
    m.migrations = std::borrow::Cow::Owned(
        m.migrations
            .iter()
            .filter(|x| keep(x.version))
            .cloned()
            .collect(),
    );
    m.run(pool).await.unwrap();
}

async fn seed_register(pool: &SqlitePool) {
    sqlx::query(
        "INSERT INTO fiscal_number_config(fiscal_number, tax_number, fiscal_mode) \
         VALUES (?, '12345678', 'test')",
    )
    .bind(FN)
    .execute(pool)
    .await
    .unwrap();
}

/// Insert a Z_REPORT row at `lnd` in `state` carrying Z number `z`.
async fn insert_z(pool: &SqlitePool, lnd: i64, state: &str, z: i64) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO fiscal_documents (document_id, request_id, fiscal_number, lnd, doc_type, \
            state, backend_profile_id, transport_profile_id, fs_mode, business_ts, payload_json, \
            payload_sha256_canonical, z_report_number) \
         VALUES (randomblob(16), randomblob(16), ?, ?, 'Z_REPORT', ?, 'b', 't', 'ONLINE', \
            '2026-12-13T00:00:00Z', '{}', randomblob(32), ?)",
    )
    .bind(FN)
    .bind(lnd)
    .bind(state)
    .bind(z)
    .execute(pool)
    .await
    .map(|_| ())
}

async fn zrn_index_sql(pool: &SqlitePool) -> String {
    sqlx::query_scalar(
        "SELECT sql FROM sqlite_master WHERE type = 'index' AND name = 'ux_fd_fn_zrn'",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

fn is_unique_violation(r: Result<(), sqlx::Error>) -> bool {
    matches!(r, Err(sqlx::Error::Database(e)) if e.message().contains("UNIQUE"))
}

/// A database at 047 (048 and 049 absent), upgraded by the gateway's own open.
#[tokio::test]
async fn upgrade_from_047_lets_a_refused_z_share_its_number_only() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("upgrade.db");

    // (1) Before 050: a refused Z's number blocks any other Z with it.
    let old = raw_pool(&path).await;
    migrate_subset(&old, |v| v <= 47).await;
    seed_register(&old).await;
    insert_z(&old, 1, "REJECTED", 7).await.unwrap();
    assert!(
        is_unique_violation(insert_z(&old, 2, "ACK", 7).await),
        "the old index counts a REJECTED document"
    );
    assert!(!zrn_index_sql(&old).await.contains("REJECTED"));
    old.close().await;

    // (2) The gateway opens it: 050 is applied.
    let pool = prro::db::open_pool(&path).await.unwrap();
    let sql = zrn_index_sql(&pool).await;
    assert!(
        sql.contains("z_report_number IS NOT NULL AND state <> 'REJECTED'"),
        "{sql}"
    );
    // The retry carries the refused document's N; a second refusal of N too.
    insert_z(&pool, 2, "ACK", 7).await.unwrap();
    insert_z(&pool, 3, "REJECTED", 7).await.unwrap();
    // But never two issued (or in-flight / held) documents with one N.
    assert!(is_unique_violation(insert_z(&pool, 4, "ACK", 7).await));
    assert!(is_unique_violation(insert_z(&pool, 4, "SENDING", 7).await));
    assert!(is_unique_violation(insert_z(&pool, 4, "ABORTED", 7).await));
    // Another number is unaffected.
    insert_z(&pool, 4, "ACK", 8).await.unwrap();
    // A refused document cannot be turned into a second issued N either.
    let back: Result<(), sqlx::Error> = sqlx::query(
        "UPDATE fiscal_documents SET state = 'ACK' WHERE fiscal_number = ? AND lnd = 3",
    )
    .bind(FN)
    .execute(&pool)
    .await
    .map(|_| ());
    assert!(is_unique_violation(back));
}

/// Out-of-order apply: a database that already has 050 but lacks a lower version takes the
/// lower one afterwards (as 046 / 047 landed before 045, and 045 / 049 may land after 050);
/// the index keeps the 050 form.
#[tokio::test]
async fn a_lower_version_applied_after_050_keeps_the_index() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("out_of_order.db");
    let old = raw_pool(&path).await;
    migrate_subset(&old, |v| v != 47).await;
    // The window 46..=50: later migrations (052, …) are applied too and are not this test's
    // subject.
    let applied: Vec<i64> = sqlx::query_scalar(
        "SELECT version FROM _sqlx_migrations WHERE version BETWEEN 46 AND 50 ORDER BY version",
    )
    .fetch_all(&old)
    .await
    .unwrap();
    assert_eq!(applied, vec![46, 48, 50]);
    old.close().await;

    let pool = prro::db::open_pool(&path).await.unwrap();
    let applied: Vec<i64> = sqlx::query_scalar(
        "SELECT version FROM _sqlx_migrations WHERE version BETWEEN 46 AND 50 ORDER BY version",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(applied, vec![46, 47, 48, 50]);
    assert!(zrn_index_sql(&pool).await.contains("state <> 'REJECTED'"));
    seed_register(&pool).await;
    insert_z(&pool, 1, "REJECTED", 1).await.unwrap();
    insert_z(&pool, 2, "ACK", 1).await.unwrap();
    assert!(is_unique_violation(insert_z(&pool, 3, "ACK", 1).await));
}
