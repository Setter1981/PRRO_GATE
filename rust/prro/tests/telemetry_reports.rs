//! Telemetry (`telemetry`) against a local stub collector — never a real server: off by
//! default (no request, ever); level 1 carries numbers, never content or cashier data; level 2
//! adds the problem documents in full, never a key, a key password or the install secret;
//! level 2 needs level 1; the queue survives an outage and a restart and is bounded; consent
//! off purges it; "Що надсилається" shows the exact bytes sent; the switch keeps the page's
//! guards; the pulse goes at its period, never with consent off, never queued; a panic and a
//! stale companion reach the journal and the report.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use chrono::{DateTime, Duration, Utc};
use prro::db::models::enums::{FiscalMode, Severity};
use prro::db::repositories::audit_log;
use prro::db::repositories::fiscal_number_config::{self as fn_repo, NewFnConfig};
use prro::db::repositories::operators::{self, NewOperator};
use prro::problems::journal::{Extra, Journal, Thresholds};
use prro::telemetry::runner::Runner;
use prro::telemetry::{consent, queue, TelemetryHandle};
use sqlx::SqlitePool;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tower::ServiceExt;

const FN: &str = "4000000001";
const GOODS: &str = "Молоко Галичина 2,5%";
const SUM_KOP: i64 = 987_654;
const CASHIER_NAME: &str = "Петренко Іван Степанович";
const CASHIER_TIN: &str = "3012345678";
const KEY_PASS: &str = "KEYPASS-SECRET-77";
const KEY_PATH: &str = "/srv/keys/SECRET-KEY-PATH-7731.jks";

// ── the stub collector ───────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
struct Got {
    path: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

#[derive(Clone)]
struct Stub {
    url: String,
    got: Arc<Mutex<Vec<Got>>>,
    status: Arc<AtomicU16>,
}

async fn stub() -> Stub {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let got = Arc::new(Mutex::new(Vec::new()));
    let status = Arc::new(AtomicU16::new(200));
    let (g, s) = (got.clone(), status.clone());
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            let (g, s) = (g.clone(), s.clone());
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
                let mut lines = head.lines();
                let path = lines
                    .next()
                    .unwrap_or("")
                    .split(' ')
                    .nth(1)
                    .unwrap_or("")
                    .to_string();
                let headers: HashMap<String, String> = lines
                    .filter_map(|l| l.split_once(':'))
                    .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
                    .collect();
                let len: usize = headers
                    .get("content-length")
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0);
                while buf.len() < head_end + len {
                    let n = sock.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                }
                let body = buf[head_end..].to_vec();
                g.lock().unwrap().push(Got {
                    path,
                    headers,
                    body,
                });
                let code = s.load(Ordering::SeqCst);
                let answer = br#"{"latest_version":"9.9.9","notice":null,"x":1}"#;
                let resp = format!(
                    "HTTP/1.1 {code} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    answer.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.write_all(answer).await;
            });
        }
    });
    Stub { url, got, status }
}

impl Stub {
    fn take(&self, path: &str) -> Vec<Got> {
        self.got
            .lock()
            .unwrap()
            .iter()
            .filter(|g| g.path == path)
            .cloned()
            .collect()
    }
    fn count(&self) -> usize {
        self.got.lock().unwrap().len()
    }
}

/// Decode the gateway's gzip (stored deflate blocks only).
fn gunzip_stored(data: &[u8]) -> Vec<u8> {
    assert_eq!(&data[..2], &[0x1f, 0x8b], "a gzip stream");
    let mut i = 10;
    let mut out = Vec::new();
    loop {
        let header = data[i];
        assert_eq!(header & 0b110, 0, "stored block");
        let len = u16::from_le_bytes([data[i + 1], data[i + 2]]) as usize;
        out.extend_from_slice(&data[i + 5..i + 5 + len]);
        i += 5 + len;
        if header & 1 == 1 {
            break;
        }
    }
    out
}

// ── the gateway side ─────────────────────────────────────────────────────────────────────────

struct Gw {
    dir: tempfile::TempDir,
    main: SqlitePool,
    secure: SqlitePool,
    cfg: prro::config::AppConfig,
    handle: TelemetryHandle,
    started: DateTime<Utc>,
}

async fn gateway(url: &str, extra_cfg: &str) -> Gw {
    gateway_keyed(
        url,
        &format!("enrollment_key = \"ENROLL-KEY-5\"\n{extra_cfg}"),
    )
    .await
}

