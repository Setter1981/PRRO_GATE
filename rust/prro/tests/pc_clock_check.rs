//! K4 — this PC's clock against the tax service's (`runtime::clock_check`), through the real
//! command client (`UnsignedCommandClient`) against a local stub of `ServerState` whose clock
//! the test sets, real migrated databases, and the admin page's real router for the banner.
//!
//! Pinned here: the skew is taken at the middle of the round trip; within the threshold is on
//! time, over it is wrong; a change is audited once (wrong, right again) — not every check; a
//! gateway with demo registers only asks nothing (no request reaches the stub); a failed check
//! gives no verdict, and after three in a row the overview says so; the banner appears and
//! goes; a restart keeps the audited state; the loop checks at once and stops on shutdown.
//!
//! Nothing here reaches the tax service: every address is the local stub's (or a closed local
//! port); the registers' fiscal address is under `.invalid`.

mod admin_ui_common;
mod admin_ui_write_common;

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, FixedOffset, SecondsFormat, TimeZone, Utc};
use prro::admin_ui::{self, AdminUiState};
use prro::config::{AppConfig, SupervisorCfg};
use prro::db::open_pool;
use prro::runtime::clock_check::{
    self, check_once, ClockCheck, Outcome, Settings, Verdict, AUDIT_ENTITY_ID, AUDIT_ENTITY_TYPE,
    EVENT_BACK_ON_TIME, EVENT_SKEWED,
};
use prro::services::time_budget::Clock;
use prro::transports::dps_cmd::{CommandClientSettings, UnsignedCommandClient};
use sqlx::SqlitePool;
use wiremock::matchers::any;
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use admin_ui_common::{get, send, visible_text};
use admin_ui_write_common::sign_in;

const PROD_FN: &str = "4000000001";
const TEST_FN: &str = "4000000002";
const MAX_SKEW: Duration = Duration::from_secs(60);

fn t0() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 11, 8, 0, 0).unwrap()
}

/// This PC's clock: each reading `step_ms` after the one before — so one check (two
/// readings) sees a round trip of exactly `step_ms`.
struct StepClock {
    next_ms: AtomicI64,
    step_ms: i64,
}

impl StepClock {
    fn new(start: DateTime<Utc>, step_ms: i64) -> Self {
        Self {
            next_ms: AtomicI64::new(start.timestamp_millis()),
            step_ms,
        }
    }
    fn set(&self, start: DateTime<Utc>) {
        self.next_ms
            .store(start.timestamp_millis(), Ordering::SeqCst);
    }
}

impl Clock for StepClock {
    fn now_utc(&self) -> DateTime<Utc> {
        let ms = self.next_ms.fetch_add(self.step_ms, Ordering::SeqCst);
        Utc.timestamp_millis_opt(ms).single().unwrap()
    }
}

/// The stub's `ServerState`: the time the test set, written as the tax service writes it
/// (local Kyiv offset, milliseconds).
#[derive(Clone)]
struct ServerClock(Arc<Mutex<DateTime<Utc>>>);

impl ServerClock {
    fn set(&self, t: DateTime<Utc>) {
        *self.0.lock().unwrap() = t;
    }
}

impl Respond for ServerClock {
    fn respond(&self, _: &Request) -> ResponseTemplate {
        let t = *self.0.lock().unwrap();
        let kyiv = t.with_timezone(&FixedOffset::east_opt(2 * 3600).unwrap());
        ResponseTemplate::new(200).set_body_string(format!(
            "{{\"Timestamp\":\"{}\"}}",
            kyiv.to_rfc3339_opts(SecondsFormat::Millis, false)
        ))
    }
}

struct Stand {
    _dir: tempfile::TempDir,
    pool: SqlitePool,
    supervisor: SupervisorCfg,
    stub: MockServer,
    server: ServerClock,
    client: UnsignedCommandClient,
    check: ClockCheck,
}

fn supervisor() -> SupervisorCfg {
    AppConfig::from_toml(
        "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"x.db\"\n\
         secure_db_path = \"x.db_secure\"\n\n[admin_ui]\nenabled = false\n\
         listen = \"127.0.0.1:8443\"\n\n[supervisor]\nenabled = true\n\n[supervisor.dps]\n\
         endpoint = \"https://fs.example.invalid:8443\"\n",
    )
    .unwrap()
    .supervisor
}

