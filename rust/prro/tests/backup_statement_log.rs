//! The hourly backup's `VACUUM INTO` is no slow statement: its own connection logs nothing,
//! while every statement on the pool keeps sqlx's slow-statement WARN. The test makes EVERY
//! statement "slow" (threshold zero) in the pool's options, so a backup connection that
//! inherited the pool's log settings would log its `VACUUM INTO` at WARN — the line the problem
//! journal counted as our defect, every hour, on every PC.
//!
//! A process-wide subscriber: nextest runs each test in its own process.

use std::str::FromStr;
use std::time::Duration;

use prro::telemetry::logs;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use sqlx::ConnectOptions;

/// sqlx's WARN lines counted so far (its statement logger, target `sqlx::query`).
fn sqlx_warnings() -> u64 {
    logs::snapshot()
        .iter()
        .filter(|s| s.target == "sqlx::query" && s.level == "WARN")
        .map(|s| s.count)
        .sum()
}

/// The journal takes sqlx's slow-statement WARN, at the place sqlx really logs it from, for the
/// surroundings (a slow disk) — and that one file of the dependency only.
#[tokio::test]
async fn a_slow_statement_is_the_surroundings_not_our_defect() {
    use prro::problems::{classify, safe_location, ProblemClass, Source, KIND_LOG_WARN};
    use tracing_subscriber::layer::SubscriberExt;
    tracing::subscriber::set_global_default(
        tracing_subscriber::registry().with(logs::ErrorCountLayer),
    )
    .expect("this test's own process");
    let opts = SqliteConnectOptions::from_str("sqlite::memory:")
        .unwrap()
        .log_slow_statements("warn".parse().unwrap(), Duration::ZERO);
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(opts)
        .await
        .unwrap();
    sqlx::query("CREATE TABLE t (x INTEGER)")
        .execute(&pool)
        .await
        .unwrap();
    let codes: Vec<String> = logs::snapshot()
        .iter()
        .filter(|s| s.target == "sqlx::query" && s.level == "WARN")
        .map(|s| safe_location(&s.location).expect("a path token"))
        .collect();
    assert!(!codes.is_empty(), "the statement is logged as slow");
    for code in &codes {
        assert_eq!(
            classify(Source::Log, KIND_LOG_WARN, code),
            ProblemClass::Environment,
            "{code}"
        );
    }
    assert_eq!(
        classify(
            Source::Log,
            KIND_LOG_WARN,
            "sqlx-core/src/pool/inner.rs:300"
        ),
        ProblemClass::OurDefect
    );
}

#[tokio::test]
async fn the_backup_connection_logs_no_slow_statement_and_the_pool_still_does() {
    use tracing_subscriber::layer::SubscriberExt;
    tracing::subscriber::set_global_default(
        tracing_subscriber::registry().with(logs::ErrorCountLayer),
    )
    .expect("this test's own process");
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("main.db");
    let opts = SqliteConnectOptions::from_str(&format!("sqlite:{}", db.display()))
        .unwrap()
        .create_if_missing(true)
        .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
        // Every statement is "slow", at WARN (`log::LevelFilter::Warn`, named by its text: the
        // test needs no `log` dependency of its own).
        .log_slow_statements("warn".parse().unwrap(), Duration::ZERO);
    let pool = SqlitePoolOptions::new()
        .max_connections(2)
        .connect_with(opts)
        .await
        .unwrap();
    sqlx::query("CREATE TABLE t (x INTEGER)")
        .execute(&pool)
        .await
        .unwrap();
    let on_pool = sqlx_warnings();
    assert!(on_pool > 0, "a statement on the pool is logged as slow");

    let backups = dir.path().join("backups");
    std::fs::create_dir_all(&backups).unwrap();
    let report = prro::db::backup::snapshot(&pool, &db, &backups, "main")
        .await
        .unwrap();
    assert!(report.verified);
    assert_eq!(
        sqlx_warnings(),
        on_pool,
        "the backup's own connection (its VACUUM INTO, its pragmas) and its check logged nothing"
    );

    sqlx::query("SELECT COUNT(*) FROM t")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(
        sqlx_warnings() > on_pool,
        "after the backup a statement on the pool still warns"
    );
}
