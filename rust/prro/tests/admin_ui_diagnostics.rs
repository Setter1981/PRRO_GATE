//! Admin web UI — "Діагностика" (one text for support), "Перевірити зв'язок з ДПС", the program
//! version in the footer, and the receipt's file downloads.
//!
//! Pinned here, through the admin router over real migrated databases, a booted app, the real
//! registry with a fixture key per cashier, the service's ONE action runner, and a SCRIPTED
//! tax service in this process (nothing goes to the network):
//! - the page renders for zero, one and several registers; the report carries each fact and
//!   NONE of the planted secrets (key password, key path and its file's content, the admin PIN
//!   and its stored hash, the address's `user:password@`, cashier tax numbers, receipt
//!   content);
//! - the copy block equals the plain-text report;
//! - the live check, in words: all good, the tax service unreachable, the last documents
//!   differ, a cashier not registered; only read requests reach the tax service; the audit
//!   row; the cooldown; the refusal states; the time limit;
//! - nothing without a session (and a POST without the session's CSRF token is refused);
//! - the receipt's XML and the tax service's reply as downloads (present / absent, content
//!   type, file name, session).

mod admin_ui_common;
mod common;
mod console_stand;
mod operator_actions_common;

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use admin_ui_common::{get, post, send, Resp, BOUND};
use async_trait::async_trait;
use axum::http::{header, StatusCode};
use axum::Router;
use chrono::{DateTime, TimeZone, Utc};
use prro::admin_ui::{self, AdminSettings, AdminUiState};
use prro::app::App;
use prro::config::AppConfig;
use prro::db::models::enums::FiscalMode;
use prro::db::repositories::{fiscal_number_config as fn_cfg, operators as ops_repo};
use prro::operator_actions::ActionRunner;
use prro::runtime::bindings::{BindingsRegistry, RegistryHandle};
use prro::runtime::coding::Coding;
use prro::services::time_budget::Clock;
use prro::transports::dps::channel::DpsChannel;
use prro::transports::dps::dto::{
    CheckAck, CheckEnvelope, CheckSignBlob, DpsOperator, OfflineCodesResponse, RroInfo,
    StatusSnapshot,
};
use prro::transports::dps::error::DpsError;
use sqlx::SqlitePool;

/// The register with cashiers (the held-document seed of the operator-action tests uses it).
const FN: &str = operator_actions_common::FN;
/// A second register: no cashier, no runtime state.
const FN2: &str = "4000000078";
const PRIMARY: &str = "1111111111";
const PLAIN: &str = "2222222222";
const PLANTED_PASSWORD: &str = "Pa55-planted-word-7731";
const PLANTED_KEY_CONTENT: &str = "PLANTED-PRIVATE-KEY-CONTENT-4417";
const PLANTED_PIN: &str = "640917";
const PLANTED_ITEM: &str = "ПЛАНТ-ТОВАР-5521";
/// The tax-service address, with credentials and a token that must never be shown.
const ENDPOINT: &str =
    "https://dps-user:planted-secret@dps.example.test:9443/api?token=planted-tok";
const LOCAL_TIP: &str = "7000000042";
const ACK_DOC: u8 = 0x51;
const OFFLINE_DOC: u8 = 0x52;
const FIXTURE_CERT_DER: &[u8] = include_bytes!("fixtures/SELF_SIGNED_ENC_6929.cer");

// ───────────────────────────── the scripted tax service ─────────────────────────────

#[derive(Default)]
struct Script {
    unreachable: bool,
    /// Only `statusRro` answers: `lastChk` and `infoRro` fail on the connection.
    only_status_answers: bool,
    hang: bool,
    /// `lastChk`'s id; `None` — `NotFound`.
    tip: Option<String>,
    operators: Vec<DpsOperator>,
}

#[derive(Default)]
struct SimDps {
    script: Mutex<Script>,
    calls: Mutex<Vec<&'static str>>,
}

impl SimDps {
    fn calls(&self) -> Vec<&'static str> {
        self.calls.lock().unwrap().clone()
    }
    fn call(&self, name: &'static str) {
        self.calls.lock().unwrap().push(name);
    }
    fn unreachable(&self) -> bool {
        self.script.lock().unwrap().unreachable
    }
}

fn transport() -> DpsError {
    DpsError::Transport("connection refused by the scripted tax service".into())
}

