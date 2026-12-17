//! Migration 047 — `offline_sessions.aborted_at`, an ABORTED session's own end mark.
//!
//! Without an end, the 168-hours-a-month offline budget counted an ABORTED session up to `now`,
//! in every later month too (`closed_at` is never stamped on ABORTED — operator pin). These
//! tests pin the column on a fresh database and the backfill on an UPGRADE: a database migrated
//! up to 046 that already holds ABORTED rows, then opened by the gateway (`db::open_pool`, the
//! production path, which applies 047).

use std::str::FromStr;

use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use sqlx::SqlitePool;

use prro::db::models::enums::OfflineSessionState;
use prro::db::models::ids::OfflineSessionId;
use prro::db::types::DbOfflineSessionId;
use prro::services::offline_session::OfflineSessionService;
use prro::services::time_budget::{self, FixedClock};

const FN: &str = "4000000047";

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

async fn column_exists(pool: &SqlitePool, table: &str, column: &str) -> bool {
    let cols: Vec<String> =
        sqlx::query_scalar(&format!("SELECT name FROM pragma_table_info('{table}')"))
            .fetch_all(pool)
            .await
            .unwrap();
    cols.iter().any(|c| c == column)
}

fn hex_lower(id: OfflineSessionId) -> String {
    id.as_bytes().iter().map(|b| format!("{b:02x}")).collect()
}

