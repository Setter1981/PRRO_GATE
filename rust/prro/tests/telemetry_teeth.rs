//! Teeth for the telemetry survivors of PR #488 (part T). What leaves the machine at each
//! consent level — a problem's code is a location only for a crash or a log site and a token
//! otherwise, a case part is cut at a quarter of `max_case_bytes` on a character boundary, the
//! cases past the cap are counted, a neighbour goes only with a tax-service / ledger case, the
//! crashes after the last reported one, the log sites of the period (their text only at level
//! 2); the consent switch (off needs no address, only a lower level purges level-2 reports, the
//! CLI); when the loop reports and retries (the "soon" signal, the backoff, a level-2 report
//! never leaves below level 2, the pulse's stopped count); the readers (log sites, crash
//! records, companions, the queue, the OS figures) and the clamps.
//!
//! Temp files only; where a collector is needed, a local stub — never a real server. The log
//! tests install a process-wide subscriber: nextest runs each test in its own process.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Duration, TimeZone, Utc};
use prro::config::TelemetryCfg;
use prro::db::models::enums::FiscalMode;
use prro::db::repositories::fiscal_number_config::{self as fn_repo, NewFnConfig};
use prro::problems::store::{self, Occurrence};
use prro::problems::Source;
use prro::telemetry::build::{self, Built, Inputs};
use prro::telemetry::runner::Runner;
use prro::telemetry::{companions, consent, crash, logs, queue, rfc3339, sysinfo, TelemetryHandle};
use sqlx::SqlitePool;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const FN1: &str = "4000000001";
const FN2: &str = "4000000002";
const TS: &str = "2026-12-09 06:00:00";

fn at(h: u32, m: u32, s: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 9, h, m, s).unwrap()
}

// ── the gateway side ─────────────────────────────────────────────────────────────────────────

struct Gw {
    _dir: tempfile::TempDir,
    main: SqlitePool,
    handle: TelemetryHandle,
}

fn cfg_text(dir: &std::path::Path, db: &str, telemetry: &str) -> String {
    format!(
        "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"{}\"\n\
         secure_db_path = \"{}\"\n\n[admin_ui]\nenabled = false\nlisten = \"127.0.0.1:8081\"\n\n\
         [telemetry]\n{telemetry}\n",
        dir.join(format!("{db}.db")).display(),
        dir.join(format!("{db}-secure.db")).display()
    )
}

async fn gateway(url: Option<&str>, extra_cfg: &str, started: DateTime<Utc>) -> Gw {
    let dir = tempfile::tempdir().unwrap();
    let main = prro::db::open_pool(&dir.path().join("main.db"))
        .await
        .unwrap();
    let url_line = url.map(|u| format!("url = \"{u}\"\n")).unwrap_or_default();
    let cfg = prro::config::AppConfig::from_toml(&cfg_text(
        dir.path(),
        "main",
        &format!("{url_line}{extra_cfg}"),
    ))
    .unwrap();
    let handle = TelemetryHandle::new(&cfg, Arc::new(tokio::sync::Notify::new()), started);
    Gw {
        _dir: dir,
        main,
        handle,
    }
}

