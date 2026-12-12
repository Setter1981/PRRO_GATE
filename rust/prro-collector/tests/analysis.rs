//! Steps 3–4: de-duplication across installations, status and regression, crashes, health,
//! stopped registers, silence / did not come up / normal shutdown (with the hand-moved clock).

mod common;

use axum::http::StatusCode;
use chrono::Duration;
use common::*;
use prro_collector::silence::tick;
use prro_collector::store::set_problem_status;
use prro_telemetry_contract as c;

const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const FP: &str = "a1b2c3d4e5f60718";

async fn report_as(h: &H, r: &c::Report, secret: &str) {
    let resp = h.report_json(&serde_json::to_vec(r).unwrap(), secret).await;
    assert_eq!(resp.status, StatusCode::OK, "{}", resp.body);
}

const SECRET_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

#[tokio::test]
async fn one_problem_row_per_fingerprint_across_installations() {
    let h = harness("").await;
    report_as(&h, &report(A, 1, "0.1.0"), SECRET).await;
    report_as(&h, &report(B, 1, "0.1.1"), SECRET_B).await;
    assert_eq!(h.count("SELECT COUNT(*) FROM problems").await, 1);
    assert_eq!(
        h.count("SELECT COUNT(DISTINCT install_id) FROM problem_occurrences")
            .await,
        2
    );
    assert_eq!(h.count("SELECT total_count FROM problems").await, 2);
    let first: String = sqlx::query_scalar("SELECT first_seen_version FROM problems")
        .fetch_one(&h.st.pool)
        .await
        .unwrap();
    assert_eq!(first, "0.1.0");
    assert_eq!(
        h.alerts_of("new_problem").await,
        1,
        "a new fingerprint is alerted once"
    );
    let (cookie, _) = h.login().await;
    let page = h.get("/problems", Some(&cookie)).await.body;
    // 2 installations, both versions, and a rate per 1000 documents (2 of 2 × 147).
    assert!(page.contains("<td>2</td>"), "{page}");
    assert!(page.contains("0.1.0") && page.contains("0.1.1"));
    assert!(
        page.contains("<td>6.80</td>"),
        "rate per 1000 documents: {page}"
    );
}

#[tokio::test]
async fn status_changes_and_regression_on_a_version_at_or_above_the_fix() {
    let h = harness("").await;
    report_as(&h, &report(A, 1, "0.1.9"), SECRET).await;
    assert!(
        !set_problem_status(&h.st.pool, FP, "fixed", None, None)
            .await
            .unwrap(),
        "fixed needs a version"
    );
    assert!(!set_problem_status(&h.st.pool, FP, "bogus", None, None)
        .await
        .unwrap());
    assert!(
        set_problem_status(&h.st.pool, FP, "fixed", Some("0.2.0"), Some("PR #480"))
            .await
            .unwrap()
    );
    // Seen again on an OLDER version: not a regression (that install has not upgraded).
    let mut r = report(A, 2, "0.1.9");
    r.problems = vec![problem(FP, "0.1.9", 2)];
    report_as(&h, &r, SECRET).await;
    assert_eq!(h.alerts_of("regression").await, 0);
    // On the fixed version: a regression.
    let mut r = report(A, 3, "0.2.0");
    r.problems = vec![problem(FP, "0.2.0", 3)];
    report_as(&h, &r, SECRET).await;
    assert_eq!(h.alerts_of("regression").await, 1);
    let v: Option<String> = sqlx::query_scalar("SELECT regressed_version FROM problems")
        .fetch_one(&h.st.pool)
        .await
        .unwrap();
    assert_eq!(v.as_deref(), Some("0.2.0"));
    // Again on the same version: still one alert; on a newer one: a new episode.
    let mut r = report(A, 4, "0.2.0");
    r.problems = vec![problem(FP, "0.2.0", 4)];
    report_as(&h, &r, SECRET).await;
    assert_eq!(h.alerts_of("regression").await, 1);
    let mut r = report(A, 5, "0.2.1");
    r.problems = vec![problem(FP, "0.2.1", 5)];
    report_as(&h, &r, SECRET).await;
    assert_eq!(h.alerts_of("regression").await, 2);
    // Re-marking clears the regression; ignored problems raise nothing.
    assert!(set_problem_status(&h.st.pool, FP, "ignored", None, None)
        .await
        .unwrap());
    let reg: Option<String> = sqlx::query_scalar("SELECT regressed_at FROM problems")
        .fetch_one(&h.st.pool)
        .await
        .unwrap();
    assert!(reg.is_none());
    let note: String = sqlx::query_scalar("SELECT note FROM problems")
        .fetch_one(&h.st.pool)
        .await
        .unwrap();
    assert_eq!(note, "PR #480");
}