/// `extra_cfg`: the enrollment key too, if any.
async fn gateway_keyed(url: &str, extra_cfg: &str) -> Gw {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("main.db");
    let sdb = dir.path().join("secure.db");
    let main = prro::db::open_pool(&db).await.unwrap();
    let secure = prro::db::open_secure_pool(&sdb).await.unwrap();
    let cfg = prro::config::AppConfig::from_toml(&format!(
        "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"{}\"\n\
         secure_db_path = \"{}\"\n\n[admin_ui]\nenabled = false\nlisten = \"127.0.0.1:8081\"\n\n\
         [telemetry]\nurl = \"{url}\"\n{extra_cfg}\n",
        db.display(),
        sdb.display()
    ))
    .unwrap();
    let started = Utc::now();
    let handle = TelemetryHandle::new(&cfg, Arc::new(tokio::sync::Notify::new()), started);
    Gw {
        dir,
        main,
        secure,
        cfg,
        handle,
        started,
    }
}

/// A register, its cashier (a key password, a key path, a key file beside), a SELL the tax
/// service rejected (goods, a sum, the cashier in its command and XML) and its journal row.
async fn seed(g: &Gw) -> Vec<u8> {
    fn_repo::insert(
        &g.main,
        &NewFnConfig {
            fiscal_number: FN.into(),
            tax_number: "12345678".into(),
            vat_payer_inn: None,
            fiscal_mode: FiscalMode::Prod,
            org_name: Some("ТОВ Ромашка".into()),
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
    operators::insert(
        &g.secure,
        &NewOperator {
            operator_id: CASHIER_TIN.into(),
            fiscal_number: FN.into(),
            name: CASHIER_NAME.into(),
            key_path: KEY_PATH.into(),
            key_pass_enc: KEY_PASS.as_bytes().to_vec(),
        },
    )
    .await
    .unwrap();
    std::fs::create_dir_all(g.dir.path().join("keys")).unwrap();
    std::fs::write(g.dir.path().join("keys/key.jks"), b"PRIVATE-KEY-BYTES-QQ").unwrap();
    let id = uuid::Uuid::from_u128(0xABCD);
    let mut req = *id.as_bytes();
    req[15] ^= 0xEE;
    let payload = format!(
        r#"{{"goods":[{{"name":"{GOODS}","price_kop":{SUM_KOP}}}],"cashier":"{CASHIER_NAME}","cashier_tin":"{CASHIER_TIN}"}}"#
    );
    sqlx::query(
        "INSERT INTO fiscal_documents (document_id, request_id, fiscal_number, lnd, doc_type, \
             state, backend_profile_id, transport_profile_id, fs_mode, business_ts, payload_json, \
             payload_sha256_canonical, total_sum_kop, server_fiscal_no) \
         VALUES (?, ?, ?, 7, 'SELL', 'REJECTED', 'b', 't', 'ONLINE', '2026-12-09T06:15:00Z', ?, ?, ?, NULL)",
    )
    .bind(&id.as_bytes()[..])
    .bind(&req[..])
    .bind(FN)
    .bind(&payload)
    .bind(&[0u8; 32][..])
    .bind(SUM_KOP)
    .execute(&g.main)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO document_files (document_id, kind, content) VALUES (?, 'PAYLOAD_XML', ?)",
    )
    .bind(&id.as_bytes()[..])
    .bind(
        format!("<CHECK><CASHIER>{CASHIER_NAME}</CASHIER><NAME>{GOODS}</NAME></CHECK>")
            .into_bytes(),
    )
    .execute(&g.main)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO transport_trace (document_id, attempt_no, backend_profile_id, \
             transport_profile_id, request_envelope_sha256, completed_at, wire_call_started_at, \
             wire_call_finished_at, outcome_kind, server_status_code, error_message) \
         VALUES (?, 1, 'b', 't', ?, '2026-12-09 06:15:02', '2026-12-09 06:15:01', \
                 '2026-12-09 06:15:02', 'REJECTED', -5, ?)",
    )
    .bind(&id.as_bytes()[..])
    .bind(&[1u8; 32][..])
    .bind(format!("bad line {GOODS}"))
    .execute(&g.main)
    .await
    .unwrap();
    audit_log::append(
        &g.main,
        "fiscal_document",
        &format!("DocumentId({id})"),
        "STAGE_SEND_REJECTED",
        Severity::Warning,
        None,
        Some(&format!(
            r#"{{"attempt_no":1,"note":"{GOODS} {CASHIER_NAME}"}}"#
        )),
    )
    .await
    .unwrap();
    let mut j = Journal::new(
        g.main.clone(),
        Thresholds::from_cfg(&prro::config::ProblemsCfg::default()),
        Arc::new(prro::services::time_budget::SystemClock),
    )
    .with_extra(Extra::from_cfg(&g.cfg));
    j.tick().await.unwrap();
    id.as_bytes().to_vec()
}

fn runner(g: &Gw) -> Runner {
    Runner::new(g.main.clone(), g.handle.clone())
}