async fn register(g: &Gw, fiscal_number: &str, mode: FiscalMode) {
    fn_repo::insert(
        &g.main,
        &NewFnConfig {
            fiscal_number: fiscal_number.into(),
            tax_number: "12345678".into(),
            vat_payer_inn: None,
            fiscal_mode: mode,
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
}

/// A SELL (online) of `fiscal_number` at `lnd` in `state`, with `payload` and `updated_at`.
async fn doc(
    g: &Gw,
    fiscal_number: &str,
    lnd: i64,
    state: &str,
    payload: &str,
    updated_at: &str,
) -> Vec<u8> {
    let base: u128 = if fiscal_number == FN1 { 0x1000 } else { 0x2000 };
    let id = uuid::Uuid::from_u128(base + lnd as u128);
    let req = uuid::Uuid::from_u128(0xF000_0000 + base + lnd as u128);
    sqlx::query(
        "INSERT INTO fiscal_documents (document_id, request_id, fiscal_number, lnd, doc_type, \
             state, backend_profile_id, transport_profile_id, fs_mode, business_ts, payload_json, \
             payload_sha256_canonical, updated_at) \
         VALUES (?, ?, ?, ?, 'SELL', ?, 'b', 't', 'ONLINE', '2026-12-09T06:00:00Z', ?, ?, ?)",
    )
    .bind(&id.as_bytes()[..])
    .bind(&req.as_bytes()[..])
    .bind(fiscal_number)
    .bind(lnd)
    .bind(state)
    .bind(payload)
    .bind(&[0u8; 32][..])
    .bind(updated_at)
    .execute(&g.main)
    .await
    .unwrap();
    id.as_bytes().to_vec()
}

async fn problem(
    g: &Gw,
    source: Source,
    kind: &str,
    code: &str,
    fiscal_number: &str,
    document_id: Option<Vec<u8>>,
) {
    store::record(
        &g.main,
        &Occurrence {
            source,
            kind: kind.into(),
            code: code.into(),
            fiscal_number: fiscal_number.into(),
            count: 1,
            first_seen_at: "2026-12-09 05:00:00".into(),
            last_seen_at: "2026-12-09 05:00:00".into(),
            document_id,
        },
        "0.1.0",
    )
    .await
    .unwrap();
}

async fn build_at(g: &Gw, level: u8, now: DateTime<Utc>) -> Built {
    build::build(
        &g.main,
        Inputs {
            handle: &g.handle,
            level,
            now,
            refusals_before: &BTreeMap::new(),
            clock: None,
        },
    )
    .await
    .unwrap()
}

fn text(b: &Built) -> String {
    String::from_utf8(b.json.clone()).unwrap()
}

/// Ends the process when the guarded call has not finished in `secs` (a cut that never ends
/// must fail the test, not hang it). Dropping the guard ends the watch.
fn watchdog(secs: u64) -> std::sync::mpsc::Sender<()> {
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    std::thread::spawn(move || {
        if let Err(std::sync::mpsc::RecvTimeoutError::Timeout) =
            rx.recv_timeout(std::time::Duration::from_secs(secs))
        {
            eprintln!("watchdog: still running after {secs} s");
            std::process::abort();
        }
    });
    tx
}

// ── build: what leaves the machine ───────────────────────────────────────────────────────────

#[test]
fn a_number_token_takes_letters_digits_and_dashes_only() {
    let long_ok = "9".repeat(32);
    let too_long = "9".repeat(33);
    let cases: [(&str, Option<&str>); 9] = [
        ("4000000001", Some("4000000001")),
        (" 12-34 ", Some("12-34")),
        ("AB-12-cd", Some("AB-12-cd")),
        (long_ok.as_str(), Some(long_ok.as_str())),
        ("", None),
        ("12 34", None),
        ("Петренко", None),
        ("12,50", None),
        (too_long.as_str(), None),
    ];
    for (s, want) in cases {
        assert_eq!(build::num_token(s).as_deref(), want, "num_token({s:?})");
    }
}

#[tokio::test]
async fn a_register_line_carries_its_mode_ordinal_and_oldest_unfinished_age() {
    let g = gateway(None, "", at(0, 0, 0)).await;
    register(&g, FN1, FiscalMode::Prod).await;
    doc(&g, FN1, 1, "PREPARED", "{}", "2026-12-09 10:00:00").await;
    let b = build_at(&g, 1, at(12, 0, 0)).await;
    let r = &b.report.registers[0];
    assert_eq!(r.ordinal, 1);
    assert_eq!(r.fiscal_number, FN1);
    assert_eq!(r.mode, "production");
    assert_eq!(
        r.oldest_non_terminal_age_s,
        Some(7200),
        "a PREPARED document resting since 10:00, the report at 12:00"
    );
}

/// Was a real defect: the builder compared the stored mode with "TEST" while the column holds
/// 'test', so every test register went out as production.
#[tokio::test]
async fn a_test_register_is_reported_as_test() {
    let g = gateway(None, "", at(0, 0, 0)).await;
    register(&g, FN1, FiscalMode::Test).await;
    let b = build_at(&g, 1, at(12, 0, 0)).await;
    assert_eq!(b.report.registers[0].mode, "test");
}

#[tokio::test]
async fn a_problem_code_is_a_location_only_for_crash_and_log_and_a_token_otherwise() {
    let g = gateway(None, "", at(0, 0, 0)).await;
    register(&g, FN1, FiscalMode::Prod).await;
    register(&g, FN2, FiscalMode::Prod).await;
    problem(
        &g,
        Source::Crash,
        "PANIC",
        "src/telemetry/x.rs:42",
        "",
        None,
    )
    .await;
    problem(&g, Source::Log, "LOG_ERROR", "src/a/b.rs:7", "", None).await;
    // A fiscal number and a sum where a code should be: neither is a code token.
    problem(&g, Source::Audit, "AUDIT_FN", FN2, FN1, None).await;
    problem(&g, Source::Audit, "AUDIT_SUM", "98765400", FN1, None).await;
    problem(&g, Source::Dps, "STAGE_SEND_REJECTED", "-5", FN2, None).await;
    for level in [1, 2] {
        let b = build_at(&g, level, at(12, 0, 0)).await;
        let p = |kind: &str| {
            b.report
                .problems
                .iter()
                .find(|p| p.kind == kind)
                .unwrap_or_else(|| panic!("{kind} is in the report"))
                .clone()
        };
        assert_eq!(p("PANIC").code, "src/telemetry/x.rs:42", "level {level}");
        assert_eq!(p("LOG_ERROR").code, "src/a/b.rs:7", "level {level}");
        assert_eq!(p("AUDIT_FN").code, "", "a fiscal number is no code");
        assert_eq!(p("AUDIT_SUM").code, "", "a sum is no code");
        assert_eq!(p("STAGE_SEND_REJECTED").code, "-5");
        assert!(!text(&b).contains("98765400"), "level {level}");
        // The register by its ordinal: the first added is 1.
        assert_eq!(p("AUDIT_FN").register_ordinal, Some(1));
        assert_eq!(p("STAGE_SEND_REJECTED").register_ordinal, Some(2));
        assert_eq!(p("PANIC").register_ordinal, None);
    }
}

async fn online_sale(g: &Gw, lnd: i64, wire_from: &str, wire_to: &str) {
    let id = doc(g, FN1, lnd, "ACK", "{}", TS).await;
    sqlx::query(
        "INSERT INTO transport_trace (document_id, attempt_no, started_at, backend_profile_id, \
             transport_profile_id, request_envelope_sha256, completed_at, wire_call_started_at, \
             wire_call_finished_at, outcome_kind, server_fiscal_no) \
         VALUES (?, 1, ?, 'b', 't', ?, ?, ?, ?, 'OK', '123456')",
    )
    .bind(&id[..])
    .bind(TS)
    .bind(&[1u8; 32][..])
    .bind(wire_to)
    .bind(wire_from)
    .bind(wire_to)
    .execute(&g.main)
    .await
    .unwrap();
}

#[tokio::test]
async fn the_latency_histogram_counts_each_online_sale_once_in_its_slot() {
    let g = gateway(None, "", at(0, 0, 0)).await;
    register(&g, FN1, FiscalMode::Prod).await;
    assert_eq!(
        build_at(&g, 1, at(12, 0, 0))
            .await
            .report
            .counters
            .online_sale_latency_ms,
        None,
        "no sale, no histogram"
    );
    online_sale(&g, 1, "2026-12-09 06:00:00.000", "2026-12-09 06:00:00.100").await;
    online_sale(&g, 2, "2026-12-09 06:00:00.000", "2026-12-09 06:00:00.120").await;
    online_sale(&g, 3, "2026-12-09 06:00:00.000", "2026-12-09 06:00:00.700").await;
    online_sale(&g, 4, "2026-12-09 06:00:00.000", "2026-12-09 06:00:20.000").await;
    let h = build_at(&g, 1, at(12, 0, 0))
        .await
        .report
        .counters
        .online_sale_latency_ms
        .expect("sales in the period make a histogram");
    assert_eq!(h.upper_bounds_ms, vec![250, 500, 1000, 2000, 5000, 10_000]);
    assert_eq!(
        h.counts,
        vec![2, 0, 1, 0, 0, 0, 1],
        "100 and 120 ms ≤ 250; 700 ms ≤ 1000; 20 s above every bound"
    );
}

#[tokio::test]
async fn only_crashes_after_the_last_reported_one_go_and_fatal_means_another_process() {
    let g = gateway(None, "", at(0, 0, 0)).await;
    std::fs::create_dir_all(&g.handle.crashes_dir).unwrap();
    let me = std::process::id();
    for (name, at_s, pid) in [
        ("crash-1000-1-0.json", "2026-12-09T01:00:00Z", me),
        ("crash-2000-1-1.json", "2026-12-09T02:00:00Z", me),
        ("crash-3000-1-2.json", "2026-12-09T03:00:00Z", me),
        (
            "crash-4000-1-3.json",
            "2026-12-09T04:00:00Z",
            me.wrapping_add(1),
        ),
    ] {
        let rec = crash::CrashRecord {
            at: at_s.into(),
            version: "0.1.0".into(),
            git_sha: None,
            pid,
            thread: Some("worker".into()),
            location: Some("src/x.rs:1".into()),
            message: "PIN 4321 Петренко".into(),
            backtrace: vec![],
        };
        std::fs::write(
            g.handle.crashes_dir.join(name),
            serde_json::to_vec(&rec).unwrap(),
        )
        .unwrap();
    }
    store::meta_set(&g.main, "telemetry.crash_seen", "crash-2000-1-1.json")
        .await
        .unwrap();
    let b = build_at(&g, 1, at(12, 0, 0)).await;
    let got: Vec<(&str, bool)> = b
        .report
        .crashes
        .iter()
        .map(|c| (c.at.as_str(), c.fatal))
        .collect();
    assert_eq!(
        got,
        vec![
            ("2026-12-09T03:00:00Z", false),
            ("2026-12-09T04:00:00Z", true)
        ],
        "after crash-2000 only; a record of another process ended it"
    );
    assert_eq!(b.crash_seen.as_deref(), Some("crash-4000-1-3.json"));
    assert!(
        !text(&b).contains("Петренко"),
        "no crash message at level 1"
    );
}

#[tokio::test]
async fn starts_in_the_last_24_hours_are_counted_and_older_ones_are_not() {
    let g = gateway(None, "", at(0, 0, 0)).await;
    let now = at(12, 0, 0);
    let starts: Vec<String> = [1, 2, 23, 30]
        .iter()
        .map(|h| rfc3339(now - Duration::hours(*h)))
        .collect();
    store::meta_set(
        &g.main,
        prro::problems::journal::META_STARTS,
        &serde_json::to_string(&starts).unwrap(),
    )
    .await
    .unwrap();
    let b = build_at(&g, 1, now).await;
    assert_eq!(b.report.process.starts_last_24h, Some(3));
}

#[tokio::test]
async fn a_case_part_is_cut_at_a_quarter_of_max_case_bytes_on_a_char_boundary() {
    let _guard = watchdog(120);
    let g = gateway(None, "max_case_bytes = 8192\n", at(0, 0, 0)).await;
    register(&g, FN1, FiscalMode::Prod).await;
    // 7 bytes, then two-byte letters: byte 2048 falls inside a letter.
    let long = format!("{{\"xy\":\"{}\"}}", "Ж".repeat(3000));
    let a = doc(&g, FN1, 7, "REJECTED", &long, TS).await;
    let b = doc(&g, FN1, 9, "REJECTED", "{}", TS).await;
    problem(&g, Source::Audit, "LONG_ONE", "X", FN1, Some(a)).await;
    problem(&g, Source::Audit, "SHORT_ONE", "Y", FN1, Some(b)).await;
    let built = build_at(&g, 2, at(12, 0, 0)).await;
    let cases = built.report.cases.as_ref().expect("cases at level 2");
    let case = |lnd: i64| {
        cases
            .iter()
            .find(|c| c.document.local_number == lnd)
            .unwrap_or_else(|| panic!("the case of {lnd}"))
    };
    let cut = case(7).document.command_json.as_deref().unwrap();
    assert_eq!(
        cut.len(),
        2047,
        "8192 / 4 = 2048 bytes, back to the letter's start"
    );
    assert!(long.starts_with(cut));
    assert!(case(7).truncated);
    assert_eq!(case(9).document.command_json.as_deref(), Some("{}"));
    assert!(!case(9).truncated, "what fits is not marked truncated");
    // Level 1: no case, no content.
    let one = build_at(&g, 1, at(12, 0, 0)).await;
    assert!(one.report.cases.is_none());
    assert!(!text(&one).contains("ЖЖ"));
}

#[tokio::test]
async fn a_tax_service_case_carries_the_previous_document_and_an_audit_case_none() {
    let g = gateway(None, "", at(0, 0, 0)).await;
    register(&g, FN1, FiscalMode::Prod).await;
    let mut ids = BTreeMap::new();
    for lnd in [6, 7, 8, 16, 17] {
        let payload = format!("{{\"n\":{lnd}}}");
        ids.insert(lnd, doc(&g, FN1, lnd, "REJECTED", &payload, TS).await);
    }
    problem(
        &g,
        Source::Dps,
        "STAGE_SEND_REJECTED",
        "-5",
        FN1,
        Some(ids[&7].clone()),
    )
    .await;
    problem(
        &g,
        Source::Audit,
        "SOMETHING_ODD",
        "X",
        FN1,
        Some(ids[&17].clone()),
    )
    .await;
    let b = build_at(&g, 2, at(12, 0, 0)).await;
    let cases = b.report.cases.as_ref().unwrap();
    let neighbours = |lnd: i64| -> Vec<i64> {
        cases
            .iter()
            .find(|c| c.document.local_number == lnd)
            .unwrap_or_else(|| panic!("the case of {lnd}"))
            .neighbours
            .iter()
            .map(|d| d.local_number)
            .collect()
    };
    assert_eq!(neighbours(7), vec![6], "the document before it");
    assert_eq!(neighbours(17), Vec::<i64>::new(), "an audit case: none");
    assert_eq!(b.report.cases_dropped, 0);
}

#[tokio::test]
async fn cases_past_the_cap_are_counted_as_dropped() {
    let g = gateway(None, "max_cases_per_report = 1\n", at(0, 0, 0)).await;
    register(&g, FN1, FiscalMode::Prod).await;
    let a = doc(&g, FN1, 1, "REJECTED", "{}", TS).await;
    let b = doc(&g, FN1, 2, "REJECTED", "{}", TS).await;
    problem(&g, Source::Audit, "FIRST_ONE", "X", FN1, Some(a)).await;
    problem(&g, Source::Audit, "SECOND_ONE", "Y", FN1, Some(b)).await;
    let built = build_at(&g, 2, at(12, 0, 0)).await;
    assert_eq!(built.report.cases.as_ref().unwrap().len(), 1);
    assert_eq!(built.report.cases_dropped, 1);
}

// ── consent ──────────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn consent_off_needs_no_address_and_only_a_lower_level_purges_level_2_reports() {
    let g = gateway(None, "", at(0, 0, 0)).await;
    let q = g.handle.queue_dir.clone();
    assert_eq!(
        consent::set_level(&g.main, 0, false, &q, "t").await,
        Ok(0),
        "turning it off never needs an address"
    );
    assert_eq!(
        consent::set_level(&g.main, 1, false, &q, "t").await,
        Err(consent::ConsentError::NoAddress)
    );
    consent::set_level(&g.main, 2, true, &q, "t").await.unwrap();
    queue::push(&q, 1, 1, br#"{"consent_level": 1}"#, 200, 1 << 20).unwrap();
    queue::push(&q, 2, 2, br#"{"consent_level": 2}"#, 200, 1 << 20).unwrap();
    let held = || -> Vec<(u64, u8)> { queue::list(&q).iter().map(|x| (x.seq, x.level)).collect() };
    assert_eq!(consent::set_level(&g.main, 2, true, &q, "t").await, Ok(2));
    assert_eq!(held(), vec![(1, 1), (2, 2)], "staying at 2 keeps both");
    assert_eq!(consent::set_level(&g.main, 1, true, &q, "t").await, Ok(2));
    assert_eq!(held(), vec![(1, 1)], "down to 1: the level-2 report goes");
    assert_eq!(consent::level(&g.main).await.unwrap(), 1);
}

#[test]
fn the_level_in_words_names_each_level_apart() {
    let w = [0u8, 1, 2].map(consent::level_words);
    assert!(w[0].contains("вимкнено"), "{w:?}");
    assert!(
        w[1].contains("статистика") && !w[1].contains("розширена"),
        "{w:?}"
    );
    assert!(w[2].contains("розширена"), "{w:?}");
}

#[tokio::test]
async fn the_cli_sets_the_level_prints_the_state_and_refuses_without_an_address() {
    let dir = tempfile::tempdir().unwrap();
    let with_url = dir.path().join("with-url.toml");
    std::fs::write(
        &with_url,
        cfg_text(dir.path(), "a", "url = \"http://127.0.0.1:9\"\n"),
    )
    .unwrap();
    let out = consent::run_cli(&with_url, Some(2)).await.unwrap();
    assert!(
        out.contains("Надсилання розробнику: статистика та помилки + розширена діагностика"),
        "{out}"
    );
    let main = prro::db::open_pool(&dir.path().join("a.db")).await.unwrap();
    assert_eq!(consent::level(&main).await.unwrap(), 2, "stored");
    let (id, secret) = prro::telemetry::install_identity(&main).await.unwrap();
    assert!(
        out.contains(&format!("Ідентифікатор встановлення: {id}")),
        "{out}"
    );
    assert!(
        !out.contains(&secret),
        "the install secret is never printed"
    );
    main.close().await;

    let no_url = dir.path().join("no-url.toml");
    std::fs::write(&no_url, cfg_text(dir.path(), "b", "")).unwrap();
    let err = consent::run_cli(&no_url, Some(1)).await.unwrap_err();
    assert!(err.to_string().contains("[telemetry] url"), "{err}");
    let out = consent::run_cli(&no_url, None).await.unwrap();
    assert!(out.contains("Надсилання розробнику: вимкнено"), "{out}");
    assert!(out.contains("не вказано"), "{out}");
}

// ── the loop, against a stub collector ───────────────────────────────────────────────────────

/// (path, body) of every request the stub took.
type Requests = Arc<Mutex<Vec<(String, Vec<u8>)>>>;

#[derive(Clone)]
struct Stub {
    url: String,
    got: Requests,
    status: Arc<AtomicU16>,
    /// The body of every answer (`{}` unless a test sets it).
    answer: Arc<Mutex<Vec<u8>>>,
}

impl Stub {
    fn bodies(&self, path: &str) -> Vec<Vec<u8>> {
        self.got
            .lock()
            .unwrap()
            .iter()
            .filter(|(p, _)| p == path)
            .map(|(_, b)| b.clone())
            .collect()
    }
}

async fn stub() -> Stub {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let got = Arc::new(Mutex::new(Vec::new()));
    let status = Arc::new(AtomicU16::new(200));
    let answer = Arc::new(Mutex::new(b"{}".to_vec()));
    let (g, s, a) = (got.clone(), status.clone(), answer.clone());
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            let (g, s, a) = (g.clone(), s.clone(), a.clone());
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 8192];
                let head_end = loop {
                    let n = sock.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break i + 4;
                    }
                };
                let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
                let path = head
                    .lines()
                    .next()
                    .unwrap_or("")
                    .split(' ')
                    .nth(1)
                    .unwrap_or("")
                    .to_string();
                let len: usize = head
                    .lines()
                    .filter_map(|l| l.split_once(':'))
                    .find(|(k, _)| k.trim().eq_ignore_ascii_case("content-length"))
                    .and_then(|(_, v)| v.trim().parse().ok())
                    .unwrap_or(0);
                while buf.len() < head_end + len {
                    let n = sock.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                }
                g.lock().unwrap().push((path, buf[head_end..].to_vec()));
                let code = s.load(Ordering::SeqCst);
                let body = a.lock().unwrap().clone();
                let resp = format!(
                    "HTTP/1.1 {code} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.write_all(&body).await;
            });
        }
    });
    Stub {
        url,
        got,
        status,
        answer,
    }
}

