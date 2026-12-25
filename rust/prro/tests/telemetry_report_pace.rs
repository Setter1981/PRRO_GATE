//! The collector asks for more frequent reports for a while (`telemetry::runner`), against a
//! local stub collector whose answer the test sets — never a real server: taken up with the next
//! answer, clamped, ended by its own seconds (monotonic clock) with nobody answering, by the
//! first answer without it, by a restart; nothing at all with consent off; and it lives with
//! the report a node-mode change brings.

use std::sync::atomic::{AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use chrono::{DateTime, Duration, Utc};
use prro::db::models::enums::FiscalMode;
use prro::db::repositories::fiscal_number_config::{self as fn_repo, NewFnConfig};
use prro::telemetry::runner::{Did, Runner};
use prro::telemetry::{consent, queue, TelemetryHandle};
use prro_telemetry_contract as c;
use sqlx::SqlitePool;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const FN: &str = "4000000001";
/// An answer without the wish: what a collector older than it sends.
const PLAIN: &str = r#"{"latest_version":null,"notice":null}"#;

fn faster(every_s: u32, for_s: u32) -> String {
    format!(
        r#"{{"latest_version":null,"notice":null,"report_faster":{{"every_s":{every_s},"for_s":{for_s}}}}}"#
    )
}

/// The stub collector: answers every request with `answer` and `status`.
#[derive(Clone)]
struct Stub {
    url: String,
    answer: Arc<Mutex<String>>,
    status: Arc<AtomicU16>,
    requests: Arc<AtomicU64>,
}

impl Stub {
    async fn new(answer: &str) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let stub = Self {
            url: format!("http://{}", listener.local_addr().unwrap()),
            answer: Arc::new(Mutex::new(answer.into())),
            status: Arc::new(AtomicU16::new(200)),
            requests: Arc::default(),
        };
        let s = stub.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let s = s.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 8192];
                    // The whole request, before the answer: the head, then its declared body.
                    let mut want = None;
                    while want.is_none_or(|w| buf.len() < w) {
                        let n = sock.read(&mut tmp).await.unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        if want.is_none() {
                            if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                let head = String::from_utf8_lossy(&buf[..i]).to_ascii_lowercase();
                                let len: usize = head
                                    .lines()
                                    .find_map(|l| l.strip_prefix("content-length:"))
                                    .map_or(0, |v| v.trim().parse().unwrap());
                                want = Some(i + 4 + len);
                            }
                        }
                    }
                    s.requests.fetch_add(1, Ordering::SeqCst);
                    let answer = s.answer.lock().unwrap().clone();
                    let resp = format!(
                        "HTTP/1.1 {} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                        s.status.load(Ordering::SeqCst),
                        answer.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        stub
    }

    fn answers(&self, answer: &str) {
        *self.answer.lock().unwrap() = answer.into();
    }

    /// The collector is down: every request fails, nothing is answered.
    fn silent(&self) {
        self.status.store(503, Ordering::SeqCst);
    }
}

/// A gateway with one register, consent at level 1, its loop's two clocks moved by hand.
struct Rig {
    _dir: tempfile::TempDir,
    main: SqlitePool,
    handle: TelemetryHandle,
    runner: Runner,
    t0: DateTime<Utc>,
    mono: Arc<AtomicU64>,
}

fn new_runner(main: &SqlitePool, handle: &TelemetryHandle, mono: &Arc<AtomicU64>) -> Runner {
    let (base, mono) = (Instant::now(), mono.clone());
    Runner::new(main.clone(), handle.clone()).with_monotonic(Arc::new(move || {
        base + std::time::Duration::from_secs(mono.load(Ordering::SeqCst))
    }))
}

