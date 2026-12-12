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
    self, check_once, ClockCheck, ClockStatus, Outcome, Settings, Verdict, AUDIT_ENTITY_ID,
    AUDIT_ENTITY_TYPE, EVENT_BACK_ON_TIME, EVENT_SKEWED, MAX_ROUND_TRIP,
};
use prro::services::time_budget::Clock;
use prro::transports::dps_cmd::{CommandClientSettings, UnsignedCommandClient};
use sqlx::SqlitePool;
use tracing::instrument::WithSubscriber;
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

/// The log as the service's own subscriber writes it (plain text, every level), captured.
#[derive(Clone, Default)]
struct LogCapture(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for LogCapture {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogCapture {
    type Writer = Self;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

impl LogCapture {
    fn subscriber(&self) -> impl tracing::Subscriber + Send + Sync + 'static {
        tracing_subscriber::fmt()
            .with_writer(self.clone())
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .finish()
    }

    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }

    /// The WARN lines that say `what`.
    fn warnings(&self, what: &str) -> usize {
        self.text()
            .lines()
            .filter(|line| line.contains(" WARN ") && line.contains(what))
            .count()
    }
}

/// `check_once`'s WARN about a wrong clock.
const SKEW_WARNING: &str = "this PC's clock differs from the tax service's";
/// `spawn_if_configured`'s WARN about settings out of bounds.
const CLAMP_WARNING: &str = "clock_check settings out of bounds; clamped";

/// A gateway booted as the service boots, with one production register; `dps_extra` goes into
/// `[supervisor.dps]`, `tail` after it.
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

/// Whether `done` holds of the check's status within `limit` (real time).
async fn within(limit: Duration, check: &ClockCheck, done: impl Fn(&ClockStatus) -> bool) -> bool {
    let deadline = tokio::time::Instant::now() + limit;
    while !done(&check.status()) {
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    true
}

/// The loop as the service starts it on `app` (`spawn_if_configured`), stopped once
/// `done` holds of its status (or after `limit`); whether it held, and the log
/// `spawn_if_configured` wrote while starting the loop.
async fn run_the_service_loop(
    app: &prro::App,
    check: &ClockCheck,
    limit: Duration,
    done: impl Fn(&ClockStatus) -> bool,
) -> (bool, LogCapture) {
    let log = LogCapture::default();
    let (tx, rx) = tokio::sync::watch::channel(false);
    let handle = tracing::subscriber::with_default(log.subscriber(), || {
        clock_check::spawn_if_configured(app, check.clone(), rx)
    })
    .expect("runs");
    let held = within(limit, check, done).await;
    tx.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .expect("the loop stops on shutdown")
        .unwrap()
        .unwrap();
    (held, log)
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

/// A round trip of exactly [`MAX_ROUND_TRIP`] is judged (one millisecond more is not —
/// `a_round_trip_over_ten_seconds_gives_no_verdict`). Mutation diff gate: `>` → `>=` on the
/// limit in `check_once` refused it.
#[tokio::test]
async fn a_round_trip_of_exactly_ten_seconds_is_judged() {
    assert_eq!(MAX_ROUND_TRIP, Duration::from_secs(10));
    let s = stand(&[(PROD_FN, "prod")]).await;
    let clock = StepClock::new(t0(), 10_000);
    s.server.set(t0() + chrono::Duration::seconds(5));
    let out = s.check(&clock).await;
    assert_eq!(verdict(&out), Some((Verdict::OnTime, 0)), "{out:?}");
}

/// The module's promise "a WARN in the log at every such check": a wrong clock is warned at
/// every check (though audited once), a right one never. Mutation diff gate: `==` → `!=` on
/// the verdict in `check_once` warned about the right clock and not the wrong one.
#[tokio::test]
async fn a_wrong_clock_is_warned_at_every_check_a_right_one_never() {
    let s = stand(&[(PROD_FN, "prod")]).await;
    let clock = StepClock::new(t0(), 2_000);
    let log = LogCapture::default();
    let mut checked = Vec::new();
    for skew_s in [30, 75, 75, -61, 0] {
        set_skew(&s, &clock, t0(), skew_s);
        let out = s.check(&clock).with_subscriber(log.subscriber()).await;
        checked.push((verdict(&out).unwrap().0, log.warnings(SKEW_WARNING)));
    }
    assert_eq!(
        checked,
        [
            (Verdict::OnTime, 0),
            (Verdict::Skewed, 1),
            (Verdict::Skewed, 2),
            (Verdict::Skewed, 3),
            (Verdict::OnTime, 3),
        ],
        "{}",
        log.text()
    );
    assert_eq!(
        clock_rows(&s.pool).await.len(),
        2,
        "audited once per change"
    );
}

/// A restart after the clock came right again (the last row `PC_CLOCK_OK`): nothing is shown
/// before the first check — the seed shows only a WRONG clock; a check that finds the clock
/// right writes no row, one that finds it wrong writes ONE. No rows at all: the same. Mutation
/// diff gate: `&&` → `||` in `seed_from_audit` showed the old "on time" as a verdict of this
/// run.
#[tokio::test]
async fn a_restart_after_the_clock_came_right_shows_nothing_and_audits_only_a_change() {
    let s = stand(&[(PROD_FN, "prod")]).await;
    let clock = StepClock::new(t0(), 2_000);
    set_skew(&s, &clock, t0(), 90);
    s.check(&clock).await;
    set_skew(&s, &clock, t0(), 0);
    s.check(&clock).await;
    let events = || async {
        clock_rows(&s.pool)
            .await
            .into_iter()
            .map(|r| r.0)
            .collect::<Vec<_>>()
    };
    assert_eq!(events().await, [EVENT_SKEWED, EVENT_BACK_ON_TIME]);

    let again = ClockCheck::default();
    clock_check::seed_from_audit(&s.pool, &again).await.unwrap();
    assert_eq!(again.status(), ClockStatus::default());
    let check_again = |skew_s| {
        set_skew(&s, &clock, t0(), skew_s);
        check_once(&s.pool, &s.supervisor, &s.client, &clock, MAX_SKEW, &again)
    };
    assert_eq!(verdict(&check_again(0).await).unwrap().0, Verdict::OnTime);
    assert_eq!(events().await, [EVENT_SKEWED, EVENT_BACK_ON_TIME]);
    assert_eq!(verdict(&check_again(90).await).unwrap().0, Verdict::Skewed);
    check_again(90).await;
    assert_eq!(
        events().await,
        [EVENT_SKEWED, EVENT_BACK_ON_TIME, EVENT_SKEWED]
    );

    // No rows at all.
    let fresh = stand(&[(PROD_FN, "prod")]).await;
    let seeded = ClockCheck::default();
    clock_check::seed_from_audit(&fresh.pool, &seeded)
        .await
        .unwrap();
    assert_eq!(seeded.status(), ClockStatus::default());
    for skew_s in [0, 90, 90] {
        set_skew(&fresh, &clock, t0(), skew_s);
        check_once(
            &fresh.pool,
            &fresh.supervisor,
            &fresh.client,
            &clock,
            MAX_SKEW,
            &seeded,
        )
        .await;
    }
    let rows: Vec<String> = clock_rows(&fresh.pool)
        .await
        .into_iter()
        .map(|r| r.0)
        .collect();
    assert_eq!(rows, [EVENT_SKEWED]);
}

/// The settings as the service runs them: a threshold out of bounds is clamped, the CLAMPED
/// threshold is the one the running check judges by, and a WARN says so — for either setting
/// clamped alone; settings in bounds, no WARN. Mutation diff gate: `clamped_max_skew_seconds`
/// → `(1, _)` (a 7 s difference judged wrong), its flag inverted, and `||` → `&&` on the two
/// flags in `spawn_if_configured` (one setting clamped alone not warned).
#[tokio::test]
async fn the_service_judges_by_the_clamped_threshold_and_warns_of_any_clamp() {
    let stub = MockServer::start().await;
    let server = ServerClock(Arc::new(Mutex::new(Utc::now())));
    Mock::given(any())
        .respond_with(server.clone())
        .mount(&stub)
        .await;
    let url = format!("command_url = \"{}/fs/cmd\"", stub.uri());

    // (the `[clock_check]` settings, how far this PC is ahead, the verdict, warned of a clamp)
    let cases = [
        // under the minimum (10 s): judged by 10 s, so 7 s is on time
        ("max_skew_seconds = 5", 7, Verdict::OnTime, true),
        // over the maximum (3600 s): judged by 3600 s, so 3700 s is wrong
        ("max_skew_seconds = 100000", 3700, Verdict::Skewed, true),
        // the interval alone out of bounds (under 300 s)
        ("interval_seconds = 1", 0, Verdict::OnTime, true),
        // in bounds: the threshold as set, no WARN
        ("max_skew_seconds = 20", 15, Verdict::OnTime, false),
        ("max_skew_seconds = 20", 25, Verdict::Skewed, false),
        ("", 0, Verdict::OnTime, false),
    ];
    for (settings, ahead_s, expected, warned) in cases {
        let dir = tempfile::tempdir().unwrap();
        let app = boot(dir.path(), &url, &format!("[clock_check]\n{settings}\n")).await;
        server.set(Utc::now() - chrono::Duration::seconds(ahead_s));
        let check = ClockCheck::default();
        let (judged, log) =
            run_the_service_loop(&app, &check, Duration::from_secs(10), |s| s.last.is_some()).await;
        assert!(judged, "{settings:?}: no check at start");
        assert_eq!(
            check.status().last.unwrap().verdict,
            expected,
            "{settings:?}, {ahead_s} s ahead"
        );
        assert_eq!(
            log.warnings(CLAMP_WARNING),
            usize::from(warned),
            "{settings:?}: {}",
            log.text()
        );
    }
}

/// An interval under the minimum (300 s) is clamped, and the CLAMPED interval is the one the
/// running loop keeps: `interval_seconds = 1` asks once at start and not again within 2.5 s.
/// Mutation diff gate: `ClockCheckCfg::clamped_interval_seconds` → `(1, _)` asked every
/// second.
#[tokio::test]
async fn the_service_checks_no_more_often_than_the_clamped_interval() {
    let stub = MockServer::start().await;
    Mock::given(any())
        .respond_with(ServerClock(Arc::new(Mutex::new(Utc::now()))))
        .mount(&stub)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let app = boot(
        dir.path(),
        &format!("command_url = \"{}/fs/cmd\"", stub.uri()),
        "[clock_check]\ninterval_seconds = 1\n",
    )
    .await;
    let check = ClockCheck::default();
    // Never "done": the loop runs the whole 2.5 s.
    let (_, log) =
        run_the_service_loop(&app, &check, Duration::from_millis(2_500), |_| false).await;
    assert_eq!(check.status().last.unwrap().verdict, Verdict::OnTime);
    assert_eq!(stub.received_requests().await.unwrap().len(), 1);
    assert_eq!(log.warnings(CLAMP_WARNING), 1, "{}", log.text());
}

/// The command client as the service builds it caps the whole exchange at
/// [`MAX_ROUND_TRIP`] (10 s), not at the client's default 30 s: a tax service that does not
/// answer gives "no verdict" after 10 s. Mutation diff gate: the `timeout` field deleted.
#[tokio::test]
async fn the_service_gives_up_on_an_answer_after_ten_seconds() {
    let stub = MockServer::start().await;
    Mock::given(any())
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string("{\"Timestamp\":\"2026-12-11T10:00:00.000+02:00\"}")
                .set_delay(Duration::from_secs(25)),
        )
        .mount(&stub)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let app = boot(
        dir.path(),
        &format!("command_url = \"{}/fs/cmd\"", stub.uri()),
        "",
    )
    .await;
    let check = ClockCheck::default();
    let started = std::time::Instant::now();
    let (failed, _) = run_the_service_loop(&app, &check, Duration::from_secs(18), |s| {
        s.consecutive_failures == 1
    })
    .await;
    let elapsed = started.elapsed();
    assert!(failed, "no 'no verdict' within 18 s (the 30 s default?)");
    assert!(elapsed >= Duration::from_secs(9), "{elapsed:?}");
    assert_eq!(check.status().last, None);
}

/// The command client as the service builds it gives up on a connection after 5 s, not the
/// client's default 10 s. A listener whose accept queue is full stands for an address that
/// does not answer: Linux drops the next connection's SYN, so the connect hangs (loopback
/// only). Mutation diff gate: the `connect_timeout` field deleted.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn the_service_gives_up_on_a_connection_after_five_seconds() {
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let listener = socket.listen(0).unwrap();
    let addr = listener.local_addr().unwrap();
    let fillers: Vec<_> = (0..3)
        .filter_map(|_| {
            std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(300)).ok()
        })
        .collect();
    assert!(!fillers.is_empty());
    let probe = std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(1_500));
    assert!(
        matches!(&probe, Err(e) if e.kind() == std::io::ErrorKind::TimedOut),
        "the stand needs a connect that hangs: {probe:?}"
    );

    let dir = tempfile::tempdir().unwrap();
    let app = boot(
        dir.path(),
        &format!("command_url = \"http://{addr}/fs/cmd\""),
        "",
    )
    .await;
    let check = ClockCheck::default();
    let started = std::time::Instant::now();
    let (failed, _) = run_the_service_loop(&app, &check, Duration::from_secs(8), |s| {
        s.consecutive_failures == 1
    })
    .await;
    let elapsed = started.elapsed();
    assert!(failed, "no 'no verdict' within 8 s (the 10 s default?)");
    assert!(elapsed >= Duration::from_secs(4), "{elapsed:?}");
    assert_eq!(check.status().last, None);
    drop((listener, fillers));
}