#[tokio::test]
async fn crashes_group_by_location_and_version() {
    let h = harness("").await;
    let mut r = report(A, 1, "0.1.0");
    r.crashes = vec![crash("src/a.rs:1", "0.1.0", "2026-12-14T07:00:00Z")];
    report_as(&h, &r, SECRET).await;
    report_as(&h, &r, SECRET).await; // a repeat of the report: nothing new
    let mut r = report(B, 1, "0.1.0");
    r.crashes = vec![
        crash("src/a.rs:1", "0.1.0", "2026-12-14T07:10:00Z"),
        crash("src/a.rs:1", "0.1.1", "2026-12-14T07:20:00Z"),
    ];
    report_as(&h, &r, SECRET_B).await;
    assert_eq!(h.count("SELECT COUNT(*) FROM crash_groups").await, 2);
    assert_eq!(
        h.count("SELECT count FROM crash_groups WHERE version = '0.1.0'")
            .await,
        2
    );
    assert_eq!(h.count("SELECT COUNT(*) FROM crash_events").await, 3);
    assert_eq!(h.alerts_of("crash").await, 2, "one per (location, version)");
}

#[tokio::test]
async fn health_turns_red_once_and_a_stopped_register_is_alerted_after_n_minutes() {
    let h = harness("[alerts]\nstopped_register_minutes = 15").await;
    report_as(&h, &report(A, 1, "0.1.0"), SECRET).await;
    let health: String = sqlx::query_scalar("SELECT health FROM installations")
        .fetch_one(&h.st.pool)
        .await
        .unwrap();
    assert_eq!(health, "green");
    let mut r = report(A, 2, "0.1.0");
    r.registers[1] = register(2, "4000162281", "STOP_MODE");
    report_as(&h, &r, SECRET).await;
    let health: String = sqlx::query_scalar("SELECT health FROM installations")
        .fetch_one(&h.st.pool)
        .await
        .unwrap();
    assert_eq!(health, "red");
    assert_eq!(h.alerts_of("health_red").await, 1);
    h.clock.advance(Duration::minutes(10));
    let mut r3 = r.clone();
    r3.seq = 3;
    report_as(&h, &r3, SECRET).await;
    assert_eq!(
        h.alerts_of("health_red").await,
        1,
        "still red: no new alert"
    );
    tick(&h.st).await.unwrap();
    assert_eq!(h.alerts_of("register_stopped").await, 0, "10 min < 15");
    h.clock.advance(Duration::minutes(6));
    tick(&h.st).await.unwrap();
    tick(&h.st).await.unwrap();
    assert_eq!(h.alerts_of("register_stopped").await, 1);
    // Back online: cleared.
    report_as(&h, &report(A, 4, "0.1.0"), SECRET).await;
    assert_eq!(
        h.count("SELECT COUNT(*) FROM registers WHERE stopped_since IS NOT NULL")
            .await,
        0
    );
}