impl Rig {
    /// `config` — extra lines of `[telemetry]`; the pulse is hourly unless they say otherwise,
    /// so the answers a test sees are the reports'.
    async fn new(url: &str, config: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let (db, sdb) = (dir.path().join("main.db"), dir.path().join("secure.db"));
        let main = prro::db::open_pool(&db).await.unwrap();
        prro::db::open_secure_pool(&sdb).await.unwrap();
        let config = if config.contains("pulse_seconds") {
            config.to_string()
        } else {
            format!("pulse_seconds = 3600\n{config}")
        };
        let cfg = prro::config::AppConfig::from_toml(&format!(
            "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"{}\"\n\
             secure_db_path = \"{}\"\n\n[admin_ui]\nenabled = false\nlisten = \"127.0.0.1:8081\"\n\n\
             [telemetry]\nurl = \"{url}\"\n{config}\n",
            db.display(),
            sdb.display()
        ))
        .unwrap();
        fn_repo::insert(
            &main,
            &NewFnConfig {
                fiscal_number: FN.into(),
                tax_number: "12345678".into(),
                vat_payer_inn: None,
                fiscal_mode: FiscalMode::Test,
                org_name: None,
                point_name: None,
                org_address: None,
                tsp_enabled: false,
                offline_enabled: true,
                national_check_enabled: false,
                min_offline_codes: 0,
                max_offline_codes: 0,
            },
        )
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO node_state (fiscal_number, mode, shift_state, next_lnd) \
             VALUES (?, 'ONLINE', 'CLOSED', 1)",
        )
        .bind(FN)
        .execute(&main)
        .await
        .unwrap();
        let t0 = Utc::now();
        let handle = TelemetryHandle::new(&cfg, Arc::new(tokio::sync::Notify::new()), t0);
        consent::set_level(&main, 1, true, &handle.queue_dir, "test")
            .await
            .unwrap();
        let mono = Arc::new(AtomicU64::new(0));
        let runner = new_runner(&main, &handle, &mono);
        Self {
            _dir: dir,
            main,
            handle,
            runner,
            t0,
            mono,
        }
    }

    /// One look of the loop `s` seconds after the start, by both clocks.
    async fn at(&mut self, s: u64) -> Did {
        self.mono.store(s, Ordering::SeqCst);
        self.runner
            .tick_at(self.t0 + Duration::seconds(s as i64))
            .await
            .unwrap()
    }

    /// The seconds in `(from, to]` at which a report was made, looking every 5 s as the loop does.
    async fn reports(&mut self, from: u64, to: u64) -> Vec<u64> {
        let mut made = Vec::new();
        for s in (from + 5..=to).step_by(5) {
            if self.at(s).await.queued {
                made.push(s);
            }
        }
        made
    }

    /// The pace the newest report says it was made under.
    fn said(&self) -> c::ReportPace {
        let dir = &self.handle.queue_dir;
        let json = match queue::list(dir).last() {
            Some(waiting) => std::fs::read(&waiting.path).unwrap(),
            None => queue::last_sent(dir).expect("a report was made"),
        };
        serde_json::from_slice::<c::Report>(&json)
            .unwrap()
            .pace
            .expect("a report says its pace")
    }

    async fn mode(&self, mode: &str) {
        sqlx::query("UPDATE node_state SET mode = ?")
            .bind(mode)
            .execute(&self.main)
            .await
            .unwrap();
    }
}

fn pace(every_s: u32, left_s: Option<u32>) -> c::ReportPace {
    c::ReportPace { every_s, left_s }
}

#[tokio::test]
async fn the_collectors_pace_is_taken_up_and_the_reports_say_it() {
    let s = Stub::new(PLAIN).await;
    let mut r = Rig::new(&s.url, "").await;
    assert!(r.at(0).await.queued);
    assert_eq!(r.said(), pace(900, None), "the gateway's own interval");
    assert_eq!(
        r.reports(0, 895).await,
        [0u64; 0],
        "nothing asked: the next at 900 s"
    );
    s.answers(&faster(40, 600));
    assert_eq!(
        r.reports(895, 1020).await,
        [900, 940, 980, 1020],
        "asked in the answer to the report at 900 s: every 40 s from it"
    );
    assert_eq!(
        r.said(),
        pace(40, Some(560)),
        "600 s were left at the last answer, 40 s ago"
    );
}

/// Nobody answers: the pace ends by its own seconds.
#[tokio::test]
async fn the_pace_runs_out_with_the_collector_silent() {
    let s = Stub::new(&faster(30, 120)).await;
    let mut r = Rig::new(&s.url, "").await;
    assert!(r.at(0).await.queued);
    s.silent();
    assert_eq!(
        r.reports(0, 985).await,
        [30, 60, 90],
        "120 s from the only answer, then the own interval: the next at 90 + 900 s"
    );
    assert!(r.at(990).await.queued);
}

/// The PC's clock set ten days ahead does not end the pace; its own seconds do.
#[tokio::test]
async fn the_pace_is_judged_by_the_monotonic_clock() {
    let s = Stub::new(&faster(30, 120)).await;
    let mut r = Rig::new(&s.url, "").await;
    assert!(r.at(0).await.queued);
    s.silent();
    // 119 s of real time; the wall clock ten days on: the pace still holds.
    r.mono.store(119, Ordering::SeqCst);
    let later = r.t0 + Duration::days(10);
    assert!(r.runner.tick_at(later).await.unwrap().queued);
    assert_eq!(r.said(), pace(30, Some(1)));
    r.mono.store(120, Ordering::SeqCst);
    let soon = later + Duration::seconds(30);
    assert!(
        !r.runner.tick_at(soon).await.unwrap().queued,
        "120 s of real time have passed: 30 s after a report nothing is due"
    );
}