/// With an enrollment key: such a gateway sends its queue without a first answer.
async fn looped(s: &Stub, level: u8) -> (Gw, Runner) {
    let g = gateway(Some(&s.url), "enrollment_key = \"KEY-1\"", at(0, 0, 0)).await;
    consent::set_level(&g.main, level, true, &g.handle.queue_dir, "t")
        .await
        .unwrap();
    let r = Runner::new(g.main.clone(), g.handle.clone());
    (g, r)
}

#[tokio::test]
async fn the_pulse_counts_stopped_and_blocked_registers_only() {
    let s = stub().await;
    let (g, mut r) = looped(&s, 1).await;
    for (n, mode) in ["ONLINE", "OFFLINE", "STOP_MODE", "BLOCKED"]
        .iter()
        .enumerate()
    {
        let f = format!("400000000{}", n + 1);
        register(&g, &f, FiscalMode::Prod).await;
        sqlx::query(
            "INSERT INTO node_state (fiscal_number, mode, shift_state, next_lnd) \
             VALUES (?, ?, 'CLOSED', 1)",
        )
        .bind(&f)
        .bind(mode)
        .execute(&g.main)
        .await
        .unwrap();
    }
    r.tick_at(at(0, 0, 0)).await.unwrap();
    let pulses = s.bodies("/v1/pulse");
    assert_eq!(pulses.len(), 1);
    let v: serde_json::Value = serde_json::from_slice(&pulses[0]).unwrap();
    assert_eq!(v["registers_total"], 4);
    assert_eq!(v["registers_stopped"], 2, "STOP_MODE and BLOCKED, no other");
}

#[tokio::test]
async fn report_soon_brings_the_next_report_30_seconds_on_not_before() {
    let s = stub().await;
    let (_g, mut r) = looped(&s, 1).await;
    let t0 = at(0, 0, 0);
    assert!(r.tick_at(t0).await.unwrap().queued, "the first report");
    r.report_soon(t0 + Duration::seconds(5));
    assert!(
        !r.tick_at(t0 + Duration::seconds(20)).await.unwrap().queued,
        "15 s after the signal: not yet"
    );
    assert!(
        r.tick_at(t0 + Duration::seconds(40)).await.unwrap().queued,
        "35 s after the signal: well before the 900 s interval"
    );
    assert!(
        !r.tick_at(t0 + Duration::seconds(80)).await.unwrap().queued,
        "the signal is spent"
    );
}

#[tokio::test]
async fn a_failed_delivery_waits_its_backoff_and_the_backoff_doubles() {
    let s = stub().await;
    s.status.store(503, Ordering::SeqCst);
    let (_g, mut r) = looped(&s, 1).await;
    let t0 = at(0, 0, 0);
    let tries = || s.bodies("/v1/reports").len();
    assert!(r.tick_at(t0).await.unwrap().send_failed);
    assert_eq!(tries(), 1);
    r.tick_at(t0 + Duration::seconds(10)).await.unwrap();
    assert_eq!(tries(), 1, "inside the first backoff (60 s): no attempt");
    r.tick_at(t0 + Duration::seconds(60)).await.unwrap();
    assert_eq!(tries(), 2, "60 s on: the second attempt");
    r.tick_at(t0 + Duration::seconds(150)).await.unwrap();
    assert_eq!(
        tries(),
        2,
        "the backoff doubled: the next at +120 s, not before"
    );
    r.tick_at(t0 + Duration::seconds(180)).await.unwrap();
    assert_eq!(tries(), 3);
}

#[tokio::test]
async fn a_queued_level_2_report_never_leaves_below_level_2() {
    let s = stub().await;
    let (g, mut r) = looped(&s, 1).await;
    let q = &g.handle.queue_dir;
    queue::push(
        q,
        999_999,
        2,
        br#"{"consent_level": 2, "cases": [{"command_json": "CASE-CONTENT-ZZ"}]}"#,
        200,
        1 << 22,
    )
    .unwrap();
    let did = r.tick_at(at(0, 0, 0)).await.unwrap();
    assert_eq!(did.delivered, 1, "only the level-1 report");
    let bodies = s.bodies("/v1/reports");
    assert_eq!(bodies.len(), 1);
    assert!(
        !bodies
            .iter()
            .any(|b| b.windows(15).any(|w| w == b"CASE-CONTENT-ZZ")),
        "a level-2 report never leaves at level 1"
    );
    assert!(queue::list(q).is_empty(), "and it is not kept");
}

// ── log sites ────────────────────────────────────────────────────────────────────────────────

fn install_counting_layer() {
    use tracing_subscriber::layer::SubscriberExt;
    let _ = tracing::subscriber::set_global_default(
        tracing_subscriber::registry().with(logs::ErrorCountLayer),
    );
}

fn error_with_a_field() {
    tracing::error!(pin = "PIN-1234", "visible text");
}

fn warn_with_only_a_field() {
    tracing::warn!(card = "4111-1111-1111-1111");
}

#[test]
fn a_log_site_is_named_by_level_and_location_and_keeps_only_its_message() {
    install_counting_layer();
    logs::set_keep_messages(true);
    error_with_a_field();
    let sites = logs::snapshot();
    assert_eq!(sites.len(), 1, "{sites:?}");
    let e = &sites[0];
    assert_eq!(e.level, "ERROR");
    assert!(e.location.contains("telemetry_teeth.rs:"), "{}", e.location);
    assert_eq!(e.count, 1);
    assert_eq!(
        e.last_message.as_deref(),
        Some("visible text"),
        "the message, never a field"
    );
    let e_loc = e.location.clone();

    warn_with_only_a_field();
    let sites = logs::snapshot();
    let w = sites
        .iter()
        .find(|s| s.location != e_loc)
        .expect("the warn site");
    assert_eq!(w.level, "WARN");
    assert_eq!(
        w.last_message.as_deref(),
        Some(""),
        "no message: a field's value is never taken for one"
    );

    // Level below 2: the text is dropped and not kept; the count goes on.
    logs::set_keep_messages(false);
    error_with_a_field();
    let sites = logs::snapshot();
    assert!(sites.iter().all(|s| s.last_message.is_none()), "{sites:?}");
    let e = sites.iter().find(|s| s.location == e_loc).unwrap();
    assert_eq!(e.count, 2);
}

struct LogsWhileFormatted;

impl std::fmt::Debug for LogsWhileFormatted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        tracing::error!("an event while the tally is held");
        f.write_str("formatted")
    }
}

#[test]
fn an_event_while_the_tally_is_held_is_counted_as_missed_never_waited_for() {
    install_counting_layer();
    logs::set_keep_messages(true);
    assert_eq!(logs::missed(), 0);
    tracing::error!("{:?}", LogsWhileFormatted);
    tracing::error!("{:?}", LogsWhileFormatted);
    assert_eq!(logs::missed(), 2, "each inner event found the tally busy");
}

#[tokio::test]
async fn a_log_site_active_in_the_period_is_reported_and_its_text_only_at_level_2() {
    install_counting_layer();
    logs::set_keep_messages(true);
    let g = gateway(None, "", Utc::now() - Duration::hours(1)).await;
    error_with_a_field();
    let now = Utc::now() + Duration::seconds(1);
    let ours = |b: &Built| {
        b.report
            .log_errors
            .iter()
            .find(|l| l.location.contains("telemetry_teeth.rs:"))
            .cloned()
    };
    let one = build_at(&g, 1, now).await;
    let site = ours(&one).expect("the site active in the period is reported");
    assert_eq!((site.level.as_str(), site.count), ("ERROR", 1));
    assert_eq!(site.last_message, None, "no text at level 1");
    assert!(!text(&one).contains("visible text"));
    let two = build_at(&g, 2, now).await;
    assert_eq!(
        ours(&two).unwrap().last_message.as_deref(),
        Some("visible text")
    );
    assert!(!text(&two).contains("PIN-1234"), "a field never leaves");
    // A period that starts after the site's last event: not reported.
    store::meta_set(&g.main, prro::telemetry::META_PERIOD_FROM, &rfc3339(now))
        .await
        .unwrap();
    let later = build_at(&g, 1, now + Duration::seconds(60)).await;
    assert!(ours(&later).is_none(), "{:?}", later.report.log_errors);
}

// ── identity, time, queue ────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn the_install_identity_is_random_made_once_and_kept_across_restarts() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("a.db");
    let p = prro::db::open_pool(&db).await.unwrap();
    let (id, secret) = prro::telemetry::install_identity(&p).await.unwrap();
    assert_eq!(id.len(), 32, "{id}");
    assert!(id.bytes().all(|b| b.is_ascii_hexdigit()), "{id}");
    assert_eq!(secret.len(), 64);
    assert!(!secret.contains(&id), "the id is not part of the secret");
    p.close().await;
    let p = prro::db::open_pool(&db).await.unwrap();
    assert_eq!(
        prro::telemetry::install_identity(&p).await.unwrap(),
        (id.clone(), secret),
        "kept across a restart"
    );
    let other = prro::db::open_pool(&dir.path().join("b.db")).await.unwrap();
    let (id2, _) = prro::telemetry::install_identity(&other).await.unwrap();
    assert_ne!(id2, id, "random per installation");
}

#[test]
fn rfc3339_is_utc_to_the_second() {
    assert_eq!(
        rfc3339(at(6, 15, 0) + Duration::milliseconds(789)),
        "2026-12-09T06:15:00Z"
    );
}