/// A gateway with `registers` (fiscal number, mode) and a stub `ServerState`.
async fn stand(registers: &[(&str, &str)]) -> Stand {
    let dir = tempfile::tempdir().unwrap();
    let pool = open_pool(&dir.path().join("main.db")).await.unwrap();
    for (fiscal_number, mode) in registers {
        sqlx::query(
            "INSERT INTO fiscal_number_config(fiscal_number, tax_number, fiscal_mode) \
             VALUES (?, '12345678', ?)",
        )
        .bind(fiscal_number)
        .bind(mode)
        .execute(&pool)
        .await
        .unwrap();
    }
    let stub = MockServer::start().await;
    let server = ServerClock(Arc::new(Mutex::new(t0())));
    Mock::given(any())
        .respond_with(server.clone())
        .mount(&stub)
        .await;
    let client =
        UnsignedCommandClient::new(CommandClientSettings::new(format!("{}/fs/cmd", stub.uri())));
    Stand {
        _dir: dir,
        pool,
        supervisor: supervisor(),
        stub,
        server,
        client,
        check: ClockCheck::default(),
    }
}

impl Stand {
    async fn check(&self, clock: &StepClock) -> Outcome {
        check_once(
            &self.pool,
            &self.supervisor,
            &self.client,
            clock,
            MAX_SKEW,
            &self.check,
        )
        .await
    }

    async fn requests(&self) -> usize {
        self.stub.received_requests().await.unwrap().len()
    }
}

/// The clock audit rows, oldest first: (event_type, payload).
async fn clock_rows(pool: &SqlitePool) -> Vec<(String, String)> {
    sqlx::query_as(
        "SELECT event_type, COALESCE(event_payload_json, '') FROM audit_log \
         WHERE entity_type = ? AND entity_id = ? ORDER BY audit_id",
    )
    .bind(AUDIT_ENTITY_TYPE)
    .bind(AUDIT_ENTITY_ID)
    .fetch_all(pool)
    .await
    .unwrap()
}

fn verdict(outcome: &Outcome) -> Option<(Verdict, i64)> {
    match outcome {
        Outcome::Judged(j) => Some((j.verdict, j.skew_ms)),
        _ => None,
    }
}

/// A local clock 2 s a round trip; the server at `skew_s` behind the midpoint (so this PC is
/// `skew_s` ahead).
fn set_skew(stand: &Stand, clock: &StepClock, start: DateTime<Utc>, skew_s: i64) {
    clock.set(start);
    stand
        .server
        .set(start + chrono::Duration::seconds(1) - chrono::Duration::seconds(skew_s));
}

#[tokio::test]
async fn within_the_threshold_is_on_time_and_audits_nothing() {
    let s = stand(&[(PROD_FN, "prod")]).await;
    let clock = StepClock::new(t0(), 2_000);
    set_skew(&s, &clock, t0(), 30);
    let out = s.check(&clock).await;
    assert_eq!(verdict(&out), Some((Verdict::OnTime, 30_000)), "{out:?}");
    set_skew(&s, &clock, t0(), -60);
    let out = s.check(&clock).await;
    assert_eq!(verdict(&out), Some((Verdict::OnTime, -60_000)), "{out:?}");
    assert!(clock_rows(&s.pool).await.is_empty());
    assert_eq!(s.check.status().skewed(), None);

    // The question is the unsigned `ServerState`, as the tax service's own client sends it.
    let requests = s.stub.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    let body: serde_json::Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert_eq!(body, serde_json::json!({"Command": "ServerState"}));
}

#[tokio::test]
async fn over_the_threshold_is_skewed_and_each_change_is_audited_once() {
    let s = stand(&[(PROD_FN, "prod")]).await;
    let clock = StepClock::new(t0(), 2_000);

    set_skew(&s, &clock, t0(), 75);
    let out = s.check(&clock).await;
    assert_eq!(verdict(&out), Some((Verdict::Skewed, 75_000)), "{out:?}");
    set_skew(&s, &clock, t0(), -61);
    let out = s.check(&clock).await;
    assert_eq!(verdict(&out), Some((Verdict::Skewed, -61_000)), "{out:?}");
    let rows = clock_rows(&s.pool).await;
    assert_eq!(rows.len(), 1, "still wrong: no second row — {rows:?}");
    assert_eq!(rows[0].0, EVENT_SKEWED);
    let payload: serde_json::Value = serde_json::from_str(&rows[0].1).unwrap();
    assert_eq!(payload["skew_ms"], 75_000);
    assert_eq!(payload["max_skew_seconds"], 60);
    assert_eq!(payload["round_trip_ms"], 2_000);

    set_skew(&s, &clock, t0(), 5);
    let out = s.check(&clock).await;
    assert_eq!(verdict(&out), Some((Verdict::OnTime, 5_000)), "{out:?}");
    set_skew(&s, &clock, t0(), 0);
    s.check(&clock).await;
    let events: Vec<String> = clock_rows(&s.pool).await.into_iter().map(|r| r.0).collect();
    assert_eq!(events, [EVENT_SKEWED, EVENT_BACK_ON_TIME]);

    set_skew(&s, &clock, t0(), 3600);
    s.check(&clock).await;
    let events: Vec<String> = clock_rows(&s.pool).await.into_iter().map(|r| r.0).collect();
    assert_eq!(events, [EVENT_SKEWED, EVENT_BACK_ON_TIME, EVENT_SKEWED]);
}