#[async_trait]
impl DpsChannel for SimDps {
    async fn send_chk(&self, _: CheckEnvelope) -> Result<CheckAck, DpsError> {
        self.call("send_chk");
        Err(transport())
    }
    async fn send_chk_observed(
        &self,
        envelope: CheckEnvelope,
    ) -> (
        Result<CheckAck, DpsError>,
        prro::transports::dps::raw_reply::RawSendObservation,
    ) {
        prro::transports::dps::dto::scripted_observation(self.send_chk(envelope).await)
    }
    async fn last_chk(&self, _: &CheckSignBlob) -> Result<CheckAck, DpsError> {
        self.call("last_chk");
        if self.unreachable() || self.script.lock().unwrap().only_status_answers {
            return Err(transport());
        }
        match self.script.lock().unwrap().tip.clone() {
            Some(id) => Ok(CheckAck {
                id,
                id_sign: vec![],
                data_sign: vec![],
            }),
            None => Err(DpsError::NotFound),
        }
    }
    async fn ping(&self, _: CheckEnvelope) -> Result<CheckAck, DpsError> {
        self.call("ping");
        Err(transport())
    }
    async fn status_rro(&self, _: &CheckSignBlob) -> Result<StatusSnapshot, DpsError> {
        self.call("status_rro");
        if self.script.lock().unwrap().hang {
            std::future::pending::<()>().await;
        }
        if self.unreachable() {
            return Err(transport());
        }
        Ok(StatusSnapshot {
            open_shift: true,
            online: true,
            last_signer: "stub".into(),
        })
    }
    async fn info_rro(&self, _: &CheckSignBlob) -> Result<RroInfo, DpsError> {
        self.call("info_rro");
        if self.unreachable() || self.script.lock().unwrap().only_status_answers {
            return Err(transport());
        }
        Ok(RroInfo {
            status_rro: 0,
            open_shift: true,
            online: true,
            last_signer: "stub".into(),
            name: String::new(),
            name_to: String::new(),
            addr: String::new(),
            single_tax: false,
            offline_allowed: true,
            add_num: 0,
            pn: String::new(),
            operators: self.script.lock().unwrap().operators.clone(),
            tins: String::new(),
            lnum: 0,
            name_pay: String::new(),
        })
    }
    async fn ask_offline_codes(&self, _: CheckEnvelope) -> Result<OfflineCodesResponse, DpsError> {
        self.call("ask_offline_codes");
        Err(transport())
    }
}

/// The fixture key as the tax service would list it (its certificate serial).
fn listed(name: &str, senior: bool) -> DpsOperator {
    let ids = prro::doctor::live::local_key_ids(FIXTURE_CERT_DER).expect("fixture key ids");
    DpsOperator {
        serial: ids.cert_serial_hex,
        status: 0,
        senior,
        isname: name.into(),
    }
}

// ───────────────────────────── the stand ─────────────────────────────

struct TestClock(AtomicI64);

impl TestClock {
    fn advance_secs(&self, secs: i64) {
        self.0.fetch_add(secs, Ordering::SeqCst);
    }
}

impl Clock for TestClock {
    fn now_utc(&self) -> DateTime<Utc> {
        Utc.timestamp_opt(self.0.load(Ordering::SeqCst), 0)
            .single()
            .expect("instant")
    }
}

/// A moment inside the fixture certificate's validity, 60 days before it ends (or its middle,
/// for a shorter certificate).
fn inside_cert_window() -> i64 {
    let f = prro_crypto::cms::envelope::parse_cert_basic_fields(FIXTURE_CERT_DER).expect("cert");
    let from = DateTime::parse_from_rfc3339(&f.valid_from)
        .unwrap()
        .timestamp();
    let to = DateTime::parse_from_rfc3339(&f.valid_to)
        .unwrap()
        .timestamp();
    (to - 60 * 86_400).max((from + to) / 2)
}

struct Stand {
    dir: tempfile::TempDir,
    app: App,
    dps: Arc<SimDps>,
    clock: Arc<TestClock>,
    router: Router,
    cookie: String,
    csrf: String,
}

impl Stand {
    fn db(&self) -> &SqlitePool {
        self.app.db()
    }
}

fn config_toml(dir: &std::path::Path) -> String {
    let p = |name: &str| dir.join(name).display().to_string().replace('\\', "/");
    format!(
        r#"
app_name = "prro"
version = "0.1.0"

[database]
db_path = "{main}"
secure_db_path = "{secure}"

[admin_ui]
enabled = false
listen = "{BOUND}"

[[listeners]]
type = "rest_http"
port = 18556
driver_id = "pos-diag"
fn = "{FN}"
"#,
        main = p("main.db"),
        secure = p("secure.db"),
    )
}

async fn register(app: &App, fiscal_number: &str, fiscal_mode: FiscalMode) {
    fn_cfg::insert(
        app.db(),
        &fn_cfg::NewFnConfig {
            fiscal_number: fiscal_number.into(),
            tax_number: "12345678".into(),
            vat_payer_inn: None,
            fiscal_mode,
            org_name: Some("ТОВ Діагностика".into()),
            point_name: Some("Каса біля входу".into()),
            org_address: None,
            tsp_enabled: false,
            offline_enabled: true,
            national_check_enabled: false,
            min_offline_codes: 0,
            max_offline_codes: 0,
        },
    )
    .await
    .expect("register");
}