async fn set(g: &Gw, level: u8) {
    consent::set_level(&g.main, level, true, &g.handle.queue_dir, "test")
        .await
        .unwrap();
}

fn report_json(got: &Got) -> (String, serde_json::Value) {
    assert_eq!(
        got.headers.get("content-encoding").map(String::as_str),
        Some("gzip")
    );
    let text = String::from_utf8(gunzip_stored(&got.body)).unwrap();
    let v = serde_json::from_str(&text).unwrap();
    (text, v)
}

fn assert_never(text: &str, secret: &str) {
    for s in [
        KEY_PASS,
        KEY_PATH,
        "PRIVATE-KEY-BYTES-QQ",
        "ENROLL-KEY-5",
        secret,
    ] {
        assert!(!text.contains(s), "{s:?} must never leave");
    }
}

#[tokio::test]
async fn off_by_default_nothing_ever_reaches_the_collector() {
    let s = stub().await;
    let g = gateway(&s.url, "").await;
    seed(&g).await;
    let mut r = runner(&g);
    for k in 0..5 {
        let did = r.tick_at(g.started + Duration::hours(k)).await.unwrap();
        assert!(!did.queued && did.pulse.is_none() && did.delivered == 0);
    }
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert_eq!(s.count(), 0, "consent is off by default: no request, ever");
    assert_eq!(consent::level(&g.main).await.unwrap(), 0);
    assert!(queue::list(&g.handle.queue_dir).is_empty());
}

#[tokio::test]
async fn level_1_carries_numbers_never_content_or_cashier_data_and_the_page_shows_the_bytes() {
    let s = stub().await;
    let g = gateway(&s.url, "").await;
    seed(&g).await;
    set(&g, 1).await;
    let mut r = runner(&g);
    let did = r.tick_at(g.started).await.unwrap();
    assert!(did.queued && did.delivered == 1, "{did:?}");
    let reports = s.take("/v1/reports");
    assert_eq!(reports.len(), 1);
    let got = &reports[0];
    let (_, secret) = prro::telemetry::install_identity(&g.main).await.unwrap();
    assert_eq!(
        got.headers.get("authorization").map(String::as_str),
        Some(format!("Bearer {secret}").as_str())
    );
    assert_eq!(
        got.headers.get("x-prro-enrollment").map(String::as_str),
        Some("ENROLL-KEY-5")
    );
    assert!(got
        .headers
        .get("user-agent")
        .unwrap()
        .starts_with("prro-gateway/"));
    let (text, v) = report_json(got);
    assert_eq!(v["schema_version"], 1);
    assert_eq!(v["consent_level"], 1);
    assert_eq!(
        v["registers"][0]["fiscal_number"], FN,
        "fiscal numbers are allowed"
    );
    assert_eq!(v["registers"][0]["ordinal"], 1);
    let p = v["problems"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["kind"] == "STAGE_SEND_REJECTED")
        .expect("the rejection is in the report");
    assert_eq!(p["code"], "-5");
    assert_eq!(p["document"]["local_number"], 7);
    assert!(v.get("cases").is_none(), "no cases at level 1");
    // The receipt header's business name and tax number go at level 1 (the owner's ruling,
    // 2026-12-18: printed on every receipt and posted in the shop); the cashier does not.
    assert_eq!(v["registers"][0]["org_name"], "ТОВ Ромашка");
    assert_eq!(v["registers"][0]["tax_number"], "12345678");
    for forbidden in [
        GOODS,
        "Молоко",
        &SUM_KOP.to_string(),
        CASHIER_NAME,
        CASHIER_TIN,
        "<CHECK>",
    ] {
        assert!(
            !text.contains(forbidden),
            "{forbidden:?} must not leave at level 1"
        );
    }
    assert_never(&text, &secret);
    // A pulse went too, plain JSON.
    let pulse = s.take("/v1/pulse");
    assert_eq!(pulse.len(), 1);
    let pv: serde_json::Value = serde_json::from_slice(&pulse[0].body).unwrap();
    assert_eq!(
        (pv["registers_total"].clone(), pv["consent_level"].clone()),
        (1.into(), 1.into())
    );

    // "Що надсилається" shows exactly the bytes sent.
    let router = admin(&g).await;
    let (session, _) = sign_in(&router).await;
    let page = body_of(
        router
            .clone()
            .oneshot(get("/shliuz/shcho-nadsylaietsia", &session))
            .await
            .unwrap(),
    )
    .await;
    let shown = page
        .split("<pre class=\"mono\" id=\"last-sent\">")
        .nth(1)
        .unwrap()
        .split("</pre>")
        .next()
        .unwrap();
    assert_eq!(
        unescape(shown),
        text,
        "the page shows the very bytes that left"
    );
    let (id, _) = prro::telemetry::install_identity(&g.main).await.unwrap();
    assert!(page.contains(&id), "the installation id is shown");
    assert!(!page.contains(&secret), "the secret never is");
    // Level 2 sends the document before the one with a problem too, and the page says so.
    let page = unescape(&page);
    assert!(page.contains("попередній документ каси, теж повністю, навіть якщо він без проблем"));
    assert!(!page.contains("не надсилаються ніколи"));
}