#[tokio::test]
async fn an_answer_without_the_wish_ends_the_pace_at_once() {
    // Of a report, and of a pulse; an empty answer ends it like one without the block.
    for (config, without) in [
        ("", PLAIN),
        ("pulse_seconds = 60\n", PLAIN),
        ("", ""),
        ("pulse_seconds = 60\n", ""),
    ] {
        let s = Stub::new(&faster(30, 3600)).await;
        let mut r = Rig::new(&s.url, config).await;
        assert!(r.at(0).await.queued);
        assert_eq!(r.reports(0, 55).await, [30], "{config:?}");
        s.answers(without);
        assert_eq!(
            r.reports(55, 900).await,
            if config.is_empty() {
                vec![60] // this report's answer cancels
            } else {
                vec![] // the pulse at 60 s goes before the report: its answer cancels
            },
            "{config:?} {without:?}: cancelled by the first answer without the wish"
        );
    }
}

/// A pulse's answer carries the wish too: an hour-long interval does not delay it.
#[tokio::test]
async fn a_pulses_answer_brings_the_pace() {
    let s = Stub::new(PLAIN).await;
    let mut r = Rig::new(&s.url, "interval_seconds = 3600\npulse_seconds = 300\n").await;
    assert!(r.at(0).await.queued);
    s.answers(&faster(60, 600));
    assert_eq!(r.reports(0, 420).await, [300, 360, 420]);
}

#[tokio::test]
async fn what_is_asked_is_clamped() {
    // Faster than 30 s: 30 s.
    let s = Stub::new(&faster(1, 600)).await;
    let mut r = Rig::new(&s.url, "").await;
    assert!(r.at(0).await.queued);
    assert_eq!(r.reports(0, 65).await, [30, 60], "never faster than 30 s");
    assert_eq!(r.said().every_s, 30);

    // Longer than 24 h: 24 h.
    let s = Stub::new(&faster(3_600, 30 * 24 * 3600)).await;
    let mut r = Rig::new(&s.url, "interval_seconds = 86400\n").await;
    assert!(r.at(0).await.queued);
    s.silent();
    assert!(r.at(3_600).await.queued);
    assert_eq!(r.said(), pace(3_600, Some(23 * 3600)));
    assert!(r.at(86_399).await.queued, "the last second of the 24 h");
    assert!(
        !r.at(86_399 + 3_600).await.queued,
        "24 h is the longest one answer gives"
    );

    // No more often than configured, or for no time at all: nothing changes. (Asked for longer
    // than the interval: a pace taken up would still hold at the next report.)
    for asked in [
        faster(900, 86_400),
        faster(5_000, 86_400),
        faster(30, 0),
        faster(0, 0),
    ] {
        let s = Stub::new(&asked).await;
        let mut r = Rig::new(&s.url, "").await;
        assert!(r.at(0).await.queued);
        assert_eq!(r.reports(0, 900).await, [900], "{asked}");
        assert_eq!(r.said(), pace(900, None), "{asked}");
    }
}

/// The log lines of this test's thread.
#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Log {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Log {
    type Writer = Self;
    fn make_writer(&'a self) -> Self {
        self.clone()
    }
}

impl Log {
    /// What was said of the pace since the last look: `begun <every_s>` / `ended` / `run out`.
    fn of_the_pace(&self) -> Vec<String> {
        let text = std::mem::take(&mut *self.0.lock().unwrap());
        String::from_utf8(text)
            .unwrap()
            .lines()
            .filter_map(|l| {
                if l.contains("the collector asked for more frequent reports") {
                    let (_, every_s) = l.split_once("every_s=").expect("the line names the pace");
                    Some(format!("begun {}", every_s.trim()))
                } else if l.contains("the collector ended the faster report pace") {
                    Some("ended".into())
                } else {
                    l.contains("the faster report pace has run out")
                        .then(|| "run out".into())
                }
            })
            .collect()
    }
}

/// The log tells when the collector's pace begins, changes and ends — once each, though the
/// collector repeats its wish with every answer; a wish for no time at all is no pace.
#[tokio::test]
async fn the_log_tells_each_change_of_the_pace_once() {
    let log = Log::default();
    let _log = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_writer(log.clone())
            .with_ansi(false)
            .finish(),
    );
    let s = Stub::new(&faster(30, 3600)).await;
    let mut r = Rig::new(&s.url, "").await;
    assert!(r.at(0).await.queued);
    assert_eq!(log.of_the_pace(), ["begun 30"]);
    assert_eq!(r.reports(0, 60).await, [30, 60]);
    assert_eq!(log.of_the_pace(), [""; 0], "the same wish repeated");
    s.answers(&faster(60, 3600));
    assert!(r.at(90).await.queued);
    assert_eq!(log.of_the_pace(), ["begun 60"]);
    s.answers(PLAIN);
    assert!(r.at(150).await.queued);
    assert_eq!(log.of_the_pace(), ["ended"]);
    s.answers(&faster(30, 0));
    assert!(r.at(1050).await.queued);
    assert_eq!(r.reports(1050, 1100).await, [0u64; 0]);
    assert_eq!(log.of_the_pace(), [""; 0], "none before, none now");
}

