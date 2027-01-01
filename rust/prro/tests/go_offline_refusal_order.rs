//! The operator's go-offline has two refusals of its own, asked in the automatic entry's order:
//! first the offline codes (`NO_OFFLINE_CODES`, #542), then the monthly offline limit when it is
//! enforced (`MONTH_LIMIT_REACHED`, owner's ruling 2026-12-16). A register with no usable code is
//! refused for the codes whatever its month says; with codes and the month used up it is refused
//! for the month; with the limits lifted (`[offline] emergency_regime = true`) it goes offline.
//!
//! Through the command line while the service runs (its control channel), as
//! `go_offline_needs_codes.rs` does. The service judges the month by the system clock, so "the
//! month is used up" is one CLOSED session from the first of the current month (UTC) lasting
//! 168 h — counted in full whatever today's date is.

mod admin_ui_common;
mod operator_actions_common;

use chrono::{Datelike, Duration, TimeZone, Utc};
use operator_actions_common::*;
use prro::config::AppConfig;
use prro::operator_actions::{run_command, ActionReport, ActionRequest};
use sqlx::SqlitePool;

/// [`stand`] with `extra` appended to its config.
async fn stand_with(extra: &str) -> Stand {
    let dir = tempfile::tempdir().expect("tempdir");
    let text = config_toml(dir.path(), true) + extra;
    let config_path = dir.path().join("prro.toml");
    std::fs::write(&config_path, &text).unwrap();
    let cfg = AppConfig::from_toml(&text).expect("config");
    let pool = prro::db::open_pool(&cfg.database.db_path)
        .await
        .expect("open_pool runs migrations");
    sqlx::query(
        "INSERT INTO fiscal_number_config(fiscal_number, tax_number, fiscal_mode) \
         VALUES (?, '12345678', 'test')",
    )
    .bind(FN)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO node_state (fiscal_number, mode, shift_state, next_lnd) \
         VALUES (?, 'ONLINE', 'OPENED', 100)",
    )
    .bind(FN)
    .execute(&pool)
    .await
    .unwrap();
    Stand {
        dir,
        config_path,
        cfg,
        pool,
    }
}

/// 168 h of offline work this calendar month: one CLOSED session from the 1st, 00:00. The month is
/// the one the gateway counts the limit by — the calendar month in Kyiv. Taken by UTC, the session
/// fell into the month before on the last evening of every month (from 22:00 UTC, 21:00 in summer):
/// nothing was spent, the register went offline and this file's test failed (bd `PRRO_GATE-6g5m`).
async fn spend_the_month(pool: &SqlitePool) {
    let kyiv = chrono_tz::Europe::Kiev;
    let now = Utc::now().with_timezone(&kyiv);
    let first = kyiv
        .with_ymd_and_hms(now.year(), now.month(), 1, 0, 0, 0)
        .single()
        .expect("first of the month")
        .with_timezone(&Utc);
    sqlx::query(
        "INSERT INTO offline_sessions (offline_session_id, fiscal_number, state, opened_at, closed_at) \
         VALUES (randomblob(16), ?, 'CLOSED', ?, ?)",
    )
    .bind(FN)
    .bind(first.to_rfc3339())
    .bind((first + Duration::hours(168)).to_rfc3339())
    .execute(pool)
    .await
    .unwrap();
}

async fn seed_one_code(pool: &SqlitePool) {
    prro::admin::seed_dps_offline_codes(pool, FN, &["ORDER-CODE-1".to_string()])
        .await
        .expect("seed a code");
}

async fn open_sessions(pool: &SqlitePool) -> i64 {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM offline_sessions WHERE fiscal_number = ? AND state = 'OPEN'",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn go_offline(stand: &Stand) -> ActionReport {
    go_offline_with(stand, "drill").await
}

async fn go_offline_with(stand: &Stand, reason: &str) -> ActionReport {
    run_command(
        &stand.config_path,
        ActionRequest::GoOffline {
            fiscal_number: FN.into(),
            reason: reason.into(),
            for_s: 7_200,
        },
        None,
    )
    .await
}