/// "Що надсилається" names every setting of a register and every word on the updates that a report
/// can carry: a field added to either without its words here fails.
#[tokio::test]
async fn the_page_names_every_setting_and_every_word_on_the_updates_a_report_sends() {
    use prro_telemetry_contract as c;
    let some = || Some("x".to_string());
    // Every field given: one added to the contract does not compile here until it is.
    let settings = c::RegisterSettings {
        excise_allowed: Some(true),
        excise_whole_units_only: Some(true),
        cash_between_shifts: some(),
        offline_limits_lifted: Some(true),
        auto_code_request: Some(true),
    };
    let updates = c::Updates {
        enabled: true,
        channel: some(),
        channel_set_by: some(),
        channel_set_at: some(),
        last_check_at: some(),
        last_check: some(),
        channel_refused: Some(c::ChannelRefused::default()),
        only_by_button: Some(true),
        waiting: Some(c::UpdateWaiting::default()),
        last_install: Some(c::UpdateInstall::default()),
    };
    let named = HashMap::from([
        ("excise_allowed", "чи дозволено продаж підакцизних товарів"),
        ("excise_whole_units_only", "чи продаж лише цілими пляшками"),
        (
            "cash_between_shifts",
            "чи переходить готівка до наступної зміни",
        ),
        ("offline_limits_lifted", "чи знято обмеження часу офлайн"),
        ("auto_code_request", "чи шлюз сам запитує офлайн-коди"),
        ("enabled", "оновлення шлюзу — чи увімкнені"),
        ("channel", "з якого каналу"),
        ("channel_set_by", "хто його вибрав"),
        ("channel_set_at", "хто його вибрав"),
        ("last_check_at", "що показала остання перевірка"),
        ("last_check", "що показала остання перевірка"),
        ("channel_refused", "хто його вибрав"),
        ("only_by_button", "чи встановлюються лише за кнопкою"),
        ("waiting", "який випуск чекає на встановлення і відколи"),
        (
            "last_install",
            "яку версію встановлювали востаннє, коли і чим це скінчилося",
        ),
    ]);
    let g = gateway("http://127.0.0.1:9", "").await;
    let router = admin(&g).await;
    let (session, _) = sign_in(&router).await;
    let page = body_of(
        router
            .oneshot(get("/shliuz/shcho-nadsylaietsia", &session))
            .await
            .unwrap(),
    )
    .await;
    for sent in [
        serde_json::to_value(settings).unwrap(),
        serde_json::to_value(updates).unwrap(),
    ] {
        for key in sent.as_object().unwrap().keys() {
            let words = named
                .get(key.as_str())
                .unwrap_or_else(|| panic!("{key} is sent and the page does not name it"));
            assert!(page.contains(words), "{key}: {words:?} is not on the page");
        }
    }
    assert!(page.contains("скільки в неї касирів із ключем — лише кількість"));
}