/// The canary of the midpoint: a round trip of 8 s and a skew of 58 s either way. Taken at the
/// middle it is on time; taken when the answer came (+62 s) or when the question went (−62 s)
/// it would be wrong.
#[tokio::test]
async fn the_skew_is_taken_at_the_middle_of_the_round_trip() {
    let s = stand(&[(PROD_FN, "prod")]).await;
    let clock = StepClock::new(t0(), 8_000);
    let mid = t0() + chrono::Duration::seconds(4);

    clock.set(t0());
    s.server.set(mid - chrono::Duration::seconds(58));
    let out = s.check(&clock).await;
    assert_eq!(verdict(&out), Some((Verdict::OnTime, 58_000)), "{out:?}");

    clock.set(t0());
    s.server.set(mid + chrono::Duration::seconds(58));
    let out = s.check(&clock).await;
    assert_eq!(verdict(&out), Some((Verdict::OnTime, -58_000)), "{out:?}");
    assert!(clock_rows(&s.pool).await.is_empty());
}

#[tokio::test]
async fn a_round_trip_over_ten_seconds_gives_no_verdict() {
    let s = stand(&[(PROD_FN, "prod")]).await;
    let clock = StepClock::new(t0(), 10_001);
    s.server.set(t0());
    let out = s.check(&clock).await;
    assert!(matches!(out, Outcome::NoVerdict(_)), "{out:?}");
    assert_eq!(s.check.status().last, None);
    assert_eq!(s.check.status().consecutive_failures, 1);
}

#[tokio::test]
async fn a_gateway_with_demo_registers_only_asks_nothing() {
    let s = stand(&[(TEST_FN, "test")]).await;
    let clock = StepClock::new(t0(), 2_000);
    set_skew(&s, &clock, t0(), 3600);
    assert_eq!(s.check(&clock).await, Outcome::NothingToCheck);
    assert_eq!(
        s.requests().await,
        0,
        "no request may reach the command API"
    );
    assert_eq!(s.check.status(), Default::default());

    // No register at all: the same.
    let empty = stand(&[]).await;
    assert_eq!(empty.check(&clock).await, Outcome::NothingToCheck);
    assert_eq!(empty.requests().await, 0);

    // A production register beside the demo one: asked once — one clock, one question.
    sqlx::query(
        "INSERT INTO fiscal_number_config(fiscal_number, tax_number, fiscal_mode) \
         VALUES (?, '12345678', 'prod')",
    )
    .bind(PROD_FN)
    .execute(&s.pool)
    .await
    .unwrap();
    set_skew(&s, &clock, t0(), 3600);
    assert_eq!(verdict(&s.check(&clock).await).unwrap().0, Verdict::Skewed);
    assert_eq!(s.requests().await, 1);

    // Back to demo registers only: nothing to compare with, so no banner is kept up either.
    sqlx::query("UPDATE fiscal_number_config SET fiscal_mode = 'test'")
        .execute(&s.pool)
        .await
        .unwrap();
    assert_eq!(s.check(&clock).await, Outcome::NothingToCheck);
    assert_eq!(s.check.status(), Default::default());
    assert_eq!(s.requests().await, 1);
}

/// A round trip of exactly zero (both readings in the same millisecond — a coarse clock, a
/// local stub) is a reading like any other and is judged; only a NEGATIVE one means the clock
/// moved (mutation diff gate: `<` → `<=` in `check_once` refused it).
#[tokio::test]
async fn a_round_trip_of_zero_is_judged() {
    let s = stand(&[(PROD_FN, "prod")]).await;
    let clock = StepClock::new(t0(), 0);
    s.server.set(t0());
    let out = s.check(&clock).await;
    assert_eq!(verdict(&out), Some((Verdict::OnTime, 0)), "{out:?}");
}