#[tokio::test]
async fn shift_close_to_24h_is_yellow_alerted_once_per_shift_and_the_page_shows_the_figures() {
    use prro_collector::health::SHIFT_NEAR_LIMIT_S as NEAR;
    let h = harness("").await;
    let health = || async {
        sqlx::query_scalar::<_, String>("SELECT health FROM installations")
            .fetch_one(&h.st.pool)
            .await
            .unwrap()
    };
    let with_shift = |seq: u64, age: Option<u64>| {
        let mut r = report(A, seq, "0.1.0");
        r.registers[0].shift_age_s = age;
        r
    };
    report_as(&h, &with_shift(1, Some(NEAR - 1)), SECRET).await;
    assert_eq!(health().await, "green");
    assert_eq!(h.alerts_of("shift_near_limit").await, 0, "just under");
    report_as(&h, &with_shift(2, Some(NEAR)), SECRET).await;
    assert_eq!(health().await, "yellow");
    assert_eq!(h.alerts_of("shift_near_limit").await, 1, "at the threshold");
    h.clock.advance(Duration::minutes(15));
    report_as(&h, &with_shift(3, Some(NEAR + 900)), SECRET).await;
    assert_eq!(
        h.alerts_of("shift_near_limit").await,
        1,
        "the same shift: once"
    );
    // The Z, then a new shift that again gets close: a new onset.
    report_as(&h, &with_shift(4, None), SECRET).await;
    assert_eq!(health().await, "green", "no shift open: unknown, not bad");
    report_as(&h, &with_shift(5, Some(NEAR + 60)), SECRET).await;
    assert_eq!(h.alerts_of("shift_near_limit").await, 2, "a new shift");

    // The installation page: the shift's and the session's length, the backups, the ledger.
    let mut r = with_shift(6, Some(NEAR + 1800));
    r.registers[1].offline_session_age_s = Some(5 * 3600 + 360);
    r.gateway.ledger_violations = Some(17);
    report_as(&h, &r, SECRET).await;
    let (cookie, _) = h.login().await;
    let page = h.get(&format!("/install/{A}"), Some(&cookie)).await.body;
    for shown in [
        "<td>23.5</td>",
        "<td>5.1</td>",
        "<td>0 год 20 хв тому (кожні 60 хв)</td>",
        "<td>17</td>",
        "порушень інваріантів журналу: 17",
    ] {
        assert!(page.contains(shown), "{shown} on the page");
    }
    // Absent = "—" / "not measured", never a made-up number.
    let mut r = report(A, 7, "0.1.0");
    r.gateway.backup = None;
    r.gateway.ledger_violations = None;
    r.registers[0].shift_age_s = None;
    report_as(&h, &r, SECRET).await;
    let page = h.get(&format!("/install/{A}"), Some(&cookie)).await.body;
    assert!(page.contains("<td>не вимірюється</td>"));
    assert!(!page.contains("тому (кожні"), "no backup figure reported");
}

#[tokio::test]
async fn silent_after_30_minutes_without_a_stopping_pulse_once_per_episode() {
    let h = harness("").await;
    assert_eq!(
        h.pulse(&pulse(A, 1, Some(c::PulseEvent::Start)))
            .await
            .status,
        StatusCode::OK
    );
    h.clock.advance(Duration::minutes(29));
    tick(&h.st).await.unwrap();
    assert_eq!(h.alerts_of("silent").await, 0);
    h.clock.advance(Duration::minutes(2));
    tick(&h.st).await.unwrap();
    tick(&h.st).await.unwrap();
    assert_eq!(h.alerts_of("silent").await, 1);
    // It comes back, then goes silent again: a new episode.
    h.pulse(&pulse(A, 1, Some(c::PulseEvent::Start))).await;
    tick(&h.st).await.unwrap();
    assert_eq!(h.alerts_of("silent").await, 1);
    h.clock.advance(Duration::minutes(31));
    tick(&h.st).await.unwrap();
    assert_eq!(h.alerts_of("silent").await, 2);
}

#[tokio::test]
async fn a_normal_shutdown_is_not_silence() {
    let h = harness("").await;
    h.pulse(&pulse(A, 1, Some(c::PulseEvent::Start))).await;
    h.pulse(&pulse(A, 2, None)).await;
    h.pulse(&pulse(A, 3, Some(c::PulseEvent::Stopping))).await;
    h.clock.advance(Duration::hours(3));
    tick(&h.st).await.unwrap();
    assert_eq!(h.alerts_of("silent").await, 0);
    assert_eq!(
        h.count("SELECT COUNT(*) FROM pulse_events").await,
        2,
        "start + stopping"
    );
}