/// "Що надсилається" names every setting of a register and every word on the updates that a report
/// can carry: a field added to either without its words here fails.
#[tokio::test]
async fn the_page_names_every_setting_and_every_word_on_the_updates_a_report_sends() {
    use prro_telemetry_contract as c;
    let some = || Some("x".to_string());
    // Every field given: one added to the contract does not compile here until it is.
    let settings = c::RegisterSettings {
        excise_allowed: Some(true),
        excise_whole_units_only: Some(true),
        cash_between_shifts: some(),
        offline_limits_lifted: Some(true),
        auto_code_request: Some(true),
    };
    let updates = c::Updates {
        enabled: true,
        channel: some(),
        channel_set_by: some(),
        channel_set_at: some(),
        last_check_at: some(),
        last_check: some(),
        channel_refused: Some(c::ChannelRefused::default()),
        only_by_button: Some(true),
        waiting: Some(c::UpdateWaiting::default()),
        last_install: Some(c::UpdateInstall::default()),
    };
    let named = HashMap::from([
        ("excise_allowed", "чи дозволено продаж підакцизних товарів"),
        ("excise_whole_units_only", "чи продаж лише цілими пляшками"),
        (
            "cash_between_shifts",
            "чи переходить готівка до наступної зміни",
        ),
        ("offline_limits_lifted", "чи знято обмеження часу офлайн"),
        ("auto_code_request", "чи шлюз сам запитує офлайн-коди"),
        ("enabled", "оновлення шлюзу — чи увімкнені"),
        ("channel", "з якого каналу"),
        ("channel_set_by", "хто його вибрав"),
        ("channel_set_at", "хто його вибрав"),
        ("last_check_at", "що показала остання перевірка"),
        ("last_check", "що показала остання перевірка"),
        ("channel_refused", "хто його вибрав"),
        ("only_by_button", "чи встановлюються лише за кнопкою"),
        ("waiting", "який випуск чекає на встановлення і відколи"),
        (
            "last_install",
            "яку версію встановлювали востаннє, коли і чим це скінчилося",
        ),
    ]);
    let g = gateway("http://127.0.0.1:9", "").await;
    let router = admin(&g).await;
    let (session, _) = sign_in(&router).await;
    let page = body_of(
        router
            .oneshot(get("/shliuz/shcho-nadsylaietsia", &session))
            .await
            .unwrap(),
    )
    .await;
    for sent in [
        serde_json::to_value(settings).unwrap(),
        serde_json::to_value(updates).unwrap(),
    ] {
        for key in sent.as_object().unwrap().keys() {
            let words = named
                .get(key.as_str())
                .unwrap_or_else(|| panic!("{key} is sent and the page does not name it"));
            assert!(page.contains(words), "{key}: {words:?} is not on the page");
        }
    }
    assert!(page.contains("скільки в неї касирів із ключем — лише кількість"));
}

#[tokio::test]
async fn level_2_adds_the_problem_document_but_never_a_key_or_a_secret() {
    let s = stub().await;
    let g = gateway(&s.url, "").await;
    seed(&g).await;
    set(&g, 2).await;
    let mut r = runner(&g);
    r.tick_at(g.started).await.unwrap();
    let (text, v) = report_json(&s.take("/v1/reports")[0]);
    let (_, secret) = prro::telemetry::install_identity(&g.main).await.unwrap();
    assert_eq!(v["consent_level"], 2);
    let case = &v["cases"][0];
    assert_eq!(case["fiscal_number"], FN);
    assert_eq!(case["document"]["local_number"], 7);
    assert!(
        text.contains(GOODS),
        "the content of a PROBLEM document goes at level 2"
    );
    assert!(
        text.contains(CASHIER_NAME) && text.contains(CASHIER_TIN),
        "as in the document"
    );
    assert!(case["document"]["unsigned_xml"]
        .as_str()
        .unwrap()
        .contains("<CHECK>"));
    assert_eq!(
        case["document"]["tax_service_answers"][0]["status_code"],
        -5
    );
    assert_never(&text, &secret);
}

/// While the installation waits for admission its problem document stays here: what leaves is
/// the card, at level 2 too.
#[tokio::test]
async fn waiting_for_admission_a_level_2_gateway_sends_its_card_and_nothing_of_a_problem() {
    let s = stub().await;
    let g = gateway(&s.url, "").await;
    seed(&g).await;
    set(&g, 2).await;
    prro::telemetry::admission::keep(&g.main, prro::telemetry::admission::Standing::Waiting, None)
        .await
        .unwrap();
    // No answer that could end the waiting.
    s.status.store(503, Ordering::SeqCst);
    let mut r = runner(&g);
    r.tick_at(g.started).await.unwrap();

    let sent = s.take("/v1/reports");
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].headers["x-prro-admission"], "card");
    let (card, v) = report_json(&sent[0]);
    let queued = queue::list(&g.handle.queue_dir);
    let report = std::fs::read_to_string(&queued[0].path).unwrap();
    let sum = SUM_KOP.to_string();
    for of_the_case in [
        GOODS,
        CASHIER_NAME,
        CASHIER_TIN,
        sum.as_str(),
        "<CHECK>",
        "STAGE_SEND_REJECTED",
        "REJECTED",
        "problems",
        "cases",
    ] {
        assert!(report.contains(of_the_case), "{of_the_case}: is queued");
        assert!(!card.contains(of_the_case), "{of_the_case}: {card}");
    }
    let (id, secret) = prro::telemetry::install_identity(&g.main).await.unwrap();
    assert_never(&card, &secret);
    assert_eq!(
        v,
        serde_json::json!({
            "schema_version": 1,
            "install_id": id,
            "version": prro::problems::gateway_version(),
            "build": prro::telemetry::BUILD,
            "target": prro::telemetry::TARGET,
            "registers": [
                {"fiscal_number": FN, "tax_number": "12345678", "org_name": "ТОВ Ромашка"}
            ],
        })
    );

    // Known to the collector: the untouched report goes.
    s.status.store(200, Ordering::SeqCst);
    let did = r.tick_at(g.started + Duration::minutes(5)).await.unwrap();
    assert_eq!(did.delivered, 1);
    assert_eq!(report_json(&s.take("/v1/reports")[1]).0, report);
}