/// Advice is kept (for the admin overview) with its version alone or its notice alone.
#[tokio::test]
async fn advice_with_only_a_version_or_only_a_notice_is_kept() {
    for (answer, version, notice) in [
        (r#"{"latest_version":"9.9.9"}"#, Some("9.9.9"), None),
        (r#"{"notice":"planned works"}"#, None, Some("planned works")),
    ] {
        let s = Stub::new(answer).await;
        let mut r = Rig::new(&s.url, "").await;
        assert!(r.at(0).await.queued);
        let kept = prro::problems::store::meta_get(&r.main, prro::telemetry::runner::META_ADVICE)
            .await
            .unwrap()
            .expect("kept");
        let kept: c::Advice = serde_json::from_str(&kept).unwrap();
        assert_eq!(
            (kept.latest_version.as_deref(), kept.notice.as_deref()),
            (version, notice)
        );
    }
}

#[tokio::test]
async fn a_restart_forgets_the_pace_until_the_next_answer() {
    let s = Stub::new(&faster(30, 86_400)).await;
    // A pulse at the start and 900 s after it.
    let mut r = Rig::new(&s.url, "pulse_seconds = 900\n").await;
    assert!(r.at(0).await.queued);
    assert!(r.at(30).await.queued);
    r.runner = new_runner(&r.main, &r.handle, &r.mono);
    s.silent();
    assert!(r.at(35).await.queued, "a start reports");
    assert_eq!(r.said(), pace(900, None));
    assert_eq!(r.reports(35, 930).await, [0u64; 0], "forgotten");
    s.status.store(200, Ordering::SeqCst);
    assert!(r.at(935).await.queued);
    assert_eq!(
        r.reports(935, 995).await,
        [965, 995],
        "the next answer (to the pulse at 935 s) gives it again"
    );
}

#[tokio::test]
async fn with_consent_off_nothing_leaves_whatever_was_asked() {
    let s = Stub::new(&faster(30, 86_400)).await;
    let mut r = Rig::new(&s.url, "").await;
    assert!(r.at(0).await.queued);
    consent::set_level(&r.main, 0, true, &r.handle.queue_dir, "test")
        .await
        .unwrap();
    let before = s.requests.load(Ordering::SeqCst);
    assert_eq!(r.reports(0, 900).await, [0u64; 0]);
    assert_eq!(s.requests.load(Ordering::SeqCst), before, "not a request");
    // Consent back on: the pace asked before is gone with it.
    s.silent();
    consent::set_level(&r.main, 1, true, &r.handle.queue_dir, "test")
        .await
        .unwrap();
    assert!(r.at(905).await.queued);
    assert_eq!(r.said(), pace(900, None));
}

/// A node-mode change under a pace shorter than the change's own gap (60 s) goes with the next
/// paced report; under a longer one it goes when the gap has passed and the pace counts from it.
/// Reports are never closer than 30 s, and the pace goes on.
#[tokio::test]
async fn a_mode_change_and_the_pace_do_not_starve_each_other() {
    let s = Stub::new(&faster(30, 3600)).await;
    let mut r = Rig::new(&s.url, "").await;
    assert!(r.at(0).await.queued);
    r.mode("OFFLINE").await;
    assert_eq!(
        r.reports(0, 60).await,
        [30, 60],
        "the change goes with the paced report at 30 s, none in between"
    );
    // A change before every look brings no report closer than the pace.
    let mut made = Vec::new();
    for (k, t) in (65..=180).step_by(5).enumerate() {
        r.mode(if k % 2 == 0 { "ONLINE" } else { "OFFLINE" }).await;
        if r.at(t).await.queued {
            made.push(t);
        }
    }
    assert_eq!(made, [90, 120, 150, 180]);

    let s = Stub::new(&faster(300, 3600)).await;
    let mut r = Rig::new(&s.url, "").await;
    assert!(r.at(0).await.queued);
    r.mode("OFFLINE").await;
    assert_eq!(
        r.reports(0, 700).await,
        [60, 360, 660],
        "the change once its gap has passed, then every 300 s from that report"
    );
}