#[test]
fn the_queue_size_is_the_sum_of_its_reports() {
    let dir = tempfile::tempdir().unwrap();
    let q = dir.path().join("q");
    assert_eq!(queue::total_bytes(&q), 0);
    queue::push(&q, 1, 1, &[b'a'; 10], 200, 1 << 20).unwrap();
    queue::push(&q, 2, 1, &[b'b'; 25], 200, 1 << 20).unwrap();
    assert_eq!(queue::total_bytes(&q), 35);
}

// ── crash records ────────────────────────────────────────────────────────────────────────────

fn record_json(at_s: &str) -> Vec<u8> {
    serde_json::to_vec(&crash::CrashRecord {
        at: at_s.into(),
        version: "0.1.0".into(),
        git_sha: None,
        pid: 1,
        thread: None,
        location: None,
        message: "m".into(),
        backtrace: vec![],
    })
    .unwrap()
}

#[test]
fn only_crash_json_files_are_crash_records() {
    let dir = tempfile::tempdir().unwrap();
    for name in [
        "crash-1.json",
        "notes.json",
        "crash-2.json.tmp",
        "crash-3.txt",
    ] {
        std::fs::write(dir.path().join(name), record_json(name)).unwrap();
    }
    let names: Vec<String> = crash::read_records(dir.path())
        .into_iter()
        .map(|(n, _)| n)
        .collect();
    assert_eq!(names, vec!["crash-1.json".to_string()]);
}

#[test]
fn the_crash_folder_keeps_the_newest_200_records() {
    let dir = tempfile::tempdir().unwrap();
    for n in 0..201 {
        std::fs::write(
            dir.path().join(format!("crash-{n:04}.json")),
            record_json(&n.to_string()),
        )
        .unwrap();
    }
    let got = crash::read_records(dir.path());
    assert_eq!(got.len(), 200);
    assert_eq!(got[0].0, "crash-0001.json");
    assert!(
        !dir.path().join("crash-0000.json").exists(),
        "the oldest is removed"
    );
}

#[test]
fn a_panic_record_keeps_its_backtrace_lines_and_no_blank_one() {
    let dir = tempfile::tempdir().unwrap();
    let crashes = dir.path().join("crashes");
    crash::install_hook();
    crash::set_dir(crashes.clone());
    let _ = std::thread::Builder::new()
        .name("worker-9".into())
        .spawn(|| panic!("boom"))
        .unwrap()
        .join();
    let records = crash::read_records(&crashes);
    assert_eq!(records.len(), 1);
    let bt = &records[0].1.backtrace;
    assert!(!bt.is_empty(), "the backtrace is kept");
    assert!(bt.iter().all(|l| !l.is_empty()), "{bt:?}");
}

// ── companions ───────────────────────────────────────────────────────────────────────────────

#[test]
fn a_heartbeat_of_exactly_256_kib_is_read_and_a_byte_more_is_not() {
    let dir = tempfile::tempdir().unwrap();
    let hb = br#"{"schema_version":1,"component":"webcheck-mirror","version":"1.0","pid":42,
        "started_at":"2026-12-01T00:00:00Z","updated_at":"2026-12-01T00:00:00Z"}"#;
    for (name, size) in [("a", 256 * 1024), ("b", 256 * 1024 + 1)] {
        let mut body = hb.to_vec();
        body.resize(size, b' ');
        std::fs::write(dir.path().join(format!("{name}.heartbeat.json")), body).unwrap();
    }
    let seen = companions::read_all(dir.path(), at(12, 0, 0));
    assert_eq!(seen.len(), 2);
    assert!(
        matches!(&seen[0], companions::Seen::Ok { companion, .. } if companion.component == "webcheck-mirror"),
        "{:?}",
        seen[0]
    );
    assert_eq!(seen[1], companions::Seen::NoData("B".into()));
}

#[cfg(not(windows))]
#[test]
fn the_companions_folder_is_beside_the_main_database() {
    assert_eq!(
        companions::default_dir(std::path::Path::new("/srv/data/main.db")),
        std::path::PathBuf::from("/srv/data/companions")
    );
    assert_eq!(
        companions::default_dir(std::path::Path::new("main.db")),
        std::path::PathBuf::from("companions")
    );
}

// ── this PC ──────────────────────────────────────────────────────────────────────────────────

#[cfg(target_os = "linux")]
#[test]
fn process_memory_is_in_bytes() {
    let m = sysinfo::process_memory();
    let rss = m.rss.expect("VmRSS");
    let peak = m.rss_peak.expect("VmHWM");
    for (what, v) in [("rss", rss), ("peak", peak)] {
        assert!(
            v >= 1 << 20,
            "{what} = {v}: a test process holds more than 1 MiB (bytes, not kilobytes)"
        );
        assert_eq!(v % 1024, 0, "{what} = {v}: kilobytes × 1024");
        assert!(v < 1 << 40, "{what} = {v}");
    }
    assert!(peak >= rss);
}

#[cfg(target_os = "linux")]
#[test]
fn open_handles_counts_this_process_files() {
    let dir = tempfile::tempdir().unwrap();
    let files: Vec<std::fs::File> = (0..8)
        .map(|n| std::fs::File::create(dir.path().join(format!("f{n}"))).unwrap())
        .collect();
    let n = sysinfo::open_handles().expect("read on Linux");
    assert!(n >= 8 + 3, "{n}");
    drop(files);
}

#[test]
fn file_size_is_the_file_length() {
    let dir = tempfile::tempdir().unwrap();
    let f = dir.path().join("x");
    std::fs::write(&f, [0u8; 1234]).unwrap();
    assert_eq!(sysinfo::file_size(&f), Some(1234));
    assert_eq!(sysinfo::file_size(&dir.path().join("missing")), None);
}

#[test]
fn volume_reads_total_and_free_of_the_data_disk() {
    let dir = tempfile::tempdir().unwrap();
    let (total, free) = sysinfo::volume(dir.path());
    let (total, free) = (total.expect("total"), free.expect("free"));
    assert!(total >= 1 << 20, "total {total}");
    assert!((1..=total).contains(&free), "free {free} of {total}");
    let f = dir.path().join("main.db");
    std::fs::write(&f, b"x").unwrap();
    assert_eq!(
        sysinfo::volume(&f).0,
        Some(total),
        "a file: its folder's disk"
    );
}

// ── the clamps ───────────────────────────────────────────────────────────────────────────────

#[test]
fn the_interval_and_timeout_are_clamped_to_their_bounds() {
    for (set, want) in [
        (0, 300),
        (299, 300),
        (300, 300),
        (1000, 1000),
        (86_400, 86_400),
        (10_000_000, 86_400),
    ] {
        let c = TelemetryCfg {
            interval_seconds: set,
            ..TelemetryCfg::default()
        };
        assert_eq!(c.clamped_interval_seconds(), want, "interval {set}");
    }
    for (set, want) in [(0, 2), (1, 2), (2, 2), (10, 10), (30, 30), (31, 30)] {
        let c = TelemetryCfg {
            timeout_seconds: set,
            ..TelemetryCfg::default()
        };
        assert_eq!(c.clamped_timeout_seconds(), want, "timeout {set}");
    }
}

// ── second pass (PR #488 CI at 271b9db9) ─────────────────────────────────────────────────────

#[test]
fn the_crash_folder_drops_every_record_past_200_in_one_read() {
    let dir = tempfile::tempdir().unwrap();
    for n in 0..205 {
        std::fs::write(
            dir.path().join(format!("crash-{n:04}.json")),
            record_json(&n.to_string()),
        )
        .unwrap();
    }
    let got = crash::read_records(dir.path());
    assert_eq!(got.len(), 200, "the five oldest go in one read");
    assert_eq!(got[0].0, "crash-0005.json");
    assert!(!dir.path().join("crash-0004.json").exists());
    assert!(dir.path().join("crash-0005.json").exists());
}

fn queued_seqs(q: &std::path::Path) -> Vec<u64> {
    queue::list(q).iter().map(|x| x.seq).collect()
}

#[test]
fn the_queue_keeps_exactly_max_bytes_and_drops_the_oldest_past_it() {
    let dir = tempfile::tempdir().unwrap();
    let q = dir.path().join("q");
    assert_eq!(queue::push(&q, 1, 1, &[b'a'; 10], 200, 20).unwrap(), 0);
    assert_eq!(
        queue::push(&q, 2, 1, &[b'b'; 10], 200, 20).unwrap(),
        0,
        "20 bytes of 20: within the bound"
    );
    assert_eq!(queued_seqs(&q), vec![1, 2]);
    assert_eq!(
        queue::push(&q, 3, 1, &[b'c'; 10], 200, 20).unwrap(),
        1,
        "30 bytes of 20: the oldest goes"
    );
    assert_eq!(queued_seqs(&q), vec![2, 3]);
}

#[test]
fn a_single_report_over_max_bytes_is_still_kept() {
    let dir = tempfile::tempdir().unwrap();
    let q = dir.path().join("q");
    assert_eq!(queue::push(&q, 1, 1, &[b'a'; 100], 200, 10).unwrap(), 0);
    assert_eq!(
        queued_seqs(&q),
        vec![1],
        "the newest report is never dropped"
    );
}

#[test]
fn a_level_2_last_sent_copy_goes_with_level_2_and_with_consent_off() {
    let dir = tempfile::tempdir().unwrap();
    let last = dir.path().join(queue::LAST_SENT);
    // As sent (pretty JSON), compact, and with consent off.
    for (body, purged_with) in [
        (
            &b"{\n  \"consent_level\": 2,\n  \"cases\": []\n}"[..],
            Some(2),
        ),
        (&b"{\"consent_level\":2}"[..], Some(2)),
        (&b"{\n  \"consent_level\": 2\n}"[..], None),
    ] {
        std::fs::write(&last, body).unwrap();
        queue::purge(dir.path(), purged_with);
        assert!(!last.exists(), "{purged_with:?}: a level-2 copy goes");
    }
    // A level-1 copy is the operator's record of what left: it stays.
    std::fs::write(&last, b"{\n  \"consent_level\": 1\n}").unwrap();
    queue::purge(dir.path(), Some(2));
    queue::purge(dir.path(), None);
    assert!(last.exists());
}

#[tokio::test]
async fn log_message_text_is_kept_only_while_consent_is_at_level_2() {
    install_counting_layer();
    let g = gateway(None, "", at(0, 0, 0)).await;
    let mut r = Runner::new(g.main.clone(), g.handle.clone());
    for (level, kept) in [(1u8, false), (2, true), (1, false), (0, false)] {
        consent::set_level(&g.main, level, true, &g.handle.queue_dir, "t")
            .await
            .unwrap();
        r.tick_at(at(0, 0, 0)).await.unwrap();
        error_with_a_field();
        let site = logs::snapshot()
            .into_iter()
            .find(|s| s.location.contains("telemetry_teeth.rs:"))
            .expect("our site");
        assert_eq!(
            site.last_message.is_some(),
            kept,
            "level {level}: {:?}",
            site.last_message
        );
    }
}