/// A new installation without a key, at level 2 and with a problem document, whose collector
/// does not answer: no byte of a report leaves, over restarts too. With a key — as ever.
#[tokio::test]
async fn before_the_first_answer_nothing_of_a_problem_leaves_without_a_key() {
    let s = stub().await;
    s.status.store(503, Ordering::SeqCst);
    let g = gateway_keyed(&s.url, "").await;
    seed(&g).await;
    set(&g, 2).await;
    let mut r = runner(&g);
    for minutes in [0, 1, 5, 15] {
        r.tick_at(g.started + Duration::minutes(minutes))
            .await
            .unwrap();
    }
    for minutes in [16, 17] {
        runner(&g)
            .tick_at(g.started + Duration::minutes(minutes))
            .await
            .unwrap();
    }

    let all = s.got.lock().unwrap().clone();
    assert!(all.iter().any(|q| q.path == "/v1/pulse"));
    assert!(all.iter().any(|q| q.path == "/v1/reports"));
    for q in &all {
        // Stored gzip: the text would be in it as it is.
        let bytes = String::from_utf8_lossy(&q.body);
        for of_the_case in [GOODS, CASHIER_NAME, CASHIER_TIN, "<CHECK>", "\"seq\": "] {
            assert!(
                !bytes.contains(of_the_case),
                "{of_the_case} to {}: {bytes}",
                q.path
            );
        }
        if q.path == "/v1/reports" {
            assert_eq!(q.headers["x-prro-admission"], "card");
        }
    }
    let queued = queue::list(&g.handle.queue_dir);
    assert_eq!(queued.len(), 4);
    let first = std::fs::read_to_string(&queued[0].path).unwrap();
    assert!(first.contains(GOODS), "there was something to leak");

    // The first answer: all of them go.
    s.status.store(200, Ordering::SeqCst);
    let did = runner(&g)
        .tick_at(g.started + Duration::minutes(18))
        .await
        .unwrap();
    assert_eq!(did.delivered, 5);
    let sent = s.take("/v1/reports");
    assert_eq!(report_json(&sent[sent.len() - 5]).0, first);

    // With a key the first report is tried at once, whatever the pulse got.
    let s = stub().await;
    s.status.store(503, Ordering::SeqCst);
    let g = gateway(&s.url, "").await;
    seed(&g).await;
    set(&g, 2).await;
    runner(&g).tick_at(g.started).await.unwrap();
    let sent = s.take("/v1/reports");
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].headers["x-prro-admission"], "1");
    assert!(report_json(&sent[0]).0.contains(GOODS));
}

#[tokio::test]
async fn level_2_needs_level_1_and_an_address_and_the_switch_keeps_the_guards() {
    let g = gateway("http://127.0.0.1:9", "").await;
    assert_eq!(
        consent::set_level(&g.main, 1, false, &g.handle.queue_dir, "t").await,
        Err(consent::ConsentError::NoAddress)
    );
    let router = admin(&g).await;
    let (session, csrf) = sign_in(&router).await;
    let r = router
        .clone()
        .oneshot(post(
            "/shliuz/telemetriia",
            &session,
            &format!("csrf={csrf}&level2=1"),
        ))
        .await
        .unwrap();
    assert!(body_of(r).await.contains("лише разом зі статистикою"));
    assert_eq!(
        consent::level(&g.main).await.unwrap(),
        0,
        "level 2 alone is refused"
    );
    let forged = router
        .clone()
        .oneshot(post(
            "/shliuz/telemetriia",
            &session,
            "csrf=forged&level1=1",
        ))
        .await
        .unwrap();
    assert_eq!(forged.status(), StatusCode::FORBIDDEN);
    let anon = router
        .clone()
        .oneshot(post(
            "/shliuz/telemetriia",
            "x=y",
            &format!("csrf={csrf}&level1=1"),
        ))
        .await
        .unwrap();
    assert_eq!(anon.status(), StatusCode::SEE_OTHER);
    assert_eq!(consent::level(&g.main).await.unwrap(), 0);
    let ok = router
        .clone()
        .oneshot(post(
            "/shliuz/telemetriia",
            &session,
            &format!("csrf={csrf}&level1=1&level2=1"),
        ))
        .await
        .unwrap();
    assert_eq!(ok.status(), StatusCode::SEE_OTHER);
    assert_eq!(consent::level(&g.main).await.unwrap(), 2);
    let audited: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM audit_log WHERE event_type = ?")
        .bind(consent::EVENT_LEVEL_SET)
        .fetch_one(&g.main)
        .await
        .unwrap();
    assert_eq!(audited, 1, "the change is audited");
}