/// Which refusal the command line's error names: the two of this file, or the reason / mode
/// refusals of `go_offline_by` that come before them.
fn refused_for(report: &ActionReport) -> &'static str {
    let said = report.stderr.join("\n");
    if said.contains("NO_OFFLINE_CODES") {
        "NO_OFFLINE_CODES"
    } else if said.contains("MONTH_LIMIT_REACHED") {
        "MONTH_LIMIT_REACHED"
    } else if said.contains("--reason MUST be a non-empty, non-whitespace description") {
        "EMPTY_REASON"
    } else if said.contains("expected ONLINE") {
        "NOT_ONLINE"
    } else {
        "neither"
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_usable_code_and_the_month_used_up_is_refused_for_the_codes() {
    let stand = stand_with("").await;
    spend_the_month(&stand.pool).await;
    let service = Service::start(&stand, true).await;

    let report = go_offline(&stand).await;

    assert_eq!(report.exit_code, 64, "{report:?}");
    assert_eq!(
        refused_for(&report),
        "NO_OFFLINE_CODES",
        "the codes are asked first: {report:?}"
    );
    assert_eq!(mode(&stand.pool).await, "ONLINE", "nothing changed");
    assert_eq!(open_sessions(&stand.pool).await, 0);
    service.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_a_code_and_the_month_used_up_it_is_refused_for_the_month() {
    let stand = stand_with("").await;
    spend_the_month(&stand.pool).await;
    seed_one_code(&stand.pool).await;
    let service = Service::start(&stand, true).await;

    let report = go_offline(&stand).await;

    assert_eq!(report.exit_code, 64, "{report:?}");
    assert_eq!(refused_for(&report), "MONTH_LIMIT_REACHED", "{report:?}");
    let said = report.stderr.join("\n");
    assert!(said.contains("nothing was changed"), "{said}");
    assert_eq!(mode(&stand.pool).await, "ONLINE", "nothing changed");
    assert_eq!(open_sessions(&stand.pool).await, 0);
    service.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_a_code_the_month_used_up_and_the_limits_lifted_it_goes_offline() {
    let stand = stand_with("\n[offline]\nemergency_regime = true\n").await;
    spend_the_month(&stand.pool).await;
    seed_one_code(&stand.pool).await;
    let service = Service::start(&stand, true).await;

    let report = go_offline(&stand).await;

    assert_eq!(report.exit_code, 0, "{report:?}");
    assert_eq!(mode(&stand.pool).await, "OFFLINE");
    assert_eq!(open_sessions(&stand.pool).await, 1);
    service.stop().await;
}

/// The refusals that come before the month check keep their place with the month used up (as
/// `go_offline_needs_codes.rs` pins them for the codes): an empty reason is refused for the
/// reason, not for the month — the month check's first operand alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_the_month_used_up_an_empty_reason_is_still_refused_for_the_reason() {
    let stand = stand_with("").await;
    spend_the_month(&stand.pool).await;
    seed_one_code(&stand.pool).await;
    let service = Service::start(&stand, true).await;

    let report = go_offline_with(&stand, "  ").await;

    assert_eq!(report.exit_code, 64, "{report:?}");
    assert_eq!(refused_for(&report), "EMPTY_REASON", "{report:?}");
    assert_eq!(mode(&stand.pool).await, "ONLINE", "nothing changed");
    assert_eq!(open_sessions(&stand.pool).await, 0);
    service.stop().await;
}

/// The same for a register that is not ONLINE (already OFFLINE, or in STOP): refused for its
/// mode, not for the month — the month check's second operand alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_the_month_used_up_a_register_not_online_is_still_refused_for_its_mode() {
    let stand = stand_with("").await;
    spend_the_month(&stand.pool).await;
    seed_one_code(&stand.pool).await;
    let service = Service::start(&stand, true).await;

    for mode_now in ["OFFLINE", "STOP_MODE"] {
        set_mode(&stand.pool, mode_now).await;
        let report = go_offline(&stand).await;
        assert_eq!(report.exit_code, 64, "{mode_now}: {report:?}");
        assert_eq!(refused_for(&report), "NOT_ONLINE", "{mode_now}: {report:?}");
        assert_eq!(
            mode(&stand.pool).await,
            mode_now,
            "{mode_now}: nothing changed"
        );
        assert_eq!(open_sessions(&stand.pool).await, 0, "{mode_now}");
    }
    service.stop().await;
}