/// An `ACK` sale (`LOCAL_TIP`) with its XML and the tax service's reply, and an offline sale
/// not yet delivered (XML only); their items carry [`PLANTED_ITEM`].
async fn seed_documents(pool: &SqlitePool) {
    let payload = format!(
        r#"{{"items":[{{"name":"{PLANTED_ITEM}","quantity_thousandths":1000,"price_kop":5000,"sum_kop":5000}}]}}"#
    );
    sqlx::query(
        "INSERT INTO fiscal_documents(document_id, request_id, fiscal_number, lnd, doc_type, \
            state, backend_profile_id, transport_profile_id, fs_mode, business_ts, payload_json, \
            payload_sha256_canonical, server_fiscal_no, total_sum_kop) \
         VALUES (?, ?, ?, 5, 'SELL', 'ACK', 'b1', 't1', 'ONLINE', '2026-12-10T10:00:00Z', ?, ?, ?, \
            5000)",
    )
    .bind(vec![ACK_DOC; 16])
    .bind(vec![ACK_DOC ^ 0xFF; 16])
    .bind(FN)
    .bind(&payload)
    .bind(vec![0u8; 32])
    .bind(LOCAL_TIP)
    .execute(pool)
    .await
    .expect("ack doc");
    sqlx::query(
        "INSERT INTO offline_sessions(offline_session_id, fiscal_number, state, opened_at) \
         VALUES (?, ?, 'CLOSED', '2026-12-10T09:00:00Z')",
    )
    .bind(vec![0x5Au8; 16])
    .bind(FN)
    .execute(pool)
    .await
    .expect("offline session");
    sqlx::query(
        "INSERT INTO fiscal_documents(document_id, request_id, fiscal_number, lnd, doc_type, \
            state, backend_profile_id, transport_profile_id, fs_mode, business_ts, payload_json, \
            payload_sha256_canonical, unsigned_xml_sha256, offline_fiscal_no, offline_session_id, \
            total_sum_kop) \
         VALUES (?, ?, ?, 6, 'SELL', 'OFFLINE_LOCAL_ACK', 'b1', 't1', 'OFFLINE', \
            '2026-12-10T11:00:00Z', ?, ?, ?, 906, ?, 5000)",
    )
    .bind(vec![OFFLINE_DOC; 16])
    .bind(vec![OFFLINE_DOC ^ 0xFF; 16])
    .bind(FN)
    .bind(&payload)
    .bind(vec![0u8; 32])
    .bind(vec![0x77u8; 32])
    .bind(vec![0x5Au8; 16])
    .execute(pool)
    .await
    .expect("offline doc");
    for (doc, kind, content) in [
        (
            ACK_DOC,
            "PAYLOAD_XML",
            "<?xml version=\"1.0\"?><CHECK>ack</CHECK>",
        ),
        (ACK_DOC, "KVT1_RAW", "DPS-REPLY-BYTES-ack"),
        (
            OFFLINE_DOC,
            "PAYLOAD_XML",
            "<?xml version=\"1.0\"?><CHECK>offline</CHECK>",
        ),
    ] {
        sqlx::query("INSERT INTO document_files (document_id, kind, content) VALUES (?, ?, ?)")
            .bind(vec![doc; 16])
            .bind(kind)
            .bind(content.as_bytes())
            .execute(pool)
            .await
            .expect("document file");
    }
}

/// The fixture keys, except that [`PLAIN`]'s key does not load (only the primary's does).
struct PlainKeyFails;

#[async_trait]
impl prro::runtime::bindings::OperatorKeyLoader for PlainKeyFails {
    async fn load(
        &self,
        operator_id: &str,
        key_path: &std::path::Path,
        password: &[u8],
    ) -> Result<
        prro::services::write_path::stage_sign::SigningContext,
        prro::runtime::bindings::KeyLoadFailure,
    > {
        if operator_id == PLAIN {
            return Err(prro::runtime::bindings::KeyLoadFailure::Other(
                "scripted failure".into(),
            ));
        }
        prro::runtime::bindings::OperatorKeyLoader::load(
            &console_stand::FixtureLoader,
            operator_id,
            key_path,
            password,
        )
        .await
    }
}

async fn stand_with(timeout: Duration) -> Stand {
    stand_loaded(timeout, &console_stand::FixtureLoader).await
}

async fn stand_loaded(
    timeout: Duration,
    loader: &dyn prro::runtime::bindings::OperatorKeyLoader,
) -> Stand {
    let dir = tempfile::tempdir().expect("tempdir");
    let text = config_toml(dir.path());
    let cfg = AppConfig::from_toml(&text).expect("config");
    let app = App::boot(cfg.clone()).await.expect("boot");
    register(&app, FN, FiscalMode::Test).await;
    // A production register: "фіскальна" (operator wording 2026-12-12), never "бойова".
    register(&app, FN2, FiscalMode::Prod).await;
    prro::runtime::bootstrap::bootstrap_fn_defaults(app.db_secure(), FN)
        .await
        .expect("defaults");
    let key_file = dir.path().join("planted-key-file-9913.jks");
    std::fs::write(&key_file, PLANTED_KEY_CONTENT).unwrap();
    for (id, name) in [(PRIMARY, "Олена Основна"), (PLAIN, "Петро Звичайний")]
    {
        ops_repo::insert(
            app.db_secure(),
            &ops_repo::NewOperator {
                operator_id: id.into(),
                fiscal_number: FN.into(),
                name: name.into(),
                key_path: key_file.display().to_string(),
                key_pass_enc: Coding::encode(PLANTED_PASSWORD.as_bytes()).expect("encode"),
            },
        )
        .await
        .expect("cashier");
    }
    sqlx::query(
        "INSERT INTO node_state (fiscal_number, mode, shift_state, current_shift_id, next_lnd, \
         backend_profile_id, transport_profile_id) VALUES (?, 'ONLINE', 'CLOSED', NULL, 7, 'b', 't')",
    )
    .bind(FN)
    .execute(app.db())
    .await
    .expect("node_state");
    seed_documents(app.db()).await;

    let dps = Arc::new(SimDps::default());
    dps.script.lock().unwrap().tip = Some(LOCAL_TIP.into());
    let registry = BindingsRegistry::build_from_db(
        app.db_secure(),
        app.db(),
        dps.clone() as Arc<dyn DpsChannel>,
        loader,
    )
    .await
    .expect("registry")
    .with_main_endpoint(ENDPOINT);
    let handle = RegistryHandle::fixed(Arc::new(registry));
    let runner = Arc::new(ActionRunner::in_service(app.clone(), handle.clone()));
    let clock = Arc::new(TestClock(AtomicI64::new(inside_cert_window())));
    let state = AdminUiState::with_clock(
        app.db().clone(),
        app.db_secure().clone(),
        Some(handle),
        BOUND.parse().unwrap(),
        clock.clone(),
        10,
    )
    .with_settings(AdminSettings {
        config: cfg,
        keys_dir: dir.path().join("keys"),
        loader: Arc::new(console_stand::FixtureLoader),
        provider: Arc::new(prro::crypto::InProcessProvider::new()),
    })
    .with_actions(runner)
    .with_probe_timeout(timeout);
    let router = admin_ui::router(state);
    let (cookie, csrf) = sign_in_with_planted_pin(&router).await;
    Stand {
        dir,
        app,
        dps,
        clock,
        router,
        cookie,
        csrf,
    }
}