#[tokio::test]
async fn the_queue_survives_an_outage_and_a_restart_is_bounded_and_consent_off_purges_it() {
    let s = stub().await;
    let g = gateway(&s.url, "queue_max_reports = 3\n").await;
    seed(&g).await;
    set(&g, 1).await;
    s.status.store(503, Ordering::SeqCst);
    let mut r = runner(&g);
    let did = r.tick_at(g.started).await.unwrap();
    assert!(did.queued && did.send_failed);
    assert_eq!(queue::list(&g.handle.queue_dir).len(), 1);
    // A restart: a new runner over the same folder; reports keep coming, the queue is capped.
    drop(r);
    let mut r = runner(&g);
    for k in 1..=6 {
        r.tick_at(g.started + Duration::minutes(15 * k))
            .await
            .unwrap();
    }
    let left = queue::list(&g.handle.queue_dir);
    assert_eq!(left.len(), 3, "bounded: the oldest are dropped");
    let dropped = prro::problems::store::meta_get(&g.main, prro::telemetry::META_DROPPED)
        .await
        .unwrap()
        .unwrap();
    assert!(
        dropped.parse::<u64>().unwrap() >= 3,
        "drops are counted: {dropped}"
    );
    // The collector is back: the queue drains oldest first.
    s.status.store(200, Ordering::SeqCst);
    let before = s.take("/v1/reports").len();
    r.tick_at(g.started + Duration::hours(3)).await.unwrap();
    let sent = s.take("/v1/reports");
    assert!(sent.len() > before);
    assert!(queue::list(&g.handle.queue_dir).is_empty());
    let seqs: Vec<u64> = sent[before..]
        .iter()
        .map(|got| report_json(got).1["seq"].as_u64().unwrap())
        .collect();
    assert!(
        seqs.windows(2).all(|w| w[0] < w[1]),
        "oldest first: {seqs:?}"
    );
    // Consent off purges whatever waits.
    s.status.store(503, Ordering::SeqCst);
    r.tick_at(g.started + Duration::hours(4)).await.unwrap();
    assert!(!queue::list(&g.handle.queue_dir).is_empty());
    set(&g, 0).await;
    assert!(
        queue::list(&g.handle.queue_dir).is_empty(),
        "consent off purges the queue"
    );
}

#[tokio::test]
async fn the_pulse_goes_at_its_period_never_without_consent_and_is_never_queued() {
    let s = stub().await;
    let g = gateway(&s.url, "pulse_seconds = 300\n").await;
    seed(&g).await;
    set(&g, 1).await;
    let mut r = runner(&g);
    let t0 = g.started;
    r.tick_at(t0).await.unwrap();
    r.tick_at(t0 + Duration::seconds(60)).await.unwrap();
    assert_eq!(s.take("/v1/pulse").len(), 1);
    r.tick_at(t0 + Duration::seconds(300)).await.unwrap();
    let pulses = s.take("/v1/pulse");
    assert_eq!(pulses.len(), 2);
    let seq: Vec<u64> = pulses
        .iter()
        .map(|p| {
            serde_json::from_slice::<serde_json::Value>(&p.body).unwrap()["seq"]
                .as_u64()
                .unwrap()
        })
        .collect();
    assert_eq!(seq, vec![1, 2]);
    set(&g, 0).await;
    r.tick_at(t0 + Duration::seconds(900)).await.unwrap();
    assert_eq!(s.take("/v1/pulse").len(), 2, "no pulse with consent off");

    // An unreachable collector: the pulse fails and nothing accumulates for it.
    let g2 = gateway("http://127.0.0.1:9", "").await;
    seed(&g2).await;
    set(&g2, 1).await;
    let mut r2 = runner(&g2);
    let did = r2.tick_at(g2.started).await.unwrap();
    assert!(matches!(
        did.pulse,
        Some(prro::telemetry::send::Sent::Failed(_))
    ));
    let queued = queue::list(&g2.handle.queue_dir);
    assert!(
        queued.iter().all(|q| {
            let v: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&q.path).unwrap()).unwrap();
            v.get("registers_total").is_none()
        }),
        "pulses are never queued"
    );
}

