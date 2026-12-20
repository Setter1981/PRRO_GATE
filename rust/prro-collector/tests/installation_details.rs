//! Which build each installation runs (the build, the target it was built for, the version
//! history per build), the companions whatever their names, and the upgrade of a database
//! made by the first schema.

mod common;

use std::borrow::Cow;

use axum::http::StatusCode;
use common::*;
use prro_telemetry_contract as c;

const ID: &str = "0123456789abcdef0123456789abcdef";

fn built(mut p: c::Pulse, build: &str, target: &str) -> c::Pulse {
    p.build = Some(build.into());
    p.target = Some(target.into());
    p
}

async fn history(h: &H) -> Vec<(String, String)> {
    sqlx::query_as(
        "SELECT version, build FROM installation_versions WHERE install_id = ? \
         ORDER BY first_seen_at, build",
    )
    .bind(ID)
    .fetch_all(&h.st.pool)
    .await
    .unwrap()
}

async fn current(h: &H) -> (Option<String>, Option<String>, Option<String>) {
    sqlx::query_as(
        "SELECT current_version, current_build, build_target FROM installations \
         WHERE install_id = ?",
    )
    .bind(ID)
    .fetch_one(&h.st.pool)
    .await
    .unwrap()
}

/// A new build of the same version is a new entry of the history and the installation's
/// current build; a gateway that names no build is one more entry (build `''`) and clears
/// the current build. The export and the pages carry the build and the target.
#[tokio::test]
async fn a_new_build_of_the_same_version_is_a_new_history_entry_and_is_shown() {
    let h = harness("").await;
    let win64 = "x86_64-pc-windows-msvc";
    let win7 = "i686-win7-windows-gnu";
    let ok = |r: Resp| assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    ok(h.pulse(&built(
        pulse(ID, 1, Some(c::PulseEvent::Start)),
        "0.1.0+aaaaaaaa",
        win64,
    ))
    .await);
    assert_eq!(
        current(&h).await,
        (
            Some("0.1.0".into()),
            Some("0.1.0+aaaaaaaa".into()),
            Some(win64.into())
        )
    );
    h.clock.advance(chrono::Duration::minutes(5));
    ok(h.pulse(&built(pulse(ID, 2, None), "0.1.0+aaaaaaaa", win64))
        .await);
    assert_eq!(
        history(&h).await.len(),
        1,
        "the same build again: one entry"
    );

    // The same version, another build (and the 32-bit one): a new entry.
    h.clock.advance(chrono::Duration::minutes(5));
    ok(h.pulse(&built(
        pulse(ID, 1, Some(c::PulseEvent::Start)),
        "0.1.0+bbbbbbbb",
        win7,
    ))
    .await);
    let mut r = report(ID, 1, "0.1.0");
    r.gateway.build = Some("0.1.0+bbbbbbbb".into());
    r.gateway.target = Some(win7.into());
    ok(h.report(&r).await);
    assert_eq!(
        history(&h).await,
        [
            ("0.1.0".to_string(), "0.1.0+aaaaaaaa".to_string()),
            ("0.1.0".to_string(), "0.1.0+bbbbbbbb".to_string()),
        ]
    );
    assert_eq!(
        current(&h).await,
        (
            Some("0.1.0".into()),
            Some("0.1.0+bbbbbbbb".into()),
            Some(win7.into())
        )
    );

    let (cookie, _) = h.login().await;
    let overview = h.get("/", Some(&cookie)).await.body;
    assert!(
        overview.contains("0.1.0+bbbbbbbb") && overview.contains(win7),
        "{overview}"
    );
    let inst = h.get(&format!("/install/{ID}"), Some(&cookie)).await.body;
    assert!(inst.contains("0.1.0+aaaaaaaa") && inst.contains("0.1.0+bbbbbbbb"));
    // The target beside the PC's own operating system.
    let pc = inst.split("<h2>ПК</h2>").nth(1).unwrap();
    let first_table = pc.split("</table>").next().unwrap();
    for needle in [
        win7,
        "windows",
        "Windows 10 Pro 22H2",
        "19045.5247",
        "x86_64",
    ] {
        assert!(first_table.contains(needle), "{needle} in {first_table}");
    }
    let versions = h.get("/versions", Some(&cookie)).await.body;
    assert!(versions.contains("0.1.0+aaaaaaaa") && versions.contains("0.1.0+bbbbbbbb"));

    let dump = prro_collector::export::export(&h.st.pool, None, false)
        .await
        .unwrap();
    assert_eq!(dump["installations"][0]["current_build"], "0.1.0+bbbbbbbb");
    assert_eq!(dump["installations"][0]["build_target"], win7);
    let builds: Vec<&str> = dump["installation_versions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["build"].as_str().unwrap())
        .collect();
    assert!(builds.contains(&"0.1.0+aaaaaaaa") && builds.contains(&"0.1.0+bbbbbbbb"));

    // An older gateway (no build): its own entry, and nothing current to show.
    h.clock.advance(chrono::Duration::minutes(5));
    ok(h.pulse(&pulse(ID, 1, Some(c::PulseEvent::Start))).await);
    assert_eq!(history(&h).await.len(), 3);
    assert!(history(&h)
        .await
        .contains(&("0.1.0".to_string(), String::new())));
    assert_eq!(current(&h).await, (Some("0.1.0".into()), None, None));
}

/// The companions' names mean nothing to the collector: the Maria-304 tap and mirror are
/// stored, exported and shown like the WebCheck mirror, with a version that names a commit
/// kept as sent, and a stale one makes the installation yellow the way a stale mirror does.
#[tokio::test]
async fn maria_companions_are_kept_and_shown_like_the_others_and_stale_is_yellow() {
    let h = harness("").await;
    let mut r = report(ID, 1, "0.1.0");
    let mirror = r.companions[0].clone();
    r.companions = vec![
        c::Companion {
            component: "maria304-tap".into(),
            version: Some("0.1.0+16706dfe".into()),
            ..mirror.clone()
        },
        c::Companion {
            component: "maria304-mirror".into(),
            version: Some("0.1.0+16706dfe.dirty".into()),
            ..mirror.clone()
        },
    ];
    assert_eq!(h.report(&r).await.status, StatusCode::OK);
    let rows: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT component, version FROM companions WHERE install_id = ? ORDER BY component",
    )
    .bind(ID)
    .fetch_all(&h.st.pool)
    .await
    .unwrap();
    assert_eq!(
        rows,
        [
            (
                "maria304-mirror".to_string(),
                Some("0.1.0+16706dfe.dirty".to_string())
            ),
            (
                "maria304-tap".to_string(),
                Some("0.1.0+16706dfe".to_string())
            ),
        ]
    );
    let health: String = sqlx::query_scalar("SELECT health FROM installations")
        .fetch_one(&h.st.pool)
        .await
        .unwrap();
    assert_eq!(health, "green", "alive companions are no reason");
    let dump = prro_collector::export::export(&h.st.pool, Some(ID), false)
        .await
        .unwrap();
    let exported: Vec<(&str, &str)> = dump["companions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| {
            (
                v["component"].as_str().unwrap(),
                v["version"].as_str().unwrap(),
            )
        })
        .collect();
    assert!(exported.contains(&("maria304-tap", "0.1.0+16706dfe")));
    assert!(exported.contains(&("maria304-mirror", "0.1.0+16706dfe.dirty")));
    let (cookie, _) = h.login().await;
    let inst = h.get(&format!("/install/{ID}"), Some(&cookie)).await.body;
    for needle in [
        "maria304-tap",
        "maria304-mirror",
        "0.1.0+16706dfe",
        "0.1.0+16706dfe.dirty",
    ] {
        assert!(inst.contains(needle), "{needle} missing");
    }

    // Stale: each is a yellow reason, worded as for the WebCheck mirror.
    for (seq, (name, other)) in [
        ("maria304-tap", "maria304-mirror"),
        ("maria304-mirror", "maria304-tap"),
        ("webcheck-mirror", "maria304-tap"),
    ]
    .into_iter()
    .enumerate()
    {
        let mut r = report(ID, 2 + seq as u64, "0.1.0");
        r.companions = vec![
            c::Companion {
                component: name.into(),
                state: "stale".into(),
                stale: true,
                ..mirror.clone()
            },
            c::Companion {
                component: other.into(),
                ..mirror.clone()
            },
        ];
        assert_eq!(h.report(&r).await.status, StatusCode::OK);
        let (health, why): (String, String) =
            sqlx::query_as("SELECT health, health_reasons FROM installations")
                .fetch_one(&h.st.pool)
                .await
                .unwrap();
        assert_eq!(health, "yellow", "{name}");
        assert_eq!(why, format!("супутній сервіс {name} не відповідає"));
    }
}