async fn stand() -> Stand {
    stand_with(Duration::from_secs(20)).await
}

/// Sign in with the factory PIN, change it to [`PLANTED_PIN`]: the new session and its CSRF.
async fn sign_in_with_planted_pin(router: &Router) -> (String, String) {
    let (cookie, csrf) = operator_actions_common::sign_in(router).await;
    let r = send(
        router,
        post(
            "/pin",
            Some(&cookie),
            &[
                ("csrf", &csrf),
                ("current", "2101"),
                ("new", PLANTED_PIN),
                ("confirm", PLANTED_PIN),
            ],
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let cookie = format!(
        "prro_admin={}",
        r.cookie_value("prro_admin").expect("new session")
    );
    let csrf = send(router, get("/pin", Some(&cookie))).await.csrf();
    (cookie, csrf)
}

/// Every stored value of the admin PIN's row (its salted hash among them), as text.
async fn stored_pin_values(secure: &SqlitePool) -> Vec<String> {
    use sqlx::{Column, Row};
    let rows = sqlx::query("SELECT * FROM ui_credentials")
        .fetch_all(secure)
        .await
        .expect("ui_credentials");
    let mut out = Vec::new();
    for row in rows {
        for (i, col) in row.columns().iter().enumerate() {
            if let Ok(s) = row.try_get::<String, _>(i) {
                if s.len() >= 16 {
                    out.push(s);
                }
            } else if let Ok(b) = row.try_get::<Vec<u8>, _>(i) {
                if b.len() >= 8 {
                    out.push(b.iter().map(|x| format!("{x:02x}")).collect());
                }
            }
            let _ = col.name();
        }
    }
    out
}

async fn report(s: &Stand) -> Resp {
    send(&s.router, get("/diahnostyka.txt", Some(&s.cookie))).await
}

async fn check(s: &Stand, fiscal_number: &str) -> Resp {
    send(
        &s.router,
        post(
            &format!("/diahnostyka/{fiscal_number}/dps"),
            Some(&s.cookie),
            &[("csrf", &s.csrf)],
        ),
    )
    .await
}

/// The text of the page's copy block, unescaped.
fn copy_block(html: &str) -> String {
    let start = html.find("<textarea id=\"zvit\"").expect("copy block");
    let open_end = html[start..].find('>').unwrap() + start + 1;
    let end = html[open_end..].find("</textarea>").unwrap() + open_end;
    html[open_end..end]
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&#96;", "`")
        .replace("&#61;", "=")
        .replace("&amp;", "&")
}

async fn audit_rows(pool: &SqlitePool) -> Vec<(Option<String>, String)> {
    sqlx::query_as(
        "SELECT actor, coalesce(event_payload_json, '') FROM audit_log \
         WHERE event_type = 'DPS_LIVE_CHECK' ORDER BY audit_id",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn set_mode(pool: &SqlitePool, mode: &str) {
    sqlx::query("UPDATE node_state SET mode = ? WHERE fiscal_number = ?")
        .bind(mode)
        .bind(FN)
        .execute(pool)
        .await
        .unwrap();
}

fn assert_has(text: &str, needle: &str) {
    assert!(text.contains(needle), "missing {needle:?} in:\n{text}");
}

// ───────────────────────────── the report ─────────────────────────────

#[tokio::test]
async fn the_report_renders_with_no_register() {
    let ui = admin_ui_common::ui().await;
    let cookie = admin_ui_common::login(&ui, "2101").await;
    let page = send(&ui.router, get("/diahnostyka", Some(&cookie))).await;
    assert_eq!(page.status, StatusCode::OK);
    let text = copy_block(&page.body);
    assert_has(&text, "ДІАГНОСТИКА ПРРО-ШЛЮЗУ");
    assert_has(&text, "Кас у шлюзі: 0");
    assert_has(
        &text,
        &format!("Програма: prro {}", env!("CARGO_PKG_VERSION")),
    );
    // A short report still gets a field of 12 lines plus 2 spare (the field is sized by the
    // report, 12 to 60 lines, plus 2).
    assert!(text.lines().count() < 12, "{text}");
    assert_has(&page.body, "readonly rows=\"14\"");
    // This admin page runs without the service: no live check to offer.
    assert_has(
        &page.body,
        "Перевірка недоступна: адмінку запущено без служби.",
    );
    // The overview links to it.
    let overview = send(&ui.router, get("/", Some(&cookie))).await;
    assert_has(&overview.body, "href=\"/diahnostyka\"");
}

#[tokio::test]
async fn the_report_carries_every_fact_and_no_secret() {
    let s = stand().await;
    let r = report(&s).await;
    assert_eq!(r.status, StatusCode::OK);
    let text = &r.body;
    for fact in [
        &format!("Програма: prro {}", env!("CARGO_PKG_VERSION")),
        "Службу запущено:",
        "Годинник ПК: перевірка годинника за ДПС з цією адмінкою не працює",
        "Резервні копії: невідомо",
        "Цілісність бази під час запуску: пройдена",
        &format!("Адмінка: {BOUND}"),
        &format!("  127.0.0.1:18556 — REST (HTTP) — каса {FN}, програма pos-diag"),
        "Кас у шлюзі: 2",
        &format!("== Каса {FN} (тестова) =="),
        "Назва: ТОВ Діагностика · Каса біля входу",
        "Адреса ДПС: https://dps.example.test:9443\n",
        "(ONLINE)",
        "Зміна: ",
        "(CLOSED)",
        "Офлайн-сесія: немає",
        "Не передано в ДПС (офлайн-документи): 1",
        "Вільних офлайн-кодів: 0",
        "Офлайн за місяць: ",
        &format!("Останній документ, прийнятий ДПС (за нашою базою): {LOCAL_TIP}"),
        "Утримані документи (чекають рішення людини): 0",
        "Документи на ручній звірці: 0",
        "Касири і ключі:",
        "  - Олена Основна (основний): ключ діє до ",
        "  - Петро Звичайний: ключ діє до ",
        "Остання критична подія: немає",
        "Перевірка зв'язку з ДПС: ще не виконувалась",
        &format!("== Каса {FN2} (фіскальна) =="),
        "Стан: каса ще не запускалась у цьому шлюзі",
        "Касири: не зареєстровано",
    ] {
        assert_has(text, fact);
    }
    let page = send(&s.router, get("/diahnostyka", Some(&s.cookie))).await;
    let mut secrets = vec![
        PLANTED_PASSWORD.to_string(),
        PLANTED_KEY_CONTENT.to_string(),
        "planted-key-file".to_string(),
        s.dir.path().display().to_string(),
        PLANTED_PIN.to_string(),
        "planted-secret".to_string(),
        "dps-user".to_string(),
        "planted-tok".to_string(),
        PRIMARY.to_string(),
        PLAIN.to_string(),
        PLANTED_ITEM.to_string(),
    ];
    let stored = stored_pin_values(s.app.db_secure()).await;
    assert!(!stored.is_empty(), "the changed PIN is stored");
    secrets.extend(stored);
    for secret in &secrets {
        assert!(!text.contains(secret.as_str()), "{secret:?} in the report");
        assert!(
            !page.body.contains(secret.as_str()),
            "{secret:?} on the page"
        );
    }
    // The register page links to it, and every page carries the version.
    let reg = send(&s.router, get(&format!("/kasa/{FN}"), Some(&s.cookie))).await;
    assert_has(&reg.body, &format!("href=\"/diahnostyka#kasa-{FN}\""));
    for path in ["/login", "/", "/diahnostyka", "/shliuz"] {
        let p = send(&s.router, get(path, Some(&s.cookie))).await;
        let p = if p.status == StatusCode::SEE_OTHER {
            send(&s.router, get("/login", None)).await
        } else {
            p
        };
        assert_has(
            &p.body,
            &format!(
                "<footer class=\"foot\">prro {} (",
                env!("CARGO_PKG_VERSION")
            ),
        );
    }
}

/// Each cashier's line names that cashier's OWN key: the primary's loaded key with its expiry,
/// the plain cashier whose key did not load as "not loaded" — never another cashier's key.
#[tokio::test]
async fn each_cashier_line_names_that_cashiers_own_key() {
    let s = stand_loaded(Duration::from_secs(20), &PlainKeyFails).await;
    let text = report(&s).await.body;
    assert_has(&text, "  - Олена Основна (основний): ключ діє до ");
    assert_has(&text, "  - Петро Звичайний: ключ не завантажено");
}

#[tokio::test]
async fn the_copy_block_is_the_text_report() {
    let s = stand().await;
    let page = send(&s.router, get("/diahnostyka", Some(&s.cookie))).await;
    assert_eq!(page.status, StatusCode::OK);
    assert_has(&page.body, "action=\"/diahnostyka.txt\"");
    assert_has(&page.body, ">Скопіювати</button>");
    let text = report(&s).await;
    assert_eq!(
        text.headers.get(header::CONTENT_TYPE).unwrap(),
        "text/plain; charset=utf-8"
    );
    assert_eq!(copy_block(&page.body), text.body);
}

// GROUNDING CANARY (to be removed): the report must be a pure function of the injected clock.
// Renders twice across a forced 61s wall-clock advance (so a minute flips): with the fix they
// are byte-identical; reverting diagnostics to the wall-clock `build_status` makes the
// "Офлайн за місяць" line move and the two disagree.
#[tokio::test]
async fn _zz_grounding_report_is_clock_deterministic() {
    let s = stand().await;
    let a = report(&s).await.body;
    tokio::time::sleep(Duration::from_secs(61)).await;
    let b = report(&s).await.body;
    assert_eq!(a, b, "the report must not move with the wall clock");
}

// ───────────────────────────── the live check ─────────────────────────────

#[tokio::test]
async fn a_live_check_with_all_good_says_so_and_sends_only_reads() {
    let s = stand().await;
    s.dps.script.lock().unwrap().operators = vec![listed("Олена Основна", false)];
    let r = check(&s, FN).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_has(&r.body, "усе гаразд");
    let text = report(&s).await.body;
    for line in [
        "Перевірка зв'язку з ДПС — ",
        "  Зв'язок з ДПС: є",
        "  Наші касири:\n    - Олена Основна (основний): у ДПС — касир",
        "  Стан каси в ДПС: зміна відкрита, онлайн",
        &format!("  Останній документ: у ДПС {LOCAL_TIP}, у нашій базі {LOCAL_TIP} — збігаються"),
        "    - Олена Основна (основний): у ДПС — касир; ключ дійсний, ще ",
        "    - Петро Звичайний: у ДПС — касир; ключ дійсний, ще ",
        "  Офлайн-коди: 0 вільних",
    ] {
        assert_has(&text, line);
    }
    // Only read requests reached the tax service.
    let calls = s.dps.calls();
    assert_eq!(
        calls,
        vec!["status_rro", "last_chk", "info_rro"],
        "{calls:?}"
    );
    // The audit row: who, how it ended.
    let rows = audit_rows(s.db()).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].0.as_deref(), Some("admin_ui"));
    let payload: serde_json::Value = serde_json::from_str(&rows[0].1).unwrap();
    assert_eq!(payload["outcome"], "done");
    assert_eq!(payload["reachable"], true);
    assert_eq!(payload["tip"], "in_sync");
    assert_eq!(payload["keys_not_listed"], 0);
    // Nothing in the ledger moved.
    let mode: String = sqlx::query_scalar("SELECT mode FROM node_state WHERE fiscal_number = ?")
        .bind(FN)
        .fetch_one(s.db())
        .await
        .unwrap();
    assert_eq!(mode, "ONLINE");
}

/// One answer of the three requests is enough to say the tax service is reachable: here only
/// `statusRro` answers and the other two fail on the connection — the page says "є" and names
/// what could not be read.
#[tokio::test]
async fn a_live_check_with_one_answer_says_the_tax_service_is_reachable() {
    let s = stand().await;
    s.dps.script.lock().unwrap().only_status_answers = true;
    let r = check(&s, FN).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let text = report(&s).await.body;
    assert_has(&text, "  Зв'язок з ДПС: є\n");
    assert_has(&text, "  Стан каси в ДПС: зміна відкрита, онлайн");
    assert_has(
        &text,
        "  Останній документ у ДПС: не вдалося прочитати — немає з'єднання з ДПС",
    );
    let payload: serde_json::Value = serde_json::from_str(&audit_rows(s.db()).await[0].1).unwrap();
    assert_eq!(payload["reachable"], true);
}

#[tokio::test]
async fn a_live_check_says_when_the_tax_service_is_unreachable() {
    let s = stand().await;
    s.dps.script.lock().unwrap().unreachable = true;
    let r = check(&s, FN).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_has(&r.body, "є проблеми");
    let text = report(&s).await.body;
    assert_has(
        &text,
        "  Зв'язок з ДПС: НЕМАЄ — ДПС не відповідає (немає з'єднання)",
    );
    assert_has(
        &text,
        "  Стан каси в ДПС: не вдалося прочитати — немає з'єднання з ДПС",
    );
    // The error's own text (it may name the address) stays in the service log.
    assert!(!text.contains("connection refused by the scripted"));
    let payload: serde_json::Value = serde_json::from_str(&audit_rows(s.db()).await[0].1).unwrap();
    assert_eq!(payload["reachable"], false);
}

#[tokio::test]
async fn a_live_check_says_when_the_last_documents_differ() {
    let s = stand().await;
    s.dps.script.lock().unwrap().tip = Some("7000000099".into());
    let r = check(&s, FN).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let text = report(&s).await.body;
    assert_has(
        &text,
        &format!("  Останній документ: НЕ ЗБІГАЄТЬСЯ — у ДПС 7000000099, у нашій базі {LOCAL_TIP}"),
    );
    let payload: serde_json::Value = serde_json::from_str(&audit_rows(s.db()).await[0].1).unwrap();
    assert_eq!(payload["tip"], "diverged");
}

#[tokio::test]
async fn a_live_check_says_when_a_cashier_is_not_registered() {
    let s = stand().await;
    s.dps.script.lock().unwrap().operators = vec![DpsOperator {
        serial: "0123456789ABCDEF".into(),
        status: 0,
        senior: true,
        isname: "Хтось Інший".into(),
    }];
    let r = check(&s, FN).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let text = report(&s).await.body;
    assert_has(
        &text,
        "    - Олена Основна (основний): у ДПС НЕ ЗАРЕЄСТРОВАНИЙ; ключ дійсний",
    );
    assert_has(&text, "    - Петро Звичайний: у ДПС НЕ ЗАРЕЄСТРОВАНИЙ");
    // Nothing about other people the tax service lists for the register: no name, no role,
    // no count (operator ruling 2026-12-12 — that list is for a future accountant view).
    for page in [&text, &r.body] {
        assert!(!page.contains("Хтось Інший"), "another person's name shown");
        assert!(
            !page.contains("старший касир"),
            "another person's role shown"
        );
        assert!(
            !page.contains("Касири каси в ДПС"),
            "the list is summarised"
        );
    }
    let payload: serde_json::Value = serde_json::from_str(&audit_rows(s.db()).await[0].1).unwrap();
    assert_eq!(payload["keys_not_listed"], 2);
}

/// The cooldown says how long is left: the whole 30 s right after a check, 20 s ten seconds
/// later.
#[tokio::test]
async fn the_cooldown_says_how_long_is_left() {
    let s = stand().await;
    assert_eq!(check(&s, FN).await.status, StatusCode::OK);
    let at_once = check(&s, FN).await;
    assert_eq!(at_once.status, StatusCode::TOO_MANY_REQUESTS);
    assert_has(&at_once.body, "Спробуйте за 30 с.");
    s.clock.advance_secs(10);
    let later = check(&s, FN).await;
    assert_eq!(later.status, StatusCode::TOO_MANY_REQUESTS);
    assert_has(&later.body, "Спробуйте за 20 с.");
}

#[tokio::test]
async fn a_second_live_check_within_the_cooldown_is_refused() {
    let s = stand().await;
    assert_eq!(check(&s, FN).await.status, StatusCode::OK);
    let calls = s.dps.calls().len();
    s.clock.advance_secs(29);
    let again = check(&s, FN).await;
    assert_eq!(
        again.status,
        StatusCode::TOO_MANY_REQUESTS,
        "{}",
        again.body
    );
    assert_has(&again.body, "не частіше ніж раз на 30 с");
    assert_has(&again.body, "Спробуйте за 1 с.");
    assert_eq!(s.dps.calls().len(), calls, "nothing was sent");
    assert_eq!(audit_rows(s.db()).await.len(), 1);
    // Another register has its own cooldown (FN2 has no key — refused for that, not the time).
    let other = check(&s, FN2).await;
    assert_has(&other.body, "ключ каси не завантажено");
    s.clock.advance_secs(1);
    assert_eq!(check(&s, FN).await.status, StatusCode::OK);
    assert_eq!(s.dps.calls().len(), calls * 2);
}

#[tokio::test]
async fn a_live_check_is_refused_while_the_register_is_moving_or_sending() {
    let s = stand().await;
    set_mode(s.db(), "GOING_ONLINE").await;
    let r = check(&s, FN).await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.body);
    assert_has(&r.body, "каса зараз переходить в онлайн");
    set_mode(s.db(), "GOING_OFFLINE").await;
    assert_has(&check(&s, FN).await.body, "каса зараз переходить в офлайн");
    set_mode(s.db(), "ONLINE").await;
    sqlx::query(
        "INSERT INTO fiscal_documents(document_id, request_id, fiscal_number, lnd, doc_type, \
            state, backend_profile_id, transport_profile_id, fs_mode, business_ts, payload_json, \
            payload_sha256_canonical, unsigned_xml_sha256, total_sum_kop) \
         VALUES (?, ?, ?, 8, 'SELL', 'SENDING', 'b1', 't1', 'ONLINE', '2026-12-10T12:00:00Z', \
            '{}', ?, ?, 100)",
    )
    .bind(vec![0x61u8; 16])
    .bind(vec![0x9Eu8; 16])
    .bind(FN)
    .bind(vec![0u8; 32])
    .bind(vec![0x78u8; 32])
    .execute(s.db())
    .await
    .unwrap();
    let r = check(&s, FN).await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.body);
    assert_has(&r.body, "документ каси саме відправляється в ДПС");
    // Nothing was sent, and the refusals did not start the cooldown.
    assert!(s.dps.calls().is_empty(), "{:?}", s.dps.calls());
    let rows = audit_rows(s.db()).await;
    assert_eq!(rows.len(), 3, "each refusal is recorded: {rows:?}");
    assert!(rows
        .iter()
        .all(|(_, p)| p.contains("\"outcome\":\"refused\"")));
    sqlx::query("DELETE FROM fiscal_documents WHERE document_id = ?")
        .bind(vec![0x61u8; 16])
        .execute(s.db())
        .await
        .unwrap();
    assert_eq!(check(&s, FN).await.status, StatusCode::OK);
}