#[tokio::test]
async fn silence_inside_quiet_hours_waits_for_morning() {
    let h = harness("").await;
    h.clock.set(t("2026-12-14T19:50:00Z")); // 21:50 Kyiv
    h.pulse(&pulse(A, 1, None)).await;
    h.clock.set(t("2026-12-14T20:30:00Z")); // 22:30 — quiet
    tick(&h.st).await.unwrap();
    assert_eq!(h.alerts_of("silent").await, 0);
    h.clock.set(t("2026-12-15T04:30:00Z")); // 06:30 — still quiet
    tick(&h.st).await.unwrap();
    assert_eq!(h.alerts_of("silent").await, 0);
    h.clock.set(t("2026-12-15T05:05:00Z")); // 07:05
    tick(&h.st).await.unwrap();
    assert_eq!(h.alerts_of("silent").await, 1);
    // Per installation: quiet hours can be changed.
    let n = sqlx::query("UPDATE installations SET quiet_from = '00:00', quiet_to = '00:00'")
        .execute(&h.st.pool)
        .await
        .unwrap();
    assert_eq!(n.rows_affected(), 1);
}

/// Seed a week where the installation started at `hour` (local) every day, then stopped
/// normally yesterday evening.
async fn seed_week(h: &H, id: &str, hour: u32, skip_last_week_same_day: bool) {
    h.clock.set(t("2026-12-13T17:00:00Z")); // Sunday 19:00 Kyiv
    h.pulse(&pulse(id, 1, Some(c::PulseEvent::Stopping))).await;
    for d in 1..=7 {
        if skip_last_week_same_day && d == 7 {
            continue;
        }
        let day = (chrono::NaiveDate::from_ymd_opt(2026, 12, 14).unwrap() - Duration::days(d))
            .format("%Y-%m-%d")
            .to_string();
        sqlx::query(
            "INSERT INTO pulse_hours (install_id, day, bitmap) VALUES (?, ?, ?) \
             ON CONFLICT(install_id, day) DO UPDATE SET bitmap = bitmap | excluded.bitmap",
        )
        .bind(id)
        .bind(day)
        .bind((1i64 << hour) | (1i64 << 15) | (1i64 << 19))
        .execute(&h.st.pool)
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn did_not_come_up_by_the_usual_hour_plus_one_on_a_working_weekday() {
    let h = harness("").await;
    seed_week(&h, A, 9, false).await;
    h.clock.set(t("2026-12-14T07:30:00Z")); // Monday 09:30 Kyiv: before 09:00 + 1 h
    tick(&h.st).await.unwrap();
    assert_eq!(h.alerts_of("did_not_come_up").await, 0);
    assert_eq!(h.alerts_of("silent").await, 0, "it stopped normally");
    h.clock.set(t("2026-12-14T08:01:00Z")); // 10:01
    tick(&h.st).await.unwrap();
    tick(&h.st).await.unwrap();
    assert_eq!(h.alerts_of("did_not_come_up").await, 1);
}

#[tokio::test]
async fn no_did_not_come_up_on_a_day_off_or_when_it_came_up() {
    let h = harness("").await;
    seed_week(&h, A, 9, true).await; // last Monday it did not work
    h.clock.set(t("2026-12-14T12:00:00Z"));
    tick(&h.st).await.unwrap();
    assert_eq!(h.alerts_of("did_not_come_up").await, 0);

    let h = harness("").await;
    seed_week(&h, B, 9, false).await;
    h.clock.set(t("2026-12-14T06:50:00Z")); // 08:50: it came up
    h.pulse(&pulse(B, 1, Some(c::PulseEvent::Start))).await;
    h.pulse(&pulse(B, 2, Some(c::PulseEvent::Stopping))).await;
    h.clock.set(t("2026-12-14T09:00:00Z"));
    tick(&h.st).await.unwrap();
    assert_eq!(h.alerts_of("did_not_come_up").await, 0);
}