/// A collector that has run on the first schema is upgraded in place at start: its
/// installations and version history stay, the history rows get the empty build.
#[tokio::test]
async fn a_database_of_the_first_schema_is_upgraded_in_place_and_keeps_its_rows() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("collector.sqlite");
    {
        let opts = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(&path)
            .create_if_missing(true)
            .foreign_keys(true);
        let pool = sqlx::SqlitePool::connect_with(opts).await.unwrap();
        let mut first = sqlx::migrate!("./migrations");
        first.migrations = Cow::Owned(first.migrations[..1].to_vec());
        first.run(&pool).await.unwrap();
        for sql in [
            "INSERT INTO enrollment_keys (id, key_sha256, key_prefix, label, created_at) \
             VALUES (1, 'k', 'pek_', 'shop', '2026-12-10T08:00:00Z')",
            "INSERT INTO installations (install_id, secret_sha256, enrollment_key_id, \
             first_seen_at, last_seen_at, current_version, clock_skew_ms) VALUES \
             ('0123456789abcdef0123456789abcdef', 's', 1, '2026-12-10T08:00:00Z', \
             '2026-12-17T08:00:00Z', '0.1.0', NULL)",
            "INSERT INTO installation_versions VALUES ('0123456789abcdef0123456789abcdef', \
             '0.1.0', '2026-12-10T08:00:00Z', '2026-12-17T08:00:00Z')",
            "INSERT INTO registers (install_id, ordinal, fiscal_number, mode, node_mode, \
             shift_state, free_offline_codes, offline_seconds_this_month, held_documents, \
             updated_at) VALUES ('0123456789abcdef0123456789abcdef', 1, '4000000001', 'test', \
             'ONLINE', 'CLOSED', 0, 0, 0, '2026-12-17T08:00:00Z')",
        ] {
            sqlx::query(sql).execute(&pool).await.unwrap();
        }
        pool.close().await;
    }
    let pool = prro_collector::state::open_db(&path).await.unwrap();
    let rows: Vec<(String, String, String, String)> = sqlx::query_as(
        "SELECT version, build, first_seen_at, last_seen_at FROM installation_versions",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        rows,
        [(
            "0.1.0".to_string(),
            String::new(),
            "2026-12-10T08:00:00Z".to_string(),
            "2026-12-17T08:00:00Z".to_string()
        )]
    );
    let (version, build, target): (Option<String>, Option<String>, Option<String>) =
        sqlx::query_as("SELECT current_version, current_build, build_target FROM installations")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        (version.as_deref(), build, target),
        (Some("0.1.0"), None, None)
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM registers")
            .fetch_one(&pool)
            .await
            .unwrap(),
        1
    );
    // A delete still cascades into the rebuilt history.
    assert!(prro_collector::store::delete_installation(&pool, ID)
        .await
        .unwrap());
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM installation_versions")
            .fetch_one(&pool)
            .await
            .unwrap(),
        0
    );
}