#[tokio::test]
async fn an_answer_of_several_kilobytes_is_read_whole_and_its_advice_kept() {
    let s = stub().await;
    let notice = "н".repeat(2500);
    *s.answer.lock().unwrap() =
        format!(r#"{{"latest_version":"9.9.9","notice":"{notice}"}}"#).into_bytes();
    let (g, mut r) = looped(&s, 1).await;
    r.tick_at(at(0, 0, 0)).await.unwrap();
    let advice = store::meta_get(&g.main, prro::telemetry::runner::META_ADVICE)
        .await
        .unwrap()
        .expect("the advice of a 5 KB answer is kept");
    let v: serde_json::Value = serde_json::from_str(&advice).unwrap();
    assert_eq!(v["latest_version"], "9.9.9");
    assert_eq!(v["notice"].as_str().unwrap().chars().count(), 500);
}

#[tokio::test]
async fn advice_with_only_a_version_or_only_a_notice_is_taken() {
    use prro::telemetry::send::{post, Sent, Target};
    let s = stub().await;
    let target = Target {
        url: format!("{}/v1/pulse", s.url),
        secret: "s".into(),
        enrollment_key: None,
        timeout: std::time::Duration::from_secs(5),
        max_response_bytes: 64 * 1024,
    };
    for (answer, want) in [
        (r#"{"latest_version":"9.9.9"}"#, Some((Some("9.9.9"), None))),
        (r#"{"notice":"оновіть"}"#, Some((None, Some("оновіть")))),
        (r#"{"x":1}"#, None),
    ] {
        *s.answer.lock().unwrap() = answer.as_bytes().to_vec();
        let got = match post(&target, b"{}".to_vec(), false).await {
            Sent::Delivered(a) => a.map(|a| (a.latest_version, a.notice)),
            other => panic!("{other:?}"),
        };
        let want = want
            .map(|(v, n): (Option<&str>, Option<&str>)| (v.map(String::from), n.map(String::from)));
        assert_eq!(got, want, "{answer}");
    }
}

// ── third pass: the host line ────────────────────────────────────────────────────────────────

#[test]
fn the_host_line_names_this_machine_and_its_utc_offset_in_minutes() {
    // A fixed zone two hours east of UTC (POSIX TZ, the sign is inverted). chrono reads `TZ` on
    // Unix; this test runs in its own process (nextest), so nothing else sees the change.
    #[cfg(unix)]
    std::env::set_var("TZ", "XXX-2");
    let h = sysinfo::host(std::path::Path::new("main.db"), false);
    let minutes = h.utc_offset_minutes.expect("the offset is always read");
    assert!(
        (-12 * 60..=14 * 60).contains(&minutes),
        "{minutes}: no zone is further than -12 h / +14 h from UTC"
    );
    #[cfg(unix)]
    assert_eq!(minutes, 120, "7200 s east of UTC is 120 minutes");
}

#[test]
fn the_host_line_carries_this_os_and_no_hostname_below_level_2() {
    let h = sysinfo::host(std::path::Path::new("main.db"), false);
    assert_eq!(h.os_family, std::env::consts::OS);
    assert_eq!(h.hostname, None);
}

#[test]
fn the_host_line_carries_this_arch() {
    let h = sysinfo::host(std::path::Path::new("main.db"), false);
    assert_eq!(h.arch, std::env::consts::ARCH);
}

#[test]
fn the_host_line_carries_the_logical_cores() {
    let h = sysinfo::host(std::path::Path::new("main.db"), false);
    let cores = std::thread::available_parallelism().unwrap().get();
    assert_eq!(h.logical_cores, Some(u32::try_from(cores).unwrap()));
    assert!(h.logical_cores >= Some(1));
}

#[test]
fn the_host_line_classes_where_the_executable_lives() {
    let h = sysinfo::host(std::path::Path::new("main.db"), false);
    // The test binary runs from the cargo target folder.
    let exe = std::env::current_exe()
        .unwrap()
        .to_string_lossy()
        .to_lowercase();
    let installed =
        exe.starts_with("/opt/") || exe.starts_with("/usr/") || exe.contains("\\program files");
    assert_eq!(
        h.exe_location,
        if installed { "installed" } else { "elsewhere" },
        "{exe}"
    );
}

// ── fourth pass: the zone and locale names ───────────────────────────────────────────────────

#[test]
fn the_host_line_carries_the_time_zone_named_by_tz() {
    // Its own process (nextest): nothing else sees the change. No `/etc/timezone` names this.
    std::env::set_var("TZ", "XXX-2");
    let h = sysinfo::host(std::path::Path::new("main.db"), false);
    assert_eq!(h.time_zone.as_deref(), Some("XXX-2"));
}

#[test]
fn the_host_line_carries_the_locale_of_lc_all_before_lang() {
    std::env::set_var("LC_ALL", "uk_UA.UTF-8");
    std::env::set_var("LANG", "en_US.UTF-8");
    let h = sysinfo::host(std::path::Path::new("main.db"), false);
    assert_eq!(h.locale.as_deref(), Some("uk_UA.UTF-8"));
    std::env::remove_var("LC_ALL");
    let h = sysinfo::host(std::path::Path::new("main.db"), false);
    assert_eq!(h.locale.as_deref(), Some("en_US.UTF-8"));
}

#[test]
fn a_zone_or_locale_name_is_kept_as_given() {
    assert_eq!(
        sysinfo::short_name(Some("Europe/Kyiv".into())).as_deref(),
        Some("Europe/Kyiv")
    );
}

#[test]
fn an_empty_zone_or_locale_name_is_not_sent() {
    assert_eq!(sysinfo::short_name(Some(String::new())), None);
    assert_eq!(sysinfo::short_name(None), None);
}

#[test]
fn a_zone_or_locale_name_of_64_bytes_or_more_is_not_sent() {
    let longest = "a".repeat(63);
    assert_eq!(sysinfo::short_name(Some(longest.clone())), Some(longest));
    assert_eq!(sysinfo::short_name(Some("a".repeat(64))), None);
    assert_eq!(sysinfo::short_name(Some("a".repeat(65))), None);
}

// ── fifth pass: the WAL size, the RAM figures, the data disk, the service mark, the exe class ─

#[test]
fn the_wal_size_is_the_two_wal_files_added_and_not_the_databases() {
    // Sizes 5 and 3: added 8 — multiplied 15, subtracted 2. The databases themselves (100, 200)
    // are not counted.
    let dir = tempfile::tempdir().unwrap();
    let main = dir.path().join("main.db");
    let secure = dir.path().join("secure.db");
    assert_eq!(
        sysinfo::wal_bytes(&main, &secure),
        None,
        "no WAL file at all"
    );
    std::fs::write(&main, [0u8; 100]).unwrap();
    std::fs::write(&secure, [0u8; 200]).unwrap();
    std::fs::write(dir.path().join("secure.db-wal"), [0u8; 3]).unwrap();
    assert_eq!(
        sysinfo::wal_bytes(&main, &secure),
        Some(3),
        "only the secure database's WAL"
    );
    std::fs::write(dir.path().join("main.db-wal"), [0u8; 5]).unwrap();
    assert_eq!(sysinfo::wal_bytes(&main, &secure), Some(8), "5 + 3");
}

#[cfg(target_os = "linux")]
#[test]
fn the_ram_figures_are_the_meminfo_kilobytes_in_bytes() {
    let text = "MemTotal:       16318412 kB\n\
                MemFree:         1234567 kB\n\
                MemAvailable:   12345678 kB\n";
    assert_eq!(
        sysinfo::meminfo_bytes(text, "MemTotal:"),
        Some(16_318_412 * 1024)
    );
    assert_eq!(
        sysinfo::meminfo_bytes(text, "MemAvailable:"),
        Some(12_345_678 * 1024)
    );
    assert_eq!(sysinfo::meminfo_bytes(text, "SwapTotal:"), None);
    // And the host line reads them from this machine's `/proc/meminfo`.
    let h = sysinfo::host(std::path::Path::new("main.db"), false);
    let total = h.ram_total_bytes.expect("MemTotal");
    let available = h.ram_available_bytes.expect("MemAvailable");
    assert!(total >= 1 << 26, "{total}: more than 64 MiB of RAM");
    assert!(available <= total, "{available} of {total}");
}

#[test]
fn the_host_line_carries_the_total_and_free_of_the_data_disk() {
    let dir = tempfile::tempdir().unwrap();
    let total = sysinfo::volume(dir.path()).0.expect("total");
    let h = sysinfo::host(&dir.path().join("main.db"), false);
    assert_eq!(
        h.data_volume_total_bytes,
        Some(total),
        "the database's folder's disk"
    );
    let free = h.data_volume_free_bytes.expect("free");
    assert!((1..=total).contains(&free), "free {free} of {total}");
}

#[test]
fn the_host_line_says_windows_service_once_the_service_entry_has_marked_it() {
    // The mark is process-wide; nextest runs this test in its own process.
    let at = std::path::Path::new("main.db");
    assert_ne!(sysinfo::host(at, false).run_as, "windows_service");
    sysinfo::mark_running_as_service();
    assert_eq!(sysinfo::host(at, false).run_as, "windows_service");
}

#[test]
fn an_executable_under_opt_usr_or_program_files_is_installed_and_never_named() {
    for (exe, windows, want) in [
        ("/opt/prro/bin/prro", false, "installed"),
        ("/usr/local/bin/prro", false, "installed"),
        ("/home/user/prro/target/debug/prro", false, "elsewhere"),
        ("/optional/prro", false, "elsewhere"),
        ("C:\\Program Files\\PRRO\\prro.exe", false, "elsewhere"),
        ("C:\\PROGRAM FILES\\PRRO\\prro.exe", true, "installed"),
        ("C:\\Program Files (x86)\\PRRO\\prro.exe", true, "installed"),
        ("D:\\prro\\prro.exe", true, "elsewhere"),
        ("/usr/bin/prro", true, "elsewhere"),
    ] {
        assert_eq!(
            sysinfo::exe_class(exe, windows),
            want,
            "{exe} windows={windows}"
        );
    }
}

// ── which build this is ──────────────────────────────────────────────────────────────────────

/// The commit git names for this crate's checkout (a worktree included), 8 hex digits.
fn checkout_commit() -> Option<String> {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(env!("CARGO_MANIFEST_DIR"))
        .args(["rev-parse", "--short=8", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// `build.rs` names the build: the package version, `+`, the commit of the checkout the crate
/// was built from (`.dirty` or not); `+unknown` only where git cannot tell. The box builds
/// from git worktrees, so this runs there against a `.git` FILE.
#[test]
fn the_build_identity_is_the_package_version_and_the_checkout_commit() {
    let build = prro::telemetry::BUILD;
    let rest = build
        .strip_prefix(concat!(env!("CARGO_PKG_VERSION"), "+"))
        .unwrap_or_else(|| panic!("{build} does not start with the package version"));
    match checkout_commit() {
        Some(head) => assert!(
            rest == head || rest == format!("{head}.dirty"),
            "{build}: HEAD is {head}"
        ),
        None => assert_eq!(rest, "unknown", "{build}: no git here"),
    }
    // A changed file under `src` re-runs build.rs (it watches `src`), so such a tree is
    // always named dirty. (A tree changed only elsewhere may not be: no assertion there.)
    let src_changed = std::process::Command::new("git")
        .arg("-C")
        .arg(env!("CARGO_MANIFEST_DIR"))
        .args(["status", "--porcelain", "--untracked-files=no", "--", "src"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .is_some_and(|o| !o.stdout.is_empty());
    if src_changed {
        assert!(build.ends_with(".dirty"), "{build}: src has changes");
    }
    assert!(!prro::telemetry::TARGET.is_empty());
    assert_eq!(
        prro::telemetry::VERSION_LINE,
        format!("{build} ({})", prro::telemetry::TARGET)
    );
}

/// Every pulse (the first, an ordinary one, the stopping one) and every report carries the
/// build and the target beside the version; the version itself stays the release version.
#[tokio::test]
async fn pulses_and_reports_carry_the_build_and_the_target_and_the_version_stays_bare() {
    let bare = match option_env!("PRRO_GIT_SHA") {
        None => env!("CARGO_PKG_VERSION").to_string(),
        Some(_) => prro::problems::gateway_version(),
    };
    let s = stub().await;
    let (g, mut r) = looped(&s, 1).await;
    r.tick_at(at(0, 0, 0)).await.unwrap();
    r.tick_at(at(0, 10, 0)).await.unwrap();
    r.stopping_pulse(at(0, 11, 0)).await;
    let pulses = s.bodies("/v1/pulse");
    assert_eq!(pulses.len(), 3);
    for p in &pulses {
        let v: serde_json::Value = serde_json::from_slice(p).unwrap();
        assert_eq!(v["build"], prro::telemetry::BUILD, "{v}");
        assert_eq!(v["target"], prro::telemetry::TARGET, "{v}");
        assert_eq!(v["version"], bare.as_str(), "{v}");
    }
    let b = build_at(&g, 1, at(1, 0, 0)).await;
    assert_eq!(
        b.report.gateway.build.as_deref(),
        Some(prro::telemetry::BUILD)
    );
    assert_eq!(
        b.report.gateway.target.as_deref(),
        Some(prro::telemetry::TARGET)
    );
    assert_eq!(b.report.gateway.version, bare);
    let v: serde_json::Value = serde_json::from_slice(&b.json).unwrap();
    assert_eq!(v["gateway"]["build"], prro::telemetry::BUILD);
    assert_eq!(v["gateway"]["target"], prro::telemetry::TARGET);
}

/// A companion's `version` goes out as its heartbeat wrote it (`0.1.0+<commit>` included), cut
/// at 64 characters only; the name is not special: `maria304-tap` / `maria304-mirror` are read
/// like the WebCheck mirror, and a stale one is a problem like the mirror (only the tee is not).
#[test]
fn a_companion_version_with_a_commit_goes_out_unchanged_and_maria_names_are_ordinary() {
    let dir = tempfile::tempdir().unwrap();
    let long = format!("0.1.0+{}", "a".repeat(70));
    for (component, version, updated) in [
        ("maria304-tap", "0.1.0+16706dfe", "2026-12-09T11:59:30Z"),
        (
            "maria304-mirror",
            "0.1.0+16706dfe.dirty",
            "2026-12-09T11:00:00Z",
        ),
        ("webcheck-mirror", long.as_str(), "2026-12-09T11:00:00Z"),
        ("webcheck-tee", "0.1.0+unknown", "2026-12-09T11:00:00Z"),
    ] {
        std::fs::write(
            dir.path().join(format!("{component}.heartbeat.json")),
            format!(
                r#"{{"schema_version":1,"component":"{component}","version":"{version}","pid":7,
                    "started_at":"2026-12-09T08:00:00Z","updated_at":"{updated}"}}"#
            ),
        )
        .unwrap();
    }
    let seen: Vec<prro_telemetry_contract::Companion> =
        companions::read_all(dir.path(), at(12, 0, 0))
            .into_iter()
            .map(|s| match s {
                companions::Seen::Ok { companion, .. } => companion,
                other => panic!("{other:?}"),
            })
            .collect();
    let by = |name: &str| seen.iter().find(|c| c.component == name).unwrap().clone();
    let tap = by("maria304-tap");
    assert_eq!(tap.version.as_deref(), Some("0.1.0+16706dfe"));
    assert_eq!(tap.state, "alive");
    assert!(!companions::is_problem(&tap));
    let mirror = by("maria304-mirror");
    assert_eq!(mirror.version.as_deref(), Some("0.1.0+16706dfe.dirty"));
    assert_eq!(mirror.state, "stale");
    assert!(companions::is_problem(&mirror), "stale like the mirror");
    let wm = by("webcheck-mirror");
    assert_eq!(wm.version.as_deref(), Some(&long[..64]));
    assert!(companions::is_problem(&wm));
    assert!(!companions::is_problem(&by("webcheck-tee")), "only the tee");
}

/// A register line says whether a shift was ever opened on the register (any row of `shifts`,
/// whatever its state now): a register added and never used says `false`.
#[tokio::test]
async fn a_register_line_says_whether_a_shift_was_ever_opened() {
    let g = gateway(None, "", at(0, 0, 0)).await;
    register(&g, FN1, FiscalMode::Test).await;
    register(&g, FN2, FiscalMode::Test).await;
    let b = build_at(&g, 1, at(12, 0, 0)).await;
    assert_eq!(b.report.registers[0].shift_ever_opened, Some(false));
    assert_eq!(b.report.registers[1].shift_ever_opened, Some(false));
    sqlx::query(
        "INSERT INTO shifts (shift_id, fiscal_number, state, open_mode, opened_by_cashier_id) \
         VALUES (?, ?, 'CLOSED', 'ONLINE', 'cashier-1')",
    )
    .bind(&uuid::Uuid::from_u128(0x5_0001).as_bytes()[..])
    .bind(FN2)
    .execute(&g.main)
    .await
    .unwrap();
    let b = build_at(&g, 1, at(12, 5, 0)).await;
    assert_eq!(b.report.registers[0].fiscal_number, FN1);
    assert_eq!(b.report.registers[0].shift_ever_opened, Some(false));
    assert_eq!(b.report.registers[1].fiscal_number, FN2);
    assert_eq!(b.report.registers[1].shift_ever_opened, Some(true));
    assert!(
        text(&b).contains("\"shift_ever_opened\": true"),
        "{}",
        text(&b)
    );
}

/// A register line with a shift open carries when it was opened — the business time of the
/// shift's opening document, as UTC; a closed register carries none.
#[tokio::test]
async fn a_register_line_with_an_open_shift_says_when_it_was_opened() {
    let g = gateway(None, "", at(0, 0, 0)).await;
    register(&g, FN1, FiscalMode::Test).await;
    register(&g, FN2, FiscalMode::Test).await;
    let shift = uuid::Uuid::from_u128(0x5_0002);
    sqlx::query(
        "INSERT INTO shifts (shift_id, fiscal_number, state, open_mode, opened_by_cashier_id) \
         VALUES (?, ?, 'OPENED', 'ONLINE', 'cashier-1')",
    )
    .bind(&shift.as_bytes()[..])
    .bind(FN1)
    .execute(&g.main)
    .await
    .unwrap();
    for (f, state, current) in [(FN1, "OPENED", Some(shift)), (FN2, "CLOSED", None)] {
        sqlx::query(
            "INSERT INTO node_state (fiscal_number, mode, shift_state, current_shift_id, \
             next_lnd) VALUES (?, 'ONLINE', ?, ?, 2)",
        )
        .bind(f)
        .bind(state)
        .bind(current.map(|s| s.as_bytes().to_vec()))
        .execute(&g.main)
        .await
        .unwrap();
    }
    let open_doc = uuid::Uuid::from_u128(0x6_0001);
    sqlx::query(
        "INSERT INTO fiscal_documents (document_id, request_id, fiscal_number, shift_id, lnd, \
             doc_type, state, backend_profile_id, transport_profile_id, fs_mode, business_ts, \
             payload_json, payload_sha256_canonical) \
         VALUES (?, ?, ?, ?, 1, 'SHIFT_OPEN', 'ACK', 'b', 't', 'ONLINE', \
                 '2026-12-09T08:01:00+02:00', '{}', ?)",
    )
    .bind(&open_doc.as_bytes()[..])
    .bind(&uuid::Uuid::from_u128(0x7_0001).as_bytes()[..])
    .bind(FN1)
    .bind(&shift.as_bytes()[..])
    .bind(&[0u8; 32][..])
    .execute(&g.main)
    .await
    .unwrap();
    let b = build_at(&g, 1, at(12, 0, 0)).await;
    assert_eq!(b.report.registers[0].shift_state, "OPENED");
    assert_eq!(
        b.report.registers[0].shift_opened_at.as_deref(),
        Some("2026-12-09T06:01:00Z")
    );
    assert_eq!(
        b.report.registers[0].shift_open_s,
        Some(5 * 3600 + 59 * 60),
        "06:01 to the report at 12:00"
    );
    assert_eq!(b.report.registers[1].shift_state, "CLOSED");
    assert_eq!(b.report.registers[1].shift_opened_at, None);
    assert_eq!(b.report.registers[1].shift_open_s, None);
}

/// A register line names the business and the shop as the receipt header prints them: the
/// business's name and tax number, the shop's name and address (one line each, cut).
#[tokio::test]
async fn a_register_line_carries_the_business_and_the_shop_as_the_receipt_header_prints_them() {
    let g = gateway(None, "", at(0, 0, 0)).await;
    let long_street = format!("вул. {}", "Довга".repeat(40));
    fn_repo::insert(
        &g.main,
        &NewFnConfig {
            fiscal_number: FN1.into(),
            tax_number: "1234567890".into(),
            vat_payer_inn: None,
            fiscal_mode: FiscalMode::Test,
            org_name: Some("ФОП Петренко Петро Петрович".into()),
            point_name: Some("  Кава\n на   розі ".into()),
            org_address: Some(long_street.clone()),
            tsp_enabled: false,
            offline_enabled: true,
            national_check_enabled: false,
            min_offline_codes: 0,
            max_offline_codes: 0,
        },
    )
    .await
    .unwrap();
    register(&g, FN2, FiscalMode::Test).await;
    let b = build_at(&g, 1, at(12, 0, 0)).await;
    let r = &b.report.registers[0];
    assert_eq!(r.tax_number.as_deref(), Some("1234567890"));
    assert_eq!(r.point_name.as_deref(), Some("Кава на розі"));
    let want: String = long_street.chars().take(120).collect();
    assert_eq!(r.address.as_deref(), Some(want.as_str()));
    let other = &b.report.registers[1];
    assert_eq!(other.tax_number.as_deref(), Some("12345678"));
    assert_eq!(
        (other.point_name.as_deref(), other.address.as_deref()),
        (None, None)
    );
    assert_eq!(r.org_name.as_deref(), Some("ФОП Петренко Петро Петрович"));
    assert_eq!(other.org_name, None);
    assert_eq!(build::header_text(" \t\r\n "), None);
}

// ── the period's documents: each once, in a final state, per register ───────────────────────

/// The final states are the sinks of the document state machine, derived from its edges: every
/// other state is one the journal watches as in flight, or the offline rest.
#[test]
fn the_final_states_are_the_sinks_of_the_document_state_machine() {
    use prro::db::models::enums::DocState as S;
    let finals = build::final_states();
    assert_eq!(
        finals,
        [
            S::Ack,
            S::Rejected,
            S::Cancelled,
            S::RequiresManualReconciliation,
            S::Aborted
        ]
    );
    let mut not_final: Vec<&str> = S::ALL
        .iter()
        .filter(|s| !finals.contains(s))
        .map(|s| s.as_str())
        .collect();
    let mut in_flight_or_resting = prro::problems::journal::NON_TERMINAL_STATES.to_vec();
    in_flight_or_resting.push("OFFLINE_LOCAL_ACK");
    not_final.sort_unstable();
    in_flight_or_resting.sort_unstable();
    assert_eq!(not_final, in_flight_or_resting);
}

/// An offline receipt is counted once, as ACK, in the period it drained in — not as
/// OFFLINE_LOCAL_ACK before; a document in flight is in no period's count, only in its
/// register's current not-final figure; each count names its register.
#[tokio::test]
async fn the_period_counts_each_document_once_in_its_final_state_by_register() {
    let g = gateway(None, "", at(0, 0, 0)).await;
    register(&g, FN1, FiscalMode::Prod).await;
    register(&g, FN2, FiscalMode::Prod).await;
    doc(&g, FN1, 1, "ACK", "{}", "2026-12-09 01:00:00").await;
    doc(&g, FN1, 2, "REJECTED", "{}", "2026-12-09 01:00:00").await;
    let offline = doc(&g, FN1, 3, "OFFLINE_LOCAL_ACK", "{}", "2026-12-09 01:00:00").await;
    doc(&g, FN1, 4, "SENDING", "{}", "2026-12-09 01:00:00").await;
    doc(&g, FN2, 1, "ACK", "{}", "2026-12-09 01:30:00").await;
    doc(&g, FN2, 2, "ACK", "{}", "2026-12-08 23:00:00").await;
    let counted = |b: &Built| -> Vec<(Option<u32>, String, String, u64)> {
        b.report
            .counters
            .documents
            .iter()
            .map(|d| {
                (
                    d.register_ordinal,
                    d.doc_type.clone(),
                    d.state.clone(),
                    d.count,
                )
            })
            .collect()
    };
    let first = build_at(&g, 1, at(2, 0, 0)).await;
    let line = |o: u32, s: &str| (Some(o), "SELL".to_string(), s.to_string(), 1u64);
    assert_eq!(
        counted(&first),
        [line(1, "ACK"), line(1, "REJECTED"), line(2, "ACK")],
        "final ones only, by register; the ACK of the day before is another period's"
    );
    let not_final = |b: &Built| -> Vec<Option<u64>> {
        b.report
            .registers
            .iter()
            .map(|r| r.not_final_documents)
            .collect()
    };
    assert_eq!(
        not_final(&first),
        [Some(2), Some(0)],
        "the offline one and the one sending"
    );

    // The next period: the offline receipt has drained to ACK.
    store::meta_set(
        &g.main,
        prro::telemetry::META_PERIOD_FROM,
        &rfc3339(at(2, 0, 0)),
    )
    .await
    .unwrap();
    sqlx::query("DELETE FROM fiscal_documents WHERE document_id = ?")
        .bind(&offline)
        .execute(&g.main)
        .await
        .unwrap();
    doc(&g, FN1, 3, "ACK", "{}", "2026-12-09 03:00:00").await;
    let second = build_at(&g, 1, at(4, 0, 0)).await;
    assert_eq!(
        counted(&second),
        [line(1, "ACK")],
        "once, as ACK, when it drained"
    );
    assert_eq!(not_final(&second), [Some(1), Some(0)]);
}

fn sent_period(g: &Gw) -> (String, String) {
    let body = queue::last_sent(&g.handle.queue_dir).expect("a report was delivered");
    let r: prro_telemetry_contract::Report = serde_json::from_slice(&body).unwrap();
    (r.period.from, r.period.to)
}

/// The first report after consent is switched on starts when it was switched on (as the loop
/// saw it), not at the process's start — and, switched off and on again, not at the last
/// report of the episode before: nothing of the time it was off is booked to one day.
#[tokio::test]
async fn the_first_period_after_consent_starts_when_consent_was_switched_on() {
    let s = stub().await;
    let g = gateway(Some(&s.url), "", at(0, 0, 0)).await;
    let q = g.handle.queue_dir.clone();
    let mut r = Runner::new(g.main.clone(), g.handle.clone());
    assert!(
        !r.tick_at(at(1, 0, 0)).await.unwrap().queued,
        "consent off: nothing"
    );
    consent::set_level(&g.main, 1, true, &q, "t").await.unwrap();
    assert!(r.tick_at(at(2, 0, 0)).await.unwrap().queued);
    assert_eq!(
        sent_period(&g),
        (rfc3339(at(2, 0, 0)), rfc3339(at(2, 0, 0))),
        "from when it was seen on, not from the process's start at 00:00"
    );
    consent::set_level(&g.main, 0, true, &q, "t").await.unwrap();
    r.tick_at(at(3, 0, 0)).await.unwrap();
    consent::set_level(&g.main, 1, true, &q, "t").await.unwrap();
    assert!(r.tick_at(at(5, 0, 0)).await.unwrap().queued);
    assert_eq!(
        sent_period(&g).0,
        rfc3339(at(5, 0, 0)),
        "a new episode: not from the last report at 02:00"
    );
}

/// Consent that was on before the process started counts from the process's start; a moment
/// of switching on kept from a run before is earlier than this start, and the start wins.
#[tokio::test]
async fn consent_on_before_the_process_started_counts_from_the_start() {
    let s = stub().await;
    let (g, mut r) = looped(&s, 1).await;
    assert!(r.tick_at(at(3, 0, 0)).await.unwrap().queued);
    assert_eq!(
        sent_period(&g).0,
        rfc3339(at(0, 0, 0)),
        "the process's start"
    );

    let g = gateway(Some(&s.url), "", at(5, 0, 0)).await;
    consent::set_level(&g.main, 1, true, &g.handle.queue_dir, "t")
        .await
        .unwrap();
    store::meta_set(
        &g.main,
        prro::telemetry::META_CONSENT_ON_AT,
        &rfc3339(at(1, 0, 0)),
    )
    .await
    .unwrap();
    let mut r = Runner::new(g.main.clone(), g.handle.clone());
    assert!(r.tick_at(at(6, 0, 0)).await.unwrap().queued);
    assert_eq!(
        sent_period(&g).0,
        rfc3339(at(5, 0, 0)),
        "switched on at 01:00 in a run before, this one started at 05:00"
    );
}

/// A gateway of before forgot nothing when consent was switched off: its last period end stays
/// in a database whose consent is off. Switching consent on forgets it, so the first period is
/// not booked from that old end.
#[tokio::test]
async fn switching_consent_on_forgets_a_period_end_an_older_gateway_left() {
    let g = gateway(Some("http://127.0.0.1:9"), "", at(0, 0, 0)).await;
    let q = g.handle.queue_dir.clone();
    for (key, value) in [
        (prro::telemetry::META_PERIOD_FROM, "2026-11-01T00:00:00Z"),
        (prro::telemetry::META_CONSENT_ON_AT, "2026-11-01T00:00:00Z"),
    ] {
        store::meta_set(&g.main, key, value).await.unwrap();
    }
    assert_eq!(consent::level(&g.main).await.unwrap(), 0);
    consent::set_level(&g.main, 1, true, &q, "t").await.unwrap();
    for key in [
        prro::telemetry::META_PERIOD_FROM,
        prro::telemetry::META_CONSENT_ON_AT,
    ] {
        assert_eq!(store::meta_get(&g.main, key).await.unwrap(), None, "{key}");
    }
    // From 1 to 2 (the same episode): nothing is forgotten.
    store::meta_set(
        &g.main,
        prro::telemetry::META_PERIOD_FROM,
        "2026-12-09T01:00:00Z",
    )
    .await
    .unwrap();
    consent::set_level(&g.main, 2, true, &q, "t").await.unwrap();
    assert_eq!(
        store::meta_get(&g.main, prro::telemetry::META_PERIOD_FROM)
            .await
            .unwrap()
            .as_deref(),
        Some("2026-12-09T01:00:00Z")
    );
}

// ── the offline codes: received and spent, per register and period ──────────────────────────

/// A register's offline codes in the period: those the tax service gave that were stored, those
/// it gave again that the register already held, and those a document used — each in the period
/// it happened in, per register; a register with none has no line; an audit row that does not
/// read as JSON counts nothing and fails nothing.
#[tokio::test]
async fn the_offline_codes_received_and_spent_are_counted_per_register_and_period() {
    let g = gateway(None, "", at(0, 0, 0)).await;
    register(&g, FN1, FiscalMode::Prod).await;
    register(&g, FN2, FiscalMode::Prod).await;
    for (payload, created_at) in [
        (r#"{"inserted":2000,"deduped":0}"#, "2026-12-09 01:00:00"),
        (r#"{"inserted":0,"deduped":10}"#, "2026-12-09 01:30:00"),
        ("not json", "2026-12-09 01:40:00"),
        (r#"{"inserted":500,"deduped":7}"#, "2026-12-08 22:00:00"),
    ] {
        sqlx::query(
            "INSERT INTO audit_log (entity_type, entity_id, event_type, severity, \
             event_payload_json, created_at) \
             VALUES ('node_state', ?, 'OFFLINE_CODES_RECEIVED', 'INFO', ?, ?)",
        )
        .bind(FN1)
        .bind(payload)
        .bind(created_at)
        .execute(&g.main)
        .await
        .unwrap();
    }
    let code = |lnd: i64, consumed_at: Option<&'static str>| {
        sqlx::query(
            "INSERT INTO offline_codes (fiscal_number, code_lnd, consumed_at) VALUES (?, ?, ?)",
        )
        .bind(FN1)
        .bind(lnd)
        .bind(consumed_at)
        .execute(&g.main)
    };
    for (lnd, consumed_at) in [
        (1, Some("2026-12-08 23:00:00")),
        (2, Some("2026-12-09 01:10:00")),
        (3, Some("2026-12-09 01:20:00")),
        (4, Some("2026-12-09 01:50:00")),
        (5, None),
        (6, None),
    ] {
        code(lnd, consumed_at).await.unwrap();
    }
    let first = build_at(&g, 1, at(2, 0, 0)).await;
    assert_eq!(
        first.report.counters.offline_codes,
        [prro_telemetry_contract::OfflineCodes {
            register_ordinal: 1,
            received: 2000,
            deduped: 10,
            spent: 3,
        }],
        "the period's own, register 1 only"
    );

    store::meta_set(
        &g.main,
        prro::telemetry::META_PERIOD_FROM,
        &rfc3339(at(2, 0, 0)),
    )
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO offline_codes (fiscal_number, code_lnd, consumed_at) \
         VALUES (?, 7, '2026-12-09 03:00:00')",
    )
    .bind(FN2)
    .execute(&g.main)
    .await
    .unwrap();
    let second = build_at(&g, 1, at(4, 0, 0)).await;
    assert_eq!(
        second.report.counters.offline_codes,
        [prro_telemetry_contract::OfflineCodes {
            register_ordinal: 2,
            received: 0,
            deduped: 0,
            spent: 1,
        }]
    );
}

/// On a register holding both kinds of code rows — the tax service's and those `seed-codes` writes,
/// which no document can take — the report and the status say the same number of free codes: the
/// first kind's.
#[tokio::test]
async fn the_report_counts_the_free_codes_the_status_counts() {
    let g = gateway(None, "", at(0, 0, 0)).await;
    register(&g, FN1, FiscalMode::Prod).await;
    prro::admin::seed_offline_codes(&g.main, FN1, 1, 5, "drill")
        .await
        .expect("seed-codes");
    let codes: Vec<String> = (0..3).map(|i| format!("CODE-{i}")).collect();
    prro::admin::seed_dps_offline_codes(&g.main, FN1, &codes)
        .await
        .expect("codes");

    let clock = prro::services::time_budget::SystemClock;
    let status = prro::services::register_health::counters(&g.main, &clock, FN1)
        .await
        .unwrap();
    let report = build_at(&g, 1, at(2, 0, 0)).await.report;
    let reported = report.registers[0].free_offline_codes;

    assert_eq!((status.offline_codes_free, reported), (3, 3));
}

/// A register has its line when ANY of the three counts is not zero — each alone is enough.
/// Only codes given again (nothing stored, nothing spent) and only codes stored: both lines are
/// there. (Only codes spent is the second report of the test above.)
#[tokio::test]
async fn one_offline_code_count_alone_gives_the_register_its_line() {
    let g = gateway(None, "", at(0, 0, 0)).await;
    register(&g, FN1, FiscalMode::Prod).await;
    register(&g, FN2, FiscalMode::Prod).await;
    for (fiscal_number, payload) in [
        (FN1, r#"{"inserted":0,"deduped":4}"#),
        (FN2, r#"{"inserted":9,"deduped":0}"#),
    ] {
        sqlx::query(
            "INSERT INTO audit_log (entity_type, entity_id, event_type, severity, \
             event_payload_json, created_at) \
             VALUES ('node_state', ?, 'OFFLINE_CODES_RECEIVED', 'INFO', ?, '2026-12-09 01:00:00')",
        )
        .bind(fiscal_number)
        .bind(payload)
        .execute(&g.main)
        .await
        .unwrap();
    }
    let built = build_at(&g, 1, at(2, 0, 0)).await;
    assert_eq!(
        built.report.counters.offline_codes,
        [
            prro_telemetry_contract::OfflineCodes {
                register_ordinal: 1,
                received: 0,
                deduped: 4,
                spent: 0,
            },
            prro_telemetry_contract::OfflineCodes {
                register_ordinal: 2,
                received: 9,
                deduped: 0,
                spent: 0,
            },
        ]
    );
}

// ── a report the collector refuses does not hold up the queue ───────────────────────────────

/// The `seq` of every report the stub took, in order (a stored-gzip body carries its JSON as
/// it is).
fn sent_seqs(s: &Stub) -> Vec<u64> {
    s.bodies("/v1/reports")
        .iter()
        .map(|b| {
            let text = String::from_utf8_lossy(b);
            let at = text.find("\"seq\": ").expect("a report's seq") + 7;
            text[at..]
                .chars()
                .take_while(char::is_ascii_digit)
                .collect::<String>()
                .parse()
                .unwrap()
        })
        .collect()
}

/// A report the collector refuses for itself — a 4xx other than 408 / 429 — three times is set
/// aside (kept, never sent again) and the next report goes on; how many were set aside is in
/// the next report's own figures.
#[tokio::test]
async fn a_report_refused_three_times_is_set_aside_and_the_next_goes_on() {
    let s = stub().await;
    s.status.store(400, Ordering::SeqCst);
    let (g, mut r) = looped(&s, 1).await;
    let q = g.handle.queue_dir.clone();
    let t0 = at(0, 0, 0);
    assert!(r.tick_at(t0).await.unwrap().send_failed);
    r.tick_at(t0 + Duration::seconds(60)).await.unwrap();
    assert_eq!(sent_seqs(&s), [1, 1], "the backoff as before");
    assert_eq!(queue::list(&q).len(), 1, "twice refused: still waiting");
    let did = r.tick_at(t0 + Duration::seconds(180)).await.unwrap();
    assert_eq!(did.set_aside, 1, "the third refusal sets it aside");
    assert!(queue::list(&q).is_empty());
    let aside: Vec<u64> = queue::refused(&q).iter().map(|x| x.seq).collect();
    assert_eq!(aside, [1], "kept beside the queue");

    s.status.store(200, Ordering::SeqCst);
    let did = r.tick_at(t0 + Duration::seconds(900)).await.unwrap();
    assert_eq!(did.delivered, 1);
    assert_eq!(
        sent_seqs(&s),
        [1, 1, 1, 2],
        "the next went on; the one set aside never again"
    );
    let last: prro_telemetry_contract::Report =
        serde_json::from_slice(&queue::last_sent(&q).unwrap()).unwrap();
    assert_eq!(last.process.telemetry_set_aside, 1);
}

/// A 5xx, 408 and 429 say the collector is unwell or busy, not that the report is wrong: the
/// report waits at the head as before, however often.
#[tokio::test]
async fn a_report_answered_5xx_408_or_429_keeps_waiting_at_the_head() {
    for status in [500u16, 503, 408, 429] {
        let s = stub().await;
        s.status.store(status, Ordering::SeqCst);
        let (g, mut r) = looped(&s, 1).await;
        let t0 = at(0, 0, 0);
        for secs in [0, 60, 180, 420] {
            let did = r.tick_at(t0 + Duration::seconds(secs)).await.unwrap();
            assert_eq!(did.set_aside, 0, "{status}");
        }
        assert_eq!(sent_seqs(&s), [1, 1, 1, 1], "{status}");
        assert_eq!(queue::list(&g.handle.queue_dir).len(), 1, "{status}");
        assert!(queue::refused(&g.handle.queue_dir).is_empty(), "{status}");
    }
    for (status, refuses) in [
        (400, true),
        (401, true),
        (404, true),
        (413, true),
        (499, true),
    ] {
        assert_eq!(prro::telemetry::runner::refuses_the_report(status), refuses);
    }
    for status in [200, 301, 399, 408, 429, 500, 503] {
        assert!(
            !prro::telemetry::runner::refuses_the_report(status),
            "{status}"
        );
    }
}

/// The refusals are counted for the report at the head, not carried to the next one: a report
/// refused twice that leaves the queue without being delivered or set aside (consent went down
/// to 1 and it was a level-2 report) leaves its count with it — the next report, refused once,
/// waits as any report refused once.
#[tokio::test]
async fn a_refusal_count_stays_with_its_report_and_the_next_head_starts_from_one() {
    let s = stub().await;
    s.status.store(400, Ordering::SeqCst);
    let (g, mut r) = looped(&s, 2).await;
    let q = g.handle.queue_dir.clone();
    let t0 = at(0, 0, 0);
    r.tick_at(t0).await.unwrap();
    r.tick_at(t0 + Duration::seconds(60)).await.unwrap();
    assert_eq!(sent_seqs(&s), [1, 1], "report 1 refused twice");
    consent::set_level(&g.main, 1, true, &q, "t").await.unwrap();
    assert!(
        queue::list(&q).is_empty(),
        "the level-2 report left the queue"
    );

    let did = r.tick_at(t0 + Duration::seconds(900)).await.unwrap();
    assert_eq!(sent_seqs(&s), [1, 1, 2], "report 2 refused once");
    assert_eq!(
        did.set_aside, 0,
        "report 2 is not set aside at its first refusal"
    );
    let queued: Vec<u64> = queue::list(&q).iter().map(|x| x.seq).collect();
    assert_eq!(queued, [2], "still waiting");
    assert!(queue::refused(&q).is_empty());
    assert_eq!(
        store::meta_get(&g.main, prro::telemetry::META_SET_ASIDE)
            .await
            .unwrap(),
        None
    );
}

/// After a refusal the next attempt waits its backoff — 60 s after the first, 120 s after the
/// second — and only the third refusal sets the report aside.
#[tokio::test]
async fn a_refused_report_waits_its_backoff_and_the_backoff_doubles() {
    let s = stub().await;
    s.status.store(400, Ordering::SeqCst);
    let (_g, mut r) = looped(&s, 1).await;
    let t0 = at(0, 0, 0);
    let tries = || s.bodies("/v1/reports").len();
    assert!(r.tick_at(t0).await.unwrap().send_failed);
    assert_eq!(tries(), 1);
    let did = r.tick_at(t0 + Duration::seconds(5)).await.unwrap();
    assert_eq!(tries(), 1, "5 s after the first refusal: no attempt");
    assert!(!did.send_failed);
    assert!(
        r.tick_at(t0 + Duration::seconds(60))
            .await
            .unwrap()
            .send_failed
    );
    assert_eq!(tries(), 2, "60 s on: the second attempt");
    let did = r.tick_at(t0 + Duration::seconds(121)).await.unwrap();
    assert_eq!(
        (tries(), did.set_aside),
        (2, 0),
        "61 s after the second refusal: no attempt — the backoff doubled to 120 s"
    );
    let did = r.tick_at(t0 + Duration::seconds(180)).await.unwrap();
    assert_eq!(
        (tries(), did.set_aside),
        (3, 1),
        "120 s after the second: the third attempt, refused, sets it aside"
    );
}

/// The reports set aside: the newest 20 kept; gone with the queue when consent is switched off,
/// the level-2 ones gone when it goes below 2.
#[test]
fn the_reports_set_aside_keep_the_newest_20_and_go_with_the_consent() {
    let dir = tempfile::tempdir().unwrap();
    let q = dir.path();
    for seq in 1..=23u64 {
        let level = if seq == 23 { 2 } else { 1 };
        queue::push(q, seq, level, b"{}", 200, 1 << 20).unwrap();
        let item = queue::list(q).pop().unwrap();
        queue::set_aside(q, &item).unwrap();
    }
    let aside = || -> Vec<u64> { queue::refused(q).iter().map(|x| x.seq).collect() };
    assert_eq!(aside(), (4..=23).collect::<Vec<_>>(), "the newest 20");
    assert_eq!(queue::total_bytes(q), 0, "no longer queued");
    queue::purge(q, Some(2));
    assert_eq!(
        aside(),
        (4..=22).collect::<Vec<_>>(),
        "below level 2: the level-2 one goes"
    );
    queue::purge(q, None);
    assert!(aside().is_empty(), "consent off: all go");
}

// ── a companion's counters_since: forwarded as written ───────────────────────────────────────

/// `counters_since` is a general field of any heartbeat: forwarded as written (cut at 32
/// characters) whatever the component, read by no rule of the gateway; absent stays absent.
#[test]
fn a_heartbeats_counters_since_is_forwarded_as_written_for_any_companion() {
    let dir = tempfile::tempdir().unwrap();
    let long = "x".repeat(40);
    for (component, since) in [
        ("some-mirror", Some("install")),
        ("another-companion", Some("since-the-big-bang")),
        ("third-companion", Some(long.as_str())),
        ("old-companion", None),
    ] {
        let field = since
            .map(|s| format!(",\"counters_since\":\"{s}\""))
            .unwrap_or_default();
        std::fs::write(
            dir.path().join(format!("{component}.heartbeat.json")),
            format!(
                r#"{{"schema_version":1,"component":"{component}","version":"1","pid":7,
                    "started_at":"2026-12-09T08:00:00Z","updated_at":"2026-12-09T11:59:30Z",
                    "counters":{{"match":3}}{field}}}"#
            ),
        )
        .unwrap();
    }
    let seen: BTreeMap<String, Option<String>> = companions::read_all(dir.path(), at(12, 0, 0))
        .into_iter()
        .map(|s| match s {
            companions::Seen::Ok { companion, .. } => {
                (companion.component, companion.counters_since)
            }
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(seen["some-mirror"].as_deref(), Some("install"));
    assert_eq!(
        seen["another-companion"].as_deref(),
        Some("since-the-big-bang")
    );
    assert_eq!(seen["third-companion"].as_deref(), Some(&long[..32]));
    assert_eq!(seen["old-companion"], None);
}