/// The local clock moved back during the question: no verdict.
#[tokio::test]
async fn a_clock_that_moved_back_gives_no_verdict() {
    let s = stand(&[(PROD_FN, "prod")]).await;
    let clock = StepClock::new(t0(), -1_000);
    s.server.set(t0());
    let out = s.check(&clock).await;
    assert!(matches!(out, Outcome::NoVerdict(_)), "{out:?}");
    assert_eq!(s.check.status().last, None);
}

/// The loop as the service starts it: only with `[supervisor.dps] command_url` set and the
/// check enabled; it asks the address at once, unsigned, and stops on shutdown.
#[tokio::test]
async fn the_service_runs_the_loop_only_with_an_address() {
    async fn boot(dir: &std::path::Path, dps_extra: &str, tail: &str) -> prro::App {
        let p = |name: &str| dir.join(name).display().to_string().replace('\\', "/");
        let cfg = AppConfig::from_toml(&format!(
            "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"{}\"\n\
             secure_db_path = \"{}\"\n\n[admin_ui]\nenabled = false\nlisten = \"127.0.0.1:8081\"\n\n\
             [supervisor]\nenabled = true\n\n[supervisor.dps]\n\
             endpoint = \"https://fs.example.invalid:8443\"\n{dps_extra}\n{tail}",
            p("main.db"),
            p("secure.db"),
        ))
        .unwrap();
        let app = prro::App::boot(cfg).await.unwrap();
        sqlx::query(
            "INSERT INTO fiscal_number_config(fiscal_number, tax_number, fiscal_mode) \
             VALUES (?, '12345678', 'prod')",
        )
        .bind(PROD_FN)
        .execute(app.db())
        .await
        .unwrap();
        app
    }
    let stub = MockServer::start().await;
    Mock::given(any())
        .respond_with(ServerClock(Arc::new(Mutex::new(Utc::now()))))
        .mount(&stub)
        .await;
    let url = format!("command_url = \"{}/fs/cmd\"", stub.uri());
    let (_tx, rx) = tokio::sync::watch::channel(false);

    let dir = tempfile::tempdir().unwrap();
    let app = boot(dir.path(), "", "").await;
    assert!(clock_check::spawn_if_configured(&app, ClockCheck::default(), rx.clone()).is_none());
    drop(app);

    let dir = tempfile::tempdir().unwrap();
    let app = boot(dir.path(), &url, "[clock_check]\nenabled = false\n").await;
    assert!(clock_check::spawn_if_configured(&app, ClockCheck::default(), rx.clone()).is_none());
    drop(app);
    assert!(stub.received_requests().await.unwrap().is_empty());

    let dir = tempfile::tempdir().unwrap();
    let app = boot(dir.path(), &url, "").await;
    let check = ClockCheck::default();
    let (tx, rx) = tokio::sync::watch::channel(false);
    let handle = clock_check::spawn_if_configured(&app, check.clone(), rx).expect("runs");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while check.status().last.is_none() {
        assert!(tokio::time::Instant::now() < deadline, "no check at start");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(check.status().last.unwrap().verdict, Verdict::OnTime);
    let requests = stub.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].url.path(), "/fs/cmd");
    assert_eq!(&requests[0].body[..], br#"{"Command":"ServerState"}"#);
    tx.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .expect("the loop stops on shutdown")
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn a_failed_check_gives_no_verdict_and_keeps_the_last_one() {
    let s = stand(&[(PROD_FN, "prod")]).await;
    let clock = StepClock::new(t0(), 2_000);
    set_skew(&s, &clock, t0(), 90);
    assert_eq!(verdict(&s.check(&clock).await).unwrap().0, Verdict::Skewed);

    // The tax service answers with an error, then not in the shape of a clock.
    s.stub.reset().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(500).set_body_string("busy"))
        .up_to_n_times(1)
        .mount(&s.stub)
        .await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(200).set_body_string("{\"Timestamp\":\"soon\"}"))
        .mount(&s.stub)
        .await;
    for _ in 0..2 {
        let out = s.check(&clock).await;
        assert!(matches!(out, Outcome::NoVerdict(_)), "{out:?}");
    }
    let status = s.check.status();
    assert_eq!(status.skewed().map(|j| j.skew_ms), Some(90_000));
    assert_eq!(status.consecutive_failures, 2);
    assert!(!status.unverified());

    // Nothing listens at all.
    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = closed.local_addr().unwrap().port();
    drop(closed);
    let unreachable = UnsignedCommandClient::new(CommandClientSettings::new(format!(
        "http://127.0.0.1:{port}/fs/cmd"
    )));
    let out = check_once(
        &s.pool,
        &s.supervisor,
        &unreachable,
        &clock,
        MAX_SKEW,
        &s.check,
    )
    .await;
    assert!(matches!(out, Outcome::NoVerdict(_)), "{out:?}");
    assert!(s.check.status().unverified());
    // No verdict is no change: only the first row.
    assert_eq!(clock_rows(&s.pool).await.len(), 1);
}