/// A collector that has run on schema 5 (`main` before slice 1) is upgraded in place at start
/// to schemas 6–8: its installations keep everything and get no "newest report" mark yet (all
/// rows count as current until the next report); its registers are keyed by fiscal number —
/// two rows of one register whose ordinal had shifted become its newest one, a register
/// without a number keeps its own key; its alerts keep their state, the ones the old rule had
/// given up ('unsent') wait again; the next report updates each register in its own row.
#[tokio::test]
async fn a_database_of_schema_5_is_upgraded_in_place_keeping_its_registers_and_alerts() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("collector.sqlite");
    {
        let opts = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(&path)
            .create_if_missing(true)
            .foreign_keys(true);
        let pool = sqlx::SqlitePool::connect_with(opts).await.unwrap();
        let mut old = sqlx::migrate!("./migrations");
        old.migrations = Cow::Owned(old.migrations[..5].to_vec());
        old.run(&pool).await.unwrap();
        let reg = |ordinal: i64, fiscal: &str, state: &str, at: &str| {
            format!(
                "INSERT INTO registers (install_id, ordinal, fiscal_number, mode, node_mode, \
                 shift_state, free_offline_codes, offline_seconds_this_month, held_documents, \
                 updated_at, health, shift_ever_opened, point_name) VALUES ('{ID}', {ordinal}, \
                 '{fiscal}', 'test', 'ONLINE', '{state}', 5, 0, 0, '{at}', 'green', 1, 'Кава')"
            )
        };
        for sql in [
            "INSERT INTO enrollment_keys (id, key_sha256, key_prefix, label, created_at) \
             VALUES (1, 'k', 'pek_', 'shop', '2026-12-10T08:00:00Z')"
                .to_string(),
            format!(
                "INSERT INTO installations (install_id, secret_sha256, enrollment_key_id, \
                 first_seen_at, last_seen_at, last_report_at, current_version, label, health) \
                 VALUES ('{ID}', 's', 1, '2026-12-10T08:00:00Z', '2026-12-17T08:00:00Z', \
                 '2026-12-17T08:00:00Z', '0.1.0', 'Кава-ПК', 'yellow')"
            ),
            reg(1, "4000000001", "CLOSED", "2026-12-17T08:00:00Z"),
            // 4000000002 was removed: 4000000003 moved from 3 to 2; its old row stayed at 3.
            reg(2, "4000000003", "OPENED", "2026-12-17T08:00:00Z"),
            reg(3, "4000000003", "CLOSED", "2026-12-16T08:00:00Z"),
            reg(4, "", "CLOSED", "2026-12-17T08:00:00Z"),
            "INSERT INTO alerts_log (created_at, kind, dedup_key, text, status, next_attempt_at) \
             VALUES ('2026-12-17T07:00:00Z', 'digest', 'digest:2026-12-17', 'm', 'unsent', \
             '2026-12-17T07:00:00Z'), ('2026-12-17T08:00:00Z', 'new_problem', 'new:1', 'p', \
             'sent', '2026-12-17T08:00:00Z'), ('2026-12-17T09:00:00Z', 'crash', 'crash:1', 'c', \
             'pending', '2026-12-17T09:00:00Z')"
                .to_string(),
            format!(
                "INSERT INTO companions (install_id, component, version, state, stale, \
                 updated_at, counters_json, last_errors_json, host_json, received_at) VALUES \
                 ('{ID}', 'webcheck-mirror', '0.1.0', 'alive', 0, '2026-12-17T08:00:00Z', \
                 '{{\"match\":3}}', '[]', '{{}}', '2026-12-17T08:00:00Z')"
            ),
        ] {
            sqlx::query(&sql).execute(&pool).await.unwrap();
        }
        pool.close().await;
    }
    let pool = prro_collector::state::open_db(&path).await.unwrap();
    let regs: Vec<(String, i64, String, String)> = sqlx::query_as(
        "SELECT register_key, ordinal, fiscal_number, shift_state FROM registers \
         ORDER BY register_key",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        regs,
        [
            ("#4".to_string(), 4, String::new(), "CLOSED".to_string()),
            (
                "4000000001".to_string(),
                1,
                "4000000001".to_string(),
                "CLOSED".to_string()
            ),
            (
                "4000000003".to_string(),
                2,
                "4000000003".to_string(),
                "OPENED".to_string()
            ),
        ]
    );
    let names: (Option<String>, Option<String>, Option<String>, String) = sqlx::query_as(
        "SELECT label, latest_report_at, reports_stalled_since, health FROM installations",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        names,
        (Some("Кава-ПК".into()), None, None, "yellow".to_string())
    );
    let alerts: Vec<(String, String)> =
        sqlx::query_as("SELECT dedup_key, status FROM alerts_log ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(
        alerts,
        [
            ("digest:2026-12-17".to_string(), "pending".to_string()),
            ("new:1".to_string(), "sent".to_string()),
            ("crash:1".to_string(), "pending".to_string()),
        ]
    );
    for (status, ok) in [("expired", true), ("unsent", false)] {
        let r = sqlx::query(
            "INSERT INTO alerts_log (created_at, kind, dedup_key, text, status, next_attempt_at) \
             VALUES ('t', 'k', ?, 'x', ?, 't')",
        )
        .bind(format!("check:{status}"))
        .bind(status)
        .execute(&pool)
        .await;
        assert_eq!(r.is_ok(), ok, "{status}");
    }
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM companions")
            .fetch_one(&pool)
            .await
            .unwrap(),
        1
    );

    // The next report: each register in its own row (by fiscal number), the mark set.
    let mut cfg = prro_collector::config::Config::parse("").unwrap();
    cfg.database = path.clone();
    let clock = prro_collector::state::TestClock::new(t("2026-12-18T08:00:00Z"));
    let st = prro_collector::state::build(
        cfg,
        pool.clone(),
        path.clone(),
        clock,
        prro_collector::state::DiskProbe::Fixed(std::sync::Arc::new(
            std::sync::atomic::AtomicU64::new(100 * GIB),
        )),
    );
    let mut r = report(ID, 1, "0.1.0");
    r.registers = vec![
        register(1, "4000000001", "ONLINE"),
        register(2, "4000000003", "ONLINE"),
    ];
    let json = serde_json::to_vec(&r).unwrap();
    let mut tx = pool.begin().await.unwrap();
    prro_collector::store::apply_report(&mut tx, &st, &r, &json, json.len(), st.now())
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let regs: Vec<(String, i64, String)> = sqlx::query_as(
        "SELECT register_key, ordinal, updated_at FROM registers ORDER BY register_key",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        regs,
        [
            ("#4".to_string(), 4, "2026-12-17T08:00:00Z".to_string()),
            (
                "4000000001".to_string(),
                1,
                "2026-12-18T08:00:00Z".to_string()
            ),
            (
                "4000000003".to_string(),
                2,
                "2026-12-18T08:00:00Z".to_string()
            ),
        ]
    );
    let latest: Option<String> = sqlx::query_scalar("SELECT latest_report_at FROM installations")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(latest.as_deref(), Some("2026-12-18T08:00:00Z"));
    // A delete still cascades into the rebuilt registers.
    assert!(prro_collector::store::delete_installation(&pool, ID)
        .await
        .unwrap());
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM registers")
            .fetch_one(&pool)
            .await
            .unwrap(),
        0
    );
}

