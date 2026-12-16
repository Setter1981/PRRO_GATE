//! The problem journal (`problems`): each source produces its problem once and counts
//! repeats; the class table; the watchdog thresholds; the "переглянуто" mark; the run marker;
//! the ledger-oracle seam; the admin page and `prro admin problems` show the same lines.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use chrono::{DateTime, TimeZone, Utc};
use prro::db::models::enums::{FiscalMode, NodeMode, Protocol, Severity, ShiftState};
use prro::db::models::ids::DriverId;
use prro::db::repositories::fiscal_number_config::{self as fn_repo, NewFnConfig};
use prro::db::repositories::{audit_log, node_state};
use prro::problems::journal::{self, Journal, Thresholds};
use prro::problems::{report, store, tally, ProblemClass};
use prro::runtime::ingress::dto::CanonicalCommand;
use prro::runtime::ingress::handler::handle_command;
use prro::runtime::ingress::seam::UnimplementedWritePath;
use prro::services::time_budget::Clock;
use sqlx::SqlitePool;
use tower::ServiceExt;

const FN: &str = "4000000001";

struct TestClock(AtomicI64);
impl Clock for TestClock {
    fn now_utc(&self) -> DateTime<Utc> {
        Utc.timestamp_opt(self.0.load(Ordering::SeqCst), 0).unwrap()
    }
}
impl TestClock {
    fn at(t: DateTime<Utc>) -> Arc<Self> {
        Arc::new(Self(AtomicI64::new(t.timestamp())))
    }
    fn advance_min(&self, m: i64) {
        self.0.fetch_add(m * 60, Ordering::SeqCst);
    }
}

struct Db {
    dir: tempfile::TempDir,
    main: SqlitePool,
    secure: SqlitePool,
}

async fn db() -> Db {
    let dir = tempfile::tempdir().unwrap();
    let main = prro::db::open_pool(&dir.path().join("main.db"))
        .await
        .unwrap();
    let secure = prro::db::open_secure_pool(&dir.path().join("secure.db"))
        .await
        .unwrap();
    fn_repo::insert(
        &main,
        &NewFnConfig {
            fiscal_number: FN.into(),
            tax_number: "12345678".into(),
            vat_payer_inn: None,
            fiscal_mode: FiscalMode::Prod,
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
    Db { dir, main, secure }
}

fn thresholds() -> Thresholds {
    Thresholds::from_cfg(&prro::config::ProblemsCfg::default())
}

fn sqlite_ts(t: DateTime<Utc>) -> String {
    t.format("%Y-%m-%d %H:%M:%S").to_string()
}

async fn rows(pool: &SqlitePool) -> Vec<store::ProblemRow> {
    store::list(pool, None).await.unwrap()
}

fn find<'a>(rows: &'a [store::ProblemRow], kind: &str) -> &'a store::ProblemRow {
    rows.iter()
        .find(|r| r.kind == kind)
        .unwrap_or_else(|| panic!("no {kind} in {rows:#?}"))
}

async fn insert_doc(pool: &SqlitePool, lnd: i64, state: &str, updated_at: &str) -> Vec<u8> {
    let id = uuid::Uuid::from_u128(0x1000 + lnd as u128);
    let mut req = *id.as_bytes();
    req[15] ^= 0xEE;
    sqlx::query(
        "INSERT INTO fiscal_documents (document_id, request_id, fiscal_number, lnd, doc_type, \
             state, backend_profile_id, transport_profile_id, fs_mode, business_ts, payload_json, \
             payload_sha256_canonical, updated_at) \
         VALUES (?, ?, ?, ?, 'SELL', ?, 'b', 't', 'ONLINE', '2026-12-09T06:15:00Z', '{}', ?, ?)",
    )
    .bind(&id.as_bytes()[..])
    .bind(&req[..])
    .bind(FN)
    .bind(lnd)
    .bind(state)
    .bind(&[0u8; 32][..])
    .bind(updated_at)
    .execute(pool)
    .await
    .expect("insert doc");
    id.as_bytes().to_vec()
}