async fn insert_session(
    pool: &SqlitePool,
    state: &str,
    opened_at: &str,
    closed_at: Option<&str>,
) -> OfflineSessionId {
    let id = OfflineSessionId::new();
    sqlx::query(
        "INSERT INTO offline_sessions (offline_session_id, fiscal_number, state, opened_at, \
            closed_at, reason_abort) VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(DbOfflineSessionId(id))
    .bind(FN)
    .bind(state)
    .bind(opened_at)
    .bind(closed_at)
    .bind((state == "ABORTED").then_some("test abort"))
    .execute(pool)
    .await
    .unwrap();
    id
}

async fn insert_audit(pool: &SqlitePool, entity_id: &str, event_type: &str, created_at: &str) {
    sqlx::query(
        "INSERT INTO audit_log (entity_type, entity_id, event_type, severity, created_at) \
         VALUES ('offline_session', ?, ?, 'WARNING', ?)",
    )
    .bind(entity_id)
    .bind(event_type)
    .bind(created_at)
    .execute(pool)
    .await
    .unwrap();
}

async fn aborted_at(pool: &SqlitePool, id: OfflineSessionId) -> Option<String> {
    sqlx::query_scalar("SELECT aborted_at FROM offline_sessions WHERE offline_session_id = ?")
        .bind(DbOfflineSessionId(id))
        .fetch_one(pool)
        .await
        .unwrap()
}

/// A fresh database has the nullable column, and the production abort stamps it (RFC 3339)
/// while `closed_at` stays NULL.
#[tokio::test]
async fn fresh_db_has_aborted_at_and_an_abort_stamps_it() {
    let dir = tempfile::tempdir().unwrap();
    let pool = prro::db::open_pool(&dir.path().join("fresh.db"))
        .await
        .unwrap();
    assert!(column_exists(&pool, "offline_sessions", "aborted_at").await);
    seed_register(&pool).await;

    let sessions = OfflineSessionService::new(std::sync::Arc::new(pool.clone()));
    let id = sessions.open_session(FN).await.unwrap();
    assert_eq!(
        aborted_at(&pool, id).await,
        None,
        "an OPEN session has no end"
    );
    sessions
        .abort_session(id, OfflineSessionState::Open, "test abort")
        .await
        .unwrap();
    let stamped = aborted_at(&pool, id)
        .await
        .expect("ABORTED stamps aborted_at");
    assert!(
        chrono::DateTime::parse_from_rfc3339(&stamped).is_ok(),
        "aborted_at is RFC 3339: {stamped:?}"
    );
    let closed_at: Option<String> =
        sqlx::query_scalar("SELECT closed_at FROM offline_sessions WHERE offline_session_id = ?")
            .bind(DbOfflineSessionId(id))
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(closed_at, None, "ABORTED never stamps closed_at");
}

/// An installation migrated up to 046 that already holds ABORTED sessions: opening it with the
/// gateway applies 047, which backfills each ABORTED row's `aborted_at` from its own
/// `OFFLINE_SESSION_ABORTED` audit row (the earliest one, rewritten to RFC 3339), leaves a row
/// with no such audit row NULL, and touches no other row. The month budget then reads the
/// backfilled end, and ends the audit-less row at `opened_at` + 36 h.
#[tokio::test]
async fn upgrade_backfills_aborted_at_from_the_abort_audit_row() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("upgrade.db");

    // (1) The database as it was before 047.
    let opts = SqliteConnectOptions::from_str(&format!("sqlite:{}", path.display()))
        .unwrap()
        .create_if_missing(true)
        .foreign_keys(true);
    let old = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(opts)
        .await
        .unwrap();
    let mut up_to_046 = sqlx::migrate::Migrator::new(std::path::Path::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/migrations"
    )))
    .await
    .unwrap();
    up_to_046.migrations = std::borrow::Cow::Owned(
        up_to_046
            .migrations
            .iter()
            .filter(|m| m.version < 47)
            .cloned()
            .collect(),
    );
    up_to_046.run(&old).await.unwrap();
    assert!(!column_exists(&old, "offline_sessions", "aborted_at").await);
    seed_register(&old).await;

    // An ABORTED session with its abort audit row (twice — the earliest is the abort) and an
    // unrelated earlier row of the same session.
    let with_audit = insert_session(&old, "ABORTED", "2026-11-03T10:00:00+00:00", None).await;
    let hex = hex_lower(with_audit);
    insert_audit(&old, &hex, "OFFLINE_SESSION_OPENED", "2026-11-03 10:00:00").await;
    insert_audit(&old, &hex, "OFFLINE_SESSION_ABORTED", "2026-11-03 12:00:00").await;
    insert_audit(&old, &hex, "OFFLINE_SESSION_ABORTED", "2026-11-03 13:00:00").await;
    // An ABORTED session with no audit row at all.
    let without_audit = insert_session(&old, "ABORTED", "2026-11-05T00:00:00+00:00", None).await;
    // Other states are not written.
    let closed = insert_session(
        &old,
        "CLOSED",
        "2026-11-06T00:00:00+00:00",
        Some("2026-11-06 01:00:00"),
    )
    .await;
    insert_audit(
        &old,
        &hex_lower(closed),
        "OFFLINE_SESSION_ABORTED",
        "2026-11-06 02:00:00",
    )
    .await;
    old.close().await;

    // (2) The gateway opens it: 047 is applied.
    let pool = prro::db::open_pool(&path).await.unwrap();
    assert_eq!(
        aborted_at(&pool, with_audit).await.as_deref(),
        Some("2026-11-03T12:00:00+00:00"),
        "backfilled from the earliest abort audit row, in RFC 3339"
    );
    assert_eq!(aborted_at(&pool, without_audit).await, None);
    assert_eq!(
        aborted_at(&pool, closed).await,
        None,
        "a CLOSED row is not backfilled"
    );

    // (3) The month budget over the upgraded rows, in November: 2 h (backfilled end) + 36 h
    // (no end mark: opened_at + 36 h) + 1 h (the CLOSED legacy row) + 36 h: the gap from the
    // first session's backfilled end (3 Nov 12:00) to the second one's start (5 Nov 00:00), no
    // receipt registered online in it (Order 317, V.10; owner's ruling 2026-12-16 — before that
    // rule the expectation was 39 h). The second session, ending at opened_at + 36 h, overlaps
    // the third: no gap there.
    let budgets = time_budget::compute_budgets_for_fn(
        &pool,
        &FixedClock::from_rfc3339("2026-11-20T00:00:00Z"),
        FN,
    )
    .await
    .unwrap();
    assert_eq!(budgets.month_seconds, Some((2 + 36 + 1 + 36) * 3600));
    // And nothing of November in December.
    let december = time_budget::compute_budgets_for_fn(
        &pool,
        &FixedClock::from_rfc3339("2026-12-20T00:00:00Z"),
        FN,
    )
    .await
    .unwrap();
    assert_eq!(december.month_seconds, Some(0));
}