async fn clock_and_health(h: &H) -> (Option<i64>, String, String) {
    sqlx::query_as(
        "SELECT pulse_clock_skew_ms, health, health_reasons FROM installations \
         WHERE install_id = ?",
    )
    .bind(ID)
    .fetch_one(&h.st.pool)
    .await
    .unwrap()
}

/// Each pulse records how far the PC clock is from the collector's (its `sent_at` minus the
/// time it arrived, less the travel time); past two minutes the next report makes the
/// installation yellow with the difference in words — unless the report carries the
/// gateway's own reading against the tax service, which decides then. A few seconds are
/// nothing; an unreadable `sent_at` is no figure.
#[tokio::test]
async fn the_pulse_shows_the_pc_clock_and_minutes_off_make_the_installation_yellow() {
    let h = harness("").await; // the collector's clock: 08:00:00Z
    let mut p = pulse(ID, 1, Some(c::PulseEvent::Start));
    p.sent_at = "2026-12-14T07:54:32Z".into(); // the PC 5 min 28 s behind
    assert_eq!(h.pulse(&p).await.status, StatusCode::OK);
    let mut r = report(ID, 1, "0.1.0");
    r.pc_clock = None; // test registers: the gateway could not ask the tax service
    assert_eq!(h.report(&r).await.status, StatusCode::OK);
    assert_eq!(
        clock_and_health(&h).await,
        (
            Some(-328_000),
            "yellow".to_string(),
            "годинник ПК відстає на 5 хв 28 с (за пульсом)".to_string()
        )
    );
    let (cookie, _) = h.login().await;
    let inst = h.get(&format!("/install/{ID}"), Some(&cookie)).await.body;
    assert!(inst.contains("Годинник за пульсом, с") && inst.contains("<td>-328</td>"));
    assert!(inst.contains("годинник ПК відстає на 5 хв 28 с (за пульсом)"));
    let dump = prro_collector::export::export(&h.st.pool, Some(ID), false)
        .await
        .unwrap();
    assert_eq!(dump["installations"][0]["pulse_clock_skew_ms"], -328_000);

    // The gateway's own reading, when the report has it, decides.
    let mut r = report(ID, 2, "0.1.0");
    r.pc_clock = Some(c::PcClock {
        skew_ms: 900,
        checked_at: "2026-12-14T07:59:00Z".into(),
    });
    assert_eq!(h.report(&r).await.status, StatusCode::OK);
    assert_eq!(clock_and_health(&h).await.1, "green");

    // Seconds off: recorded, no reason.
    h.clock.advance(chrono::Duration::minutes(5));
    let mut p = pulse(ID, 2, None);
    p.sent_at = "2026-12-14T08:04:57Z".into();
    assert_eq!(h.pulse(&p).await.status, StatusCode::OK);
    let mut r = report(ID, 3, "0.1.0");
    r.pc_clock = None;
    assert_eq!(h.report(&r).await.status, StatusCode::OK);
    assert_eq!(
        clock_and_health(&h).await,
        (Some(-3_000), "green".to_string(), String::new())
    );

    // A PC ahead, and an unreadable time.
    h.clock.advance(chrono::Duration::minutes(5));
    let mut p = pulse(ID, 3, None);
    p.sent_at = "2026-12-14T08:13:00Z".into();
    assert_eq!(h.pulse(&p).await.status, StatusCode::OK);
    assert_eq!(clock_and_health(&h).await.0, Some(180_000));
    let mut p = pulse(ID, 4, None);
    p.sent_at = "сьогодні".into();
    assert_eq!(h.pulse(&p).await.status, StatusCode::OK);
    assert_eq!(clock_and_health(&h).await.0, None);
}