#[tokio::test]
async fn a_panic_and_a_stale_companion_reach_the_journal_and_the_report() {
    let s = stub().await;
    let g = gateway(&s.url, "").await;
    prro::telemetry::crash::install_hook();
    prro::telemetry::crash::set_dir(g.handle.crashes_dir.clone());
    let _ = std::thread::Builder::new()
        .name("worker-7".into())
        .spawn(|| panic!("boom {}", GOODS))
        .unwrap()
        .join();
    std::fs::create_dir_all(&g.handle.companions_dir).unwrap();
    std::fs::write(
        g.handle
            .companions_dir
            .join("webcheck-mirror.heartbeat.json"),
        r#"{"schema_version":1,"component":"webcheck-mirror","version":"1.0","pid":42,
            "started_at":"2026-12-01T00:00:00Z","updated_at":"2026-12-01T00:00:00Z",
            "rss_bytes":1000,"counters":{"mirrored":5},
            "last_errors":[{"at":"2026-12-01T00:00:00Z","kind":"IO","text":"secret text Q"}]}"#,
    )
    .unwrap();
    std::fs::write(
        g.handle.companions_dir.join("broken.heartbeat.json"),
        b"{not json",
    )
    .unwrap();
    std::fs::write(
        g.handle.companions_dir.join("webcheck-tee.heartbeat.json"),
        r#"{"schema_version":1,"component":"webcheck-tee","version":"1.0","pid":7,
            "started_at":"2026-12-01T00:00:00Z","updated_at":"2026-12-01T00:00:00Z",
            "host":{"process":"1cv8c.exe","process_bits":32,"os_version":null}}"#,
    )
    .unwrap();
    std::fs::write(
        g.handle
            .companions_dir
            .join("webcheck-mirror.heartbeat.json.123.tmp"),
        b"ignored",
    )
    .unwrap();
    seed(&g).await;
    let rows = prro::problems::store::list(&g.main, None).await.unwrap();
    let panic = rows
        .iter()
        .find(|r| r.kind == "PANIC")
        .expect("the panic is a problem");
    assert!(
        panic.code.contains("telemetry_reports.rs:"),
        "{}",
        panic.code
    );
    assert_eq!(panic.class, "OUR_DEFECT");
    assert!(rows
        .iter()
        .any(|r| r.kind == "COMPANION_STALE" && r.code == "WEBCHECK_MIRROR"));
    assert!(
        !rows.iter().any(|r| r.kind == "COMPANION_MALFORMED"),
        "an unreadable heartbeat is no new data, never a problem"
    );
    assert!(
        !rows.iter().any(|r| r.code == "WEBCHECK_TEE"),
        "a stale tee (1C closed) is a state, not a problem"
    );

    set(&g, 1).await;
    let mut r = runner(&g);
    r.tick_at(Utc::now()).await.unwrap();
    let (text, v) = report_json(&s.take("/v1/reports")[0]);
    let crash = &v["crashes"][0];
    assert_eq!(crash["thread"], "worker-7");
    assert!(crash["message"].is_null(), "no message at level 1");
    assert_eq!(crash["message_sha256"].as_str().unwrap().len(), 64);
    assert!(!text.contains("Молоко") && !text.contains("secret text Q"));
    let tee = &v["companions"][1];
    assert_eq!(tee["state"], "stale");
    assert_eq!(tee["host"]["process_bits"], 32);
    let mirror = &v["companions"][0];
    assert_eq!(mirror["state"], "stale");
    assert_eq!(
        (mirror["component"].clone(), mirror["stale"].clone()),
        ("webcheck-mirror".into(), true.into())
    );
}

// ── admin page helpers ───────────────────────────────────────────────────────────────────────

async fn admin(g: &Gw) -> axum::Router {
    let state = prro::admin_ui::AdminUiState::with_clock(
        g.main.clone(),
        g.secure.clone(),
        None,
        "127.0.0.1:18090".parse().unwrap(),
        Arc::new(prro::services::time_budget::SystemClock),
        10,
    )
    .with_telemetry(g.handle.clone());
    prro::admin_ui::router(state)
}

fn unescape(s: &str) -> String {
    s.replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

async fn body_of(r: axum::response::Response) -> String {
    let b = axum::body::to_bytes(r.into_body(), 1 << 24).await.unwrap();
    String::from_utf8(b.to_vec()).unwrap()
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
    let token = page
        .headers()
        .get_all("set-cookie")
        .iter()
        .map(|v| v.to_str().unwrap().to_string())
        .find(|c| c.starts_with("prro_login_csrf="))
        .unwrap()
        .trim_start_matches("prro_login_csrf=")
        .split(';')
        .next()
        .unwrap()
        .to_string();
    let r = router
        .clone()
        .oneshot(post(
            "/login",
            &format!("prro_login_csrf={token}"),
            &format!("csrf={token}&pin=2101"),
        ))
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
    let page = body_of(
        router
            .clone()
            .oneshot(get("/shliuz", &session))
            .await
            .unwrap(),
    )
    .await;
    let csrf = page
        .split("name=\"csrf\" value=\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap()
        .to_string();
    (session, csrf)
}