#[tokio::test]
async fn a_restart_keeps_the_audited_state() {
    let s = stand(&[(PROD_FN, "prod")]).await;
    let clock = StepClock::new(t0(), 2_000);
    set_skew(&s, &clock, t0(), -120);
    s.check(&clock).await;
    assert_eq!(clock_rows(&s.pool).await.len(), 1);

    // The service starts again: the wrong clock is shown before the first check, and a check
    // that finds it still wrong writes no second row.
    let again = ClockCheck::default();
    clock_check::seed_from_audit(&s.pool, &again).await.unwrap();
    assert_eq!(again.status().skewed().map(|j| j.skew_ms), Some(-120_000));
    let out = check_once(&s.pool, &s.supervisor, &s.client, &clock, MAX_SKEW, &again).await;
    assert_eq!(verdict(&out).unwrap().0, Verdict::Skewed);
    assert_eq!(clock_rows(&s.pool).await.len(), 1);
}

/// The admin overview: the banner while the clock is wrong, gone once it is right; the note
/// after three checks without a verdict.
#[tokio::test]
async fn the_overview_shows_the_banner_until_the_clock_is_right() {
    let s = stand(&[(PROD_FN, "prod")]).await;
    let dir = tempfile::tempdir().unwrap();
    let secure = prro::db::open_secure_pool(&dir.path().join("secure.db"))
        .await
        .unwrap();
    let state = AdminUiState::with_clock(
        s.pool.clone(),
        secure,
        None,
        admin_ui_common::BOUND.parse().unwrap(),
        Arc::new(prro::services::time_budget::SystemClock),
        10,
    )
    .with_clock_check(s.check.clone());
    let router = admin_ui::router(state);
    let (cookie, _) = sign_in(&router).await;
    let overview = || async { visible_text(&send(&router, get("/", Some(&cookie))).await.body) };

    let clock = StepClock::new(t0(), 2_000);
    assert!(!overview().await.contains("Годинник ПК"));

    set_skew(&s, &clock, t0(), 75);
    s.check(&clock).await;
    let page = overview().await;
    assert!(
        page.contains(
            "Годинник ПК розходиться з ДПС на 75 с (ПК поспішає) — перевірте час Windows"
        ),
        "{page}"
    );

    set_skew(&s, &clock, t0(), -10);
    s.check(&clock).await;
    let page = overview().await;
    assert!(!page.contains("Годинник ПК"), "{page}");
    assert!(!page.contains("не вдалося перевірити"), "{page}");

    s.stub.reset().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(503))
        .mount(&s.stub)
        .await;
    for n in 1..=3 {
        s.check(&clock).await;
        let page = overview().await;
        assert_eq!(
            page.contains("Час ПК не вдалося перевірити за годинником ДПС"),
            n == 3,
            "after {n}: {page}"
        );
    }
}

#[tokio::test]
async fn the_loop_checks_at_once_and_stops_on_shutdown() {
    let s = stand(&[(PROD_FN, "prod")]).await;
    s.server.set(Utc::now() - chrono::Duration::seconds(300));
    let (tx, rx) = tokio::sync::watch::channel(false);
    let handle = clock_check::spawn_loop(
        s.pool.clone(),
        s.supervisor.clone(),
        Arc::new(s.client.clone()),
        Arc::new(prro::services::time_budget::SystemClock),
        Settings {
            interval: Duration::from_secs(3600),
            max_skew: MAX_SKEW,
        },
        s.check.clone(),
        rx,
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while s.check.status().last.is_none() {
        assert!(tokio::time::Instant::now() < deadline, "no check at start");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(s.check.status().skewed().is_some());
    assert_eq!(s.requests().await, 1);
    tx.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .expect("the loop stops on shutdown")
        .unwrap()
        .unwrap();
}