#[tokio::test]
async fn a_live_check_is_refused_while_a_document_is_held() {
    let s = stand().await;
    operator_actions_common::seed_pending(s.db()).await;
    let r = check(&s, FN).await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.body);
    assert_has(&r.body, "у каси є утримані документи (1)");
    assert_has(&r.body, "Обслуговування → Перевірити в ДПС");
    assert!(s.dps.calls().is_empty(), "{:?}", s.dps.calls());
    let text = report(&s).await.body;
    assert_has(&text, "Утримані документи (чекають рішення людини): 1");
    assert_has(&text, "(STOP_MODE)");
}

#[tokio::test]
async fn a_live_check_gives_up_after_its_time_limit() {
    let s = stand_with(Duration::from_millis(300)).await;
    s.dps.script.lock().unwrap().hang = true;
    let started = std::time::Instant::now();
    let r = check(&s, FN).await;
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_has(&r.body, "ДПС не відповіла за 1 с");
    assert_has(&report(&s).await.body, "  ДПС не відповіла за 1 с");
    let payload: serde_json::Value = serde_json::from_str(&audit_rows(s.db()).await[0].1).unwrap();
    assert_eq!(payload["outcome"], "timeout");
}

/// The check takes the register's write lease: while a writer of the register (a sale) holds
/// it, the check waits — nothing reaches the tax service — and gives up at its time limit.
#[tokio::test]
async fn a_live_check_waits_for_the_registers_lease() {
    let s = stand_with(Duration::from_millis(300)).await;
    let sale = s.app.acquire_fn_gate(FN).await;
    let r = check(&s, FN).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_has(&r.body, "ДПС не відповіла за 1 с");
    assert!(s.dps.calls().is_empty(), "{:?}", s.dps.calls());
    drop(sale);
    // The lease is free again: the next check (after the cooldown) runs.
    s.clock.advance_secs(30);
    assert_eq!(check(&s, FN).await.status, StatusCode::OK);
    assert_eq!(s.dps.calls(), vec!["status_rro", "last_chk", "info_rro"]);
}