async fn register_rows(h: &H) -> Vec<(i64, String, String, Option<i64>)> {
    sqlx::query_as(
        "SELECT ordinal, health, health_reasons, shift_ever_opened FROM registers \
         WHERE install_id = ? ORDER BY ordinal",
    )
    .bind(ID)
    .fetch_all(&h.st.pool)
    .await
    .unwrap()
}

async fn install_health(h: &H) -> (String, String) {
    sqlx::query_as("SELECT health, health_reasons FROM installations WHERE install_id = ?")
        .bind(ID)
        .fetch_one(&h.st.pool)
        .await
        .unwrap()
}

/// Registers that never opened a shift have no offline codes yet: that is no reason, and the
/// installation stays green — they are "not used" (not judged, not green, not counted). The
/// same report from an older gateway (which does not say) is yellow as before; a register that
/// has worked and has no codes is yellow.
#[tokio::test]
async fn a_register_that_never_worked_is_not_yellow_for_having_no_offline_codes() {
    let h = harness("").await;
    let line = |ordinal: u32, worked: Option<bool>| c::Register {
        shift_state: "CLOSED".into(),
        free_offline_codes: 0,
        offline_seconds_this_month: 0,
        shift_ever_opened: worked,
        ..register(ordinal, &format!("400000000{ordinal}"), "ONLINE")
    };
    let mut r = report(ID, 1, "0.1.0");
    r.registers = (1..=5).map(|n| line(n, Some(false))).collect();
    assert_eq!(h.report(&r).await.status, StatusCode::OK);
    assert_eq!(install_health(&h).await, ("green".into(), String::new()));
    for (ordinal, health, why, worked) in register_rows(&h).await {
        assert_eq!(
            (health.as_str(), why.as_str(), worked),
            ("unused", "", Some(0)),
            "register {ordinal}"
        );
    }
    let (cookie, _) = h.login().await;
    let inst = h.get(&format!("/install/{ID}"), Some(&cookie)).await.body;
    assert!(inst.contains("Зміни відкривались") && inst.contains("<td>ні</td>"));
    let dump = prro_collector::export::export(&h.st.pool, Some(ID), false)
        .await
        .unwrap();
    assert_eq!(dump["registers"][0]["shift_ever_opened"], 0);

    // An older gateway does not say: judged as before.
    let mut r = report(ID, 2, "0.1.0");
    r.registers = (1..=5).map(|n| line(n, None)).collect();
    assert_eq!(h.report(&r).await.status, StatusCode::OK);
    assert_eq!(
        install_health(&h).await,
        ("yellow".into(), "каси: yellow".into())
    );
    for (ordinal, health, why, worked) in register_rows(&h).await {
        assert_eq!(
            (health.as_str(), why.as_str(), worked),
            ("yellow", "мало офлайн-кодів: 0", None),
            "register {ordinal}"
        );
    }

    // One never used, one that has worked and has no codes.
    let mut r = report(ID, 3, "0.1.0");
    r.registers = vec![line(1, Some(false)), line(2, Some(true))];
    assert_eq!(h.report(&r).await.status, StatusCode::OK);
    assert_eq!(install_health(&h).await.0, "yellow");
    let rows = register_rows(&h).await;
    assert_eq!(
        (rows[0].1.as_str(), rows[0].2.as_str(), rows[0].3),
        ("unused", "", Some(0))
    );
    assert_eq!(
        (rows[1].1.as_str(), rows[1].2.as_str(), rows[1].3),
        ("yellow", "мало офлайн-кодів: 0", Some(1))
    );
}