async fn warn(pool: &SqlitePool, entity: &str, event: &str, payload: &str) {
    audit_log::append(
        pool,
        "fn",
        entity,
        event,
        Severity::Warning,
        None,
        Some(payload),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn an_audit_event_is_one_problem_and_its_repeats_count() {
    let d = db().await;
    let clock = TestClock::at(Utc::now());
    let mut j = Journal::new(d.main.clone(), thresholds(), clock.clone());
    // A code field is taken only as a token: a fiscal number in it is dropped.
    warn(
        &d.main,
        FN,
        "SOMETHING_UNHEARD_OF",
        r#"{"code":"4000000001"}"#,
    )
    .await;
    warn(
        &d.main,
        FN,
        "PC_CLOCK_SKEWED",
        r#"{"code":"SKEW","reason":"Молоко 12,50"}"#,
    )
    .await;
    // Info rows are not problems.
    audit_log::append(&d.main, "fn", FN, "ALL_FINE", Severity::Info, None, None)
        .await
        .unwrap();
    j.tick().await.unwrap();
    let r = rows(&d.main).await;
    assert_eq!(r.len(), 2, "{r:#?}");
    let unknown = find(&r, "SOMETHING_UNHEARD_OF");
    assert_eq!((unknown.count, unknown.code.as_str()), (1, ""));
    assert_eq!(
        unknown.class(),
        ProblemClass::OurDefect,
        "unknown → our defect"
    );
    assert_eq!(unknown.fiscal_number, FN);
    let clock_row = find(&r, "PC_CLOCK_SKEWED");
    assert_eq!(clock_row.class(), ProblemClass::Environment);
    assert_eq!(clock_row.code, "SKEW");

    // Nothing new → nothing counted again.
    j.tick().await.unwrap();
    assert_eq!(find(&rows(&d.main).await, "SOMETHING_UNHEARD_OF").count, 1);
    // Two repeats → counted, same row.
    warn(&d.main, FN, "SOMETHING_UNHEARD_OF", "{}").await;
    warn(&d.main, FN, "SOMETHING_UNHEARD_OF", "not json at all").await;
    j.tick().await.unwrap();
    let r = rows(&d.main).await;
    assert_eq!(r.len(), 2);
    assert_eq!(find(&r, "SOMETHING_UNHEARD_OF").count, 3);
    // No payload text in the journal.
    let dump: String = r.iter().map(|x| format!("{x:?}")).collect();
    assert!(!dump.contains("Молоко"));
}

#[tokio::test]
async fn a_tax_service_answer_is_typed_by_its_code_and_tied_to_the_document() {
    let d = db().await;
    let mut j = Journal::new(d.main.clone(), thresholds(), TestClock::at(Utc::now()));
    let doc = insert_doc(&d.main, 1, "REJECTED", "2026-12-09 06:15:00").await;
    sqlx::query(
        "INSERT INTO transport_trace (document_id, attempt_no, backend_profile_id, \
             transport_profile_id, request_envelope_sha256, completed_at, wire_call_started_at, \
             wire_call_finished_at, outcome_kind, server_status_code, error_message) \
         VALUES (?, 1, 'b', 't', ?, '2026-12-09 06:15:02', '2026-12-09 06:15:01', \
                 '2026-12-09 06:15:02', 'REJECTED', -5, 'Молоко 2,5% — сума 12,50')",
    )
    .bind(&doc[..])
    .bind(&[1u8; 32][..])
    .execute(&d.main)
    .await
    .expect("trace");
    let entity = format!("DocumentId({})", uuid::Uuid::from_slice(&doc).unwrap());
    audit_log::append(
        &d.main,
        "fiscal_document",
        &entity,
        "STAGE_SEND_REJECTED",
        Severity::Warning,
        None,
        Some(r#"{"attempt_no":1,"outcome_kind":"REJECTED"}"#),
    )
    .await
    .unwrap();
    j.tick().await.unwrap();
    let r = rows(&d.main).await;
    let p = find(&r, "STAGE_SEND_REJECTED");
    assert_eq!(p.source, "DPS");
    assert_eq!(p.code, "-5");
    assert_eq!(p.fiscal_number, FN);
    assert_eq!(p.last_document_id.as_deref(), Some(&doc[..]));
    assert_eq!(p.class(), ProblemClass::OurDefect);
}

#[tokio::test]
async fn a_refusal_answered_to_the_client_is_counted_by_its_code() {
    let d = db().await;
    let mut j = Journal::new(d.main.clone(), thresholds(), TestClock::at(Utc::now()));
    // A command for another register on this register's listener: refused before anything.
    let cmd: CanonicalCommand = serde_json::from_str(
        r#"{"schema_version":"1.0","fiscal_number":"4000000009","command_type":"X_REPORT",
            "idempotency_key":"k1","cashier_id":null,"department":null,
            "return_check_number":null,
            "payload":{"direction":"SALE","totals":{"sale_kopecks":0,"return_kopecks":0}}}"#,
    )
    .unwrap();
    let call = || async {
        handle_command(
            &cmd,
            FN,
            DriverId::new("drv-1").unwrap(),
            Protocol::Rest,
            &d.main,
            &d.secure,
            &UnimplementedWritePath,
        )
        .await
    };
    let first = call().await;
    assert!(first.http_status >= 400, "refused: {}", first.http_status);
    call().await;
    j.tick().await.unwrap();
    let r = rows(&d.main).await;
    assert_eq!(r.len(), 1, "{r:#?}");
    assert_eq!(r[0].kind, prro::problems::KIND_INGRESS_REFUSED);
    assert_eq!(r[0].source, "REFUSAL");
    assert_eq!(r[0].count, 2);
    assert_eq!(r[0].fiscal_number, FN);
    let code = r[0].code.clone();
    assert_eq!(
        r[0].class(),
        prro::problems::classify(prro::problems::Source::Refusal, "INGRESS_REFUSED", &code)
    );
    j.tick().await.unwrap();
    assert_eq!(rows(&d.main).await[0].count, 2, "no new refusal → no count");
    tally::record_refusal(FN, &code);
    tally::record_refusal(FN, "IN_PROGRESS");
    j.tick().await.unwrap();
    assert_eq!(rows(&d.main).await[0].count, 3);
}

#[tokio::test]
async fn the_watchdog_reports_once_per_onset_and_only_past_its_threshold() {
    let d = db().await;
    let start = Utc::now();
    let clock = TestClock::at(start);
    let mut j = Journal::new(d.main.clone(), thresholds(), clock.clone());
    node_state::upsert_initial(&d.main, FN, NodeMode::StopMode, ShiftState::Opened, 5)
        .await
        .unwrap();
    // A document in SENDING for 29 minutes: under the 30-minute threshold.
    insert_doc(
        &d.main,
        1,
        "SENDING",
        &sqlite_ts(start - chrono::Duration::minutes(29)),
    )
    .await;
    j.tick().await.unwrap();
    assert!(
        rows(&d.main).await.is_empty(),
        "nothing past its threshold yet"
    );

    clock.advance_min(2);
    j.tick().await.unwrap();
    let r = rows(&d.main).await;
    assert_eq!(r.len(), 1, "{r:#?}");
    let stuck = find(&r, prro::problems::KIND_DOC_STUCK);
    assert_eq!((stuck.code.as_str(), stuck.count), ("SENDING", 1));
    assert_eq!(stuck.class(), ProblemClass::OurDefect);
    assert!(stuck.last_document_id.is_some());

    // STOP_MODE seen at the first tick: 10 minutes later it is a problem, once.
    clock.advance_min(9);
    j.tick().await.unwrap();
    let r = rows(&d.main).await;
    let mode = find(&r, prro::problems::KIND_NODE_MODE_STUCK);
    assert_eq!((mode.code.as_str(), mode.count), ("STOP_MODE", 1));
    assert_eq!(mode.class(), ProblemClass::OperatorAction);
    assert_eq!(
        find(&r, prro::problems::KIND_DOC_STUCK).count,
        1,
        "still the same onset"
    );

    clock.advance_min(30);
    j.tick().await.unwrap();
    let r = rows(&d.main).await;
    assert_eq!(find(&r, prro::problems::KIND_NODE_MODE_STUCK).count, 1);
    assert_eq!(find(&r, prro::problems::KIND_DOC_STUCK).count, 1);

    // The condition clears, then comes back: a second onset.
    sqlx::query("UPDATE fiscal_documents SET state = 'ACK'")
        .execute(&d.main)
        .await
        .unwrap();
    j.tick().await.unwrap();
    sqlx::query("UPDATE fiscal_documents SET state = 'SENDING'")
        .execute(&d.main)
        .await
        .unwrap();
    j.tick().await.unwrap();
    assert_eq!(
        find(&rows(&d.main).await, prro::problems::KIND_DOC_STUCK).count,
        2
    );
}

#[tokio::test]
async fn an_unclean_stop_is_reported_at_the_next_start() {
    let d = db().await;
    let now = Utc::now();
    assert_eq!(journal::note_start(&d.main, now, "v").await.unwrap(), None);
    // The process vanished: no note_stop.
    assert_eq!(
        journal::note_start(&d.main, now, "v").await.unwrap(),
        Some(prro::problems::KIND_UNCLEAN_STOP)
    );
    journal::note_stop(&d.main, true).await.unwrap();
    assert_eq!(journal::note_start(&d.main, now, "v").await.unwrap(), None);
    journal::note_stop(&d.main, false).await.unwrap();
    assert_eq!(
        journal::note_start(&d.main, now, "v").await.unwrap(),
        Some(prro::problems::KIND_FAILED_STOP)
    );
    let r = rows(&d.main).await;
    let unclean = find(&r, prro::problems::KIND_UNCLEAN_STOP);
    assert_eq!(
        (unclean.count, unclean.class()),
        (1, ProblemClass::Environment)
    );
    assert_eq!(unclean.fiscal_number, "");
    assert_eq!(
        find(&r, prro::problems::KIND_FAILED_STOP).class(),
        ProblemClass::OurDefect
    );
}

#[tokio::test]
async fn the_ledger_oracle_plugs_into_its_seam() {
    let d = db().await;
    let clock = TestClock::at(Utc::now());
    let mut j = Journal::new(d.main.clone(), thresholds(), clock)
        .with_ledger_check(Arc::new(journal::InvariantScanCheck));
    insert_doc(&d.main, 1, "SENDING", &sqlite_ts(Utc::now())).await;
    j.tick().await.unwrap();
    let r = rows(&d.main).await;
    let p = find(&r, prro::problems::KIND_LEDGER_INVARIANT);
    assert_eq!(p.code, "STUCK_SENDING");
    assert_eq!(p.class(), ProblemClass::OurDefect);
}

#[tokio::test]
async fn acknowledged_rows_stay_and_turn_new_on_a_repeat() {
    let d = db().await;
    let mut j = Journal::new(d.main.clone(), thresholds(), TestClock::at(Utc::now()));
    warn(&d.main, FN, "SOMETHING_UNHEARD_OF", "{}").await;
    j.tick().await.unwrap();
    let id = rows(&d.main).await[0].problem_id;
    assert!(rows(&d.main).await[0].is_new());
    assert!(store::acknowledge(&d.main, id, "2026-12-11 10:00:00")
        .await
        .unwrap());
    let r = rows(&d.main).await;
    assert_eq!(r.len(), 1, "the mark deletes nothing");
    assert!(!r[0].is_new());
    warn(&d.main, FN, "SOMETHING_UNHEARD_OF", "{}").await;
    j.tick().await.unwrap();
    let r = rows(&d.main).await;
    assert!(r[0].is_new(), "a repeat after the mark is new again");
    assert_eq!(r[0].count, 2);
}

async fn admin_router(main: &SqlitePool, secure: &SqlitePool) -> axum::Router {
    let state = prro::admin_ui::AdminUiState::with_clock(
        main.clone(),
        secure.clone(),
        None,
        "127.0.0.1:18090".parse().unwrap(),
        Arc::new(prro::services::time_budget::SystemClock),
        10,
    );
    prro::admin_ui::router(state)
}

async fn body_of(r: axum::response::Response) -> String {
    let b = axum::body::to_bytes(r.into_body(), 1 << 22).await.unwrap();
    String::from_utf8(b.to_vec()).unwrap()
}

/// Sign in with the factory PIN: (session cookie, csrf token).
async fn sign_in(router: &axum::Router) -> (String, String) {
    let page = router
        .clone()
        .oneshot(
            Request::get("/login")
                .header("host", "127.0.0.1:18090")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let cookie = page
        .headers()
        .get_all("set-cookie")
        .iter()
        .map(|v| v.to_str().unwrap().to_string())
        .find(|c| c.starts_with("prro_login_csrf="))
        .unwrap();
    let token = cookie
        .trim_start_matches("prro_login_csrf=")
        .split(';')
        .next()
        .unwrap()
        .to_string();
    let r = router
        .clone()
        .oneshot(
            Request::post("/login")
                .header("host", "127.0.0.1:18090")
                .header("origin", "http://127.0.0.1:18090")
                .header("cookie", format!("prro_login_csrf={token}"))
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!("csrf={token}&pin=2101")))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::SEE_OTHER);
    let session = r
        .headers()
        .get_all("set-cookie")
        .iter()
        .map(|v| v.to_str().unwrap().split(';').next().unwrap().to_string())
        .find(|c| !c.starts_with("prro_login_csrf="))
        .unwrap();
    let home = body_of(
        router
            .clone()
            .oneshot(
                Request::get("/problemy")
                    .header("host", "127.0.0.1:18090")
                    .header("cookie", &session)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    let csrf = home
        .split("name=\"csrf\" value=\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap()
        .to_string();
    (session, csrf)
}

fn get(path: &str, cookie: &str) -> Request<Body> {
    Request::get(path)
        .header("host", "127.0.0.1:18090")
        .header("cookie", cookie)
        .body(Body::empty())
        .unwrap()
}

fn post(path: &str, cookie: &str, form: &str) -> Request<Body> {
    Request::post(path)
        .header("host", "127.0.0.1:18090")
        .header("origin", "http://127.0.0.1:18090")
        .header("cookie", cookie)
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(form.to_string()))
        .unwrap()
}

#[tokio::test]
async fn the_page_and_the_command_line_show_the_same_lines() {
    let d = db().await;
    let mut j = Journal::new(d.main.clone(), thresholds(), TestClock::at(Utc::now()));
    warn(&d.main, FN, "SOMETHING_UNHEARD_OF", "{}").await;
    warn(&d.main, FN, "PC_CLOCK_SKEWED", "{}").await;
    warn(&d.main, "", "ADMIN_UI_LOGIN_FAILED", "{}").await;
    j.tick().await.unwrap();

    let cfg = d.dir.path().join("prro.toml");
    std::fs::write(
        &cfg,
        format!(
            "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"{}\"\n\
             secure_db_path = \"{}\"\n\n[admin_ui]\nenabled = false\nlisten = \"127.0.0.1:8081\"\n",
            d.dir.path().join("main.db").display(),
            d.dir.path().join("secure.db").display()
        ),
    )
    .unwrap();
    let cli = report::run_cli(&cfg, None, None).await.unwrap();
    let lines = report::load(&d.main, None).await.unwrap();
    assert_eq!(lines.len(), 3);

    let router = admin_router(&d.main, &d.secure).await;
    let (session, csrf) = sign_in(&router).await;
    let page = body_of(
        router
            .clone()
            .oneshot(get("/problemy", &session))
            .await
            .unwrap(),
    )
    .await;
    for l in &lines {
        let escaped = prro::admin_ui::html::esc(&l.explanation);
        assert!(
            cli.contains(&l.explanation),
            "CLI lacks {:?}",
            l.explanation
        );
        assert!(page.contains(&escaped), "page lacks {:?}", l.explanation);
        assert!(cli.contains(l.class.title_uk()) && page.contains(l.class.title_uk()));
        assert!(cli.contains(&format!("#{}", l.problem_id)));
        assert!(page.contains(&format!("id=\"p{}\"", l.problem_id)));
    }
    // The class order is the same: our defects first.
    let first_class = |s: &str| {
        ProblemClass::ALL
            .iter()
            .filter_map(|c| s.find(c.title_uk()).map(|i| (i, *c)))
            .min()
            .unwrap()
            .1
    };
    assert_eq!(first_class(&cli), ProblemClass::OurDefect);
    assert_eq!(first_class(&page), ProblemClass::OurDefect);

    // The filter by register.
    let only = body_of(
        router
            .clone()
            .oneshot(get(&format!("/problemy?kasa={FN}"), &session))
            .await
            .unwrap(),
    )
    .await;
    assert!(
        !only.contains("ADMIN_UI_LOGIN_FAILED"),
        "the gateway-wide row is filtered out"
    );
    let cli_only = report::run_cli(&cfg, Some(FN.into()), None).await.unwrap();
    assert!(!cli_only.contains("ADMIN_UI_LOGIN_FAILED"));

    // Acknowledge on the page → the CLI shows it as "переглянуто".
    let id = lines[0].problem_id;
    let bad = router
        .clone()
        .oneshot(post(
            &format!("/problemy/{id}/perehlianuto"),
            &session,
            "csrf=forged",
        ))
        .await
        .unwrap();
    assert_eq!(
        bad.status(),
        StatusCode::FORBIDDEN,
        "a bad CSRF token is refused"
    );
    let no_session = router
        .clone()
        .oneshot(post(
            &format!("/problemy/{id}/perehlianuto"),
            "x=y",
            &format!("csrf={csrf}"),
        ))
        .await
        .unwrap();
    assert_eq!(
        no_session.status(),
        StatusCode::SEE_OTHER,
        "no session → sign-in"
    );
    assert!(rows(&d.main)
        .await
        .iter()
        .all(|r| r.acknowledged_at.is_none()));
    let ok = router
        .clone()
        .oneshot(post(
            &format!("/problemy/{id}/perehlianuto"),
            &session,
            &format!("csrf={csrf}"),
        ))
        .await
        .unwrap();
    assert_eq!(ok.status(), StatusCode::SEE_OTHER);
    let cli_after = report::run_cli(&cfg, None, None).await.unwrap();
    assert!(
        cli_after.contains(&format!("#{id} [переглянуто]")),
        "{cli_after}"
    );
    // The CLI's own mark.
    let other = lines[1].problem_id;
    let out = report::run_cli(&cfg, None, Some(other)).await.unwrap();
    assert!(out.contains(&format!("#{other} [переглянуто]")), "{out}");
}