// ───────────────────────────── the session ─────────────────────────────

#[tokio::test]
async fn nothing_is_served_without_a_session() {
    let s = stand().await;
    for path in [
        "/diahnostyka".to_string(),
        "/diahnostyka.txt".to_string(),
        format!("/kasa/{FN}/chek/{}/xml", hex(ACK_DOC)),
        format!("/kasa/{FN}/chek/{}/kvytantsiia", hex(ACK_DOC)),
    ] {
        let r = send(&s.router, get(&path, None)).await;
        assert_eq!(r.status, StatusCode::SEE_OTHER, "{path}");
        assert_eq!(r.location(), Some("/login"), "{path}");
        assert!(!r.body.contains("ДІАГНОСТИКА") && !r.body.contains("<CHECK>"));
    }
    let r = send(
        &s.router,
        post(
            &format!("/diahnostyka/{FN}/dps"),
            None,
            &[("csrf", &s.csrf)],
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    let r = send(
        &s.router,
        post(
            &format!("/diahnostyka/{FN}/dps"),
            Some(&s.cookie),
            &[("csrf", "forged")],
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert!(s.dps.calls().is_empty());
    assert!(audit_rows(s.db()).await.is_empty());
}

// ───────────────────────────── the receipt's files ─────────────────────────────

fn hex(b: u8) -> String {
    format!("{b:02x}").repeat(16)
}

#[tokio::test]
async fn a_receipt_offers_its_xml_and_the_tax_service_reply() {
    let s = stand().await;
    let page = send(
        &s.router,
        get(
            &format!("/kasa/{FN}/chek/{}", hex(ACK_DOC)),
            Some(&s.cookie),
        ),
    )
    .await;
    assert_eq!(page.status, StatusCode::OK);
    assert_has(
        &page.body,
        &format!("href=\"/kasa/{FN}/chek/{}/xml\"", hex(ACK_DOC)),
    );
    assert_has(
        &page.body,
        &format!("href=\"/kasa/{FN}/chek/{}/kvytantsiia\"", hex(ACK_DOC)),
    );
    let xml = send(
        &s.router,
        get(
            &format!("/kasa/{FN}/chek/{}/xml", hex(ACK_DOC)),
            Some(&s.cookie),
        ),
    )
    .await;
    assert_eq!(xml.status, StatusCode::OK);
    assert_eq!(
        xml.headers.get(header::CONTENT_TYPE).unwrap(),
        "application/xml"
    );
    assert_eq!(
        xml.headers.get(header::CONTENT_DISPOSITION).unwrap(),
        &format!("attachment; filename=\"dokument-{FN}-5.xml\"")
    );
    assert_eq!(xml.body, "<?xml version=\"1.0\"?><CHECK>ack</CHECK>");
    let reply = send(
        &s.router,
        get(
            &format!("/kasa/{FN}/chek/{}/kvytantsiia", hex(ACK_DOC)),
            Some(&s.cookie),
        ),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(
        reply.headers.get(header::CONTENT_TYPE).unwrap(),
        "application/pkcs7-signature"
    );
    assert_eq!(
        reply.headers.get(header::CONTENT_DISPOSITION).unwrap(),
        &format!("attachment; filename=\"kvytantsiia-{FN}-5.p7s\"")
    );
    assert_eq!(reply.body, "DPS-REPLY-BYTES-ack");
    // Another file name is not served.
    let other = send(
        &s.router,
        get(
            &format!("/kasa/{FN}/chek/{}/SIGNED_XML", hex(ACK_DOC)),
            Some(&s.cookie),
        ),
    )
    .await;
    assert_eq!(other.status, StatusCode::NOT_FOUND);
    // Another register's path does not reach this register's document.
    let foreign = send(
        &s.router,
        get(
            &format!("/kasa/{FN2}/chek/{}/xml", hex(ACK_DOC)),
            Some(&s.cookie),
        ),
    )
    .await;
    assert_eq!(foreign.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn an_offline_receipt_not_yet_delivered_has_its_xml_but_no_reply() {
    let s = stand().await;
    let page = send(
        &s.router,
        get(
            &format!("/kasa/{FN}/chek/{}", hex(OFFLINE_DOC)),
            Some(&s.cookie),
        ),
    )
    .await;
    assert_eq!(page.status, StatusCode::OK);
    assert_has(
        &page.body,
        &format!("href=\"/kasa/{FN}/chek/{}/xml\"", hex(OFFLINE_DOC)),
    );
    assert!(!page.body.contains("/kvytantsiia\""));
    assert_has(
        &page.body,
        "офлайн-документ ще не передано в ДПС — квитанції поки немає",
    );
    let reply = send(
        &s.router,
        get(
            &format!("/kasa/{FN}/chek/{}/kvytantsiia", hex(OFFLINE_DOC)),
            Some(&s.cookie),
        ),
    )
    .await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    assert_has(&reply.body, "ще не передано в ДПС");
    let xml = send(
        &s.router,
        get(
            &format!("/kasa/{FN}/chek/{}/xml", hex(OFFLINE_DOC)),
            Some(&s.cookie),
        ),
    )
    .await;
    assert_eq!(xml.status, StatusCode::OK);
    assert_eq!(xml.body, "<?xml version=\"1.0\"?><CHECK>offline</CHECK>");
}
