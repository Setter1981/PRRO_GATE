//! «Нова каса» as three screens (`admin_ui::new_register`): «1 Ключ — 2 Каса — 3 Перевірка».
//! The key first — a known one or a new one, opened and refused on the first screen when it
//! cannot be used; the registers the tax service lists for it (closed ones left out, ones already
//! here apart), or the register typed in when the tax service may not be asked, is silent, or
//! names none; one review; the register added by `add-fn`'s function and its cashier by
//! `add-operator`'s — or the register added and the cashier refused, said plainly. A new key's
//! password lives in the server's memory only (never a page, a log, an audit row); an uploaded
//! key file is written only by «Додати касу». The draft is the session's own, lives 15 minutes,
//! and goes with sign-out and completion. The old flat form stays, folded, and still adds.
//!
//! Through the real router, the service's own key loader, real migrated databases; the key
//! containers are built by the harness (JKS) or are the repository's loadable test key. Nothing
//! here reaches the tax service or a CA: the command API is a local stub (or a closed local
//! port), the fiscal address is under `.invalid` and never dialled, and the CA is a provider that
//! answers nothing. All names and numbers are invented.

mod admin_ui_common;
mod admin_ui_write_common;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::http::{header, StatusCode};
use axum::Router;
use chrono::{DateTime, TimeZone, Utc};
use prro::admin_ui::{self, AdminSettings, AdminUiState};
use prro::config::AppConfig;
use prro::crypto::{
    CertDer, CryptoError, CryptoProvider, DstuVerifyResult, FetchKind, SignCmsRequest,
    SignedCmsBytes, SigningSession,
};
use prro::db::repositories::operators::{self, NewOperator};
use prro::db::{open_pool, open_secure_pool};
use prro::runtime::bindings::{KeyLoadFailure, OperatorKeyLoader};
use prro::runtime::clock_check::{check_once, ClockCheck};
use prro::runtime::coding::Coding;
use prro::services::time_budget::Clock;
use prro::services::write_path::stage_sign::SigningContext;
use prro::transports::dps_cmd::{
    CommandClientSettings, UnsignedCommandClient, NOT_SUPPORTED_IN_DEMO,
};
use sqlx::SqlitePool;
use tokio::sync::Notify;
use tower::ServiceExt;
use wiremock::matchers::any;
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use admin_ui_common::{get, post, post_with, send, visible_text, Resp};
use admin_ui_write_common::{
    audit_after, audit_rows, certificate_for, config_toml, jks, multipart, param_d, sign_in,
    ADDRESS_SECRET,
};

/// The repository's loadable test key (a cashier's key the gateway already knows).
const TEST_KEY: &[u8] = include_bytes!("../../prro_crypto/tests/fixtures/test_key40a0.pfx");
const TEST_CERT: &[u8] = include_bytes!("../../prro_crypto/tests/fixtures/test_key40a0.cer");
const KNOWN_PASSWORD: &str = "password";

/// A new key's password.
const PASSWORD: &str = "Nk-Pass-71304";
/// The new key's holder, as its certificate names him.
const HOLDER: &str = "Марко Касирчук";
/// His tax number (`TINUA-…` in the certificate).
const TIN: &str = "2905117321";

/// A production register of the gateway (its cashier's key is a production key).
const PROD_FN: &str = "4000000001";
/// A test register of the gateway (its cashier's key serves test registers only).
const TEST_FN: &str = "4000000002";

/// The certificate validity the tests use, as UTCTime.
const FROM: &[u8] = b"170714024000Z";
const UNTIL: &[u8] = b"491231235959Z";

fn now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 1, 10, 0, 0).unwrap()
}

// ── the clock, the CA ────────────────────────────────────────────────────────────────────────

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
            .unwrap()
    }
}

/// A CA that never answers (nothing goes to the network); it counts the questions.
#[derive(Default)]
struct SilentCa(Mutex<usize>);

#[async_trait]
impl CryptoProvider for SilentCa {
    async fn sign_cms_detached(
        &self,
        _: SignCmsRequest<'_>,
    ) -> Result<SignedCmsBytes, CryptoError> {
        panic!("the admin page must not sign through the provider")
    }
    async fn verify_dstu(
        &self,
        _: &[u8],
        _: &[u8],
        _: &[u8],
    ) -> Result<DstuVerifyResult, CryptoError> {
        panic!("the admin page must not verify")
    }
    async fn unwrap_envelope(
        &self,
        _: &[u8],
        _: &[u8],
        _: &SigningSession,
    ) -> Result<Vec<u8>, CryptoError> {
        panic!("the admin page must not decrypt")
    }
    async fn fetch_cert_by_ski(
        &self,
        _: &[String],
        _: &[u8; 32],
        _: Duration,
    ) -> Result<CertDer, CryptoError> {
        *self.0.lock().unwrap() += 1;
        Err(CryptoError::CertFetch {
            reason: FetchKind::AllUrlsFailed,
        })
    }
}

// ── the keys ─────────────────────────────────────────────────────────────────────────────────

fn tlv(tag: u8, content: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    let n = content.len();
    if n < 0x80 {
        out.push(u8::try_from(n).unwrap());
    } else if n < 0x100 {
        out.extend([0x81, u8::try_from(n).unwrap()]);
    } else {
        out.extend([0x82, u8::try_from(n >> 8).unwrap(), (n & 0xff) as u8]);
    }
    out.extend_from_slice(content);
    out
}

/// (header length, content length) of the DER element `der` starts with.
fn header_of(der: &[u8]) -> (usize, usize) {
    let first = der[1];
    if first < 0x80 {
        return (2, usize::from(first));
    }
    let n = usize::from(first & 0x7f);
    let len = der[2..2 + n]
        .iter()
        .fold(0usize, |acc, b| (acc << 8) | usize::from(*b));
    (2 + n, len)
}

/// The elements of the constructed DER element `der`, each whole.
fn elements(der: &[u8]) -> Vec<Vec<u8>> {
    let (header, len) = header_of(der);
    let mut out = Vec::new();
    let mut at = header;
    while at < header + len {
        let (h, l) = header_of(&der[at..]);
        out.push(der[at..at + h + l].to_vec());
        at += h + l;
    }
    out
}

/// The harness's signing certificate re-issued, as it were, to [`HOLDER`] (and, given `tin`,
/// naming his tax number), valid `from` – `until`. Nothing is signed again: the loader reads a
/// certificate, it does not verify it.
fn certificate(tin: Option<&str>, from: &[u8], until: &[u8]) -> Vec<u8> {
    let cert = certificate_for(&param_d());
    let parts = elements(&cert);
    // version, serial number, signature algorithm, issuer, VALIDITY, SUBJECT, key, extensions
    let mut tbs = elements(&parts[0]);
    tbs[4] = tlv(0x30, &[tlv(0x17, from), tlv(0x17, until)].concat());
    let rdn = |oid: &[u8], value: &str| {
        tlv(
            0x31,
            &tlv(
                0x30,
                &[tlv(0x06, oid), tlv(0x0c, value.as_bytes())].concat(),
            ),
        )
    };
    let mut subject = rdn(&[0x55, 0x04, 0x03], HOLDER);
    if let Some(tin) = tin {
        subject.extend(rdn(&[0x55, 0x04, 0x05], &format!("TINUA-{tin}")));
    }
    tbs[5] = tlv(0x30, &subject);
    tlv(
        0x30,
        &[tlv(0x30, &tbs.concat()), parts[1].clone(), parts[2].clone()].concat(),
    )
}

/// A key container whose certificate is [`certificate`]`(tin, from, until)`.
fn key_file(tin: Option<&str>, from: &[u8], until: &[u8]) -> Vec<u8> {
    jks(&param_d(), PASSWORD, &[certificate(tin, from, until)])
}

/// The new key the tests give: issued to [`HOLDER`], naming [`TIN`], valid till 2049.
fn new_key() -> Vec<u8> {
    key_file(Some(TIN), FROM, UNTIL)
}

#[test]
fn the_test_certificates_say_what_the_tests_take_them_to_say() {
    let named = certificate(Some(TIN), FROM, UNTIL);
    assert_eq!(
        prro::cashier_keys::cert_person_tax_number(&named).as_deref(),
        Some(TIN)
    );
    assert_eq!(
        prro::cashier_keys::cert_person_tax_number(&certificate(None, FROM, UNTIL)),
        None
    );
}

// ── the tax service's stub ───────────────────────────────────────────────────────────────────

const OBJECTS: &str = r#"{
  "UID": "c0ffee",
  "TaxObjects": [{
    "Tin": "12345678", "Ipn": "123456789012", "OrgName": "ТОВ \"Ромашка\"",
    "Name": "Магазин №1", "Address": "м. Київ, вул. Тестова, 1", "TaxObjId": 7,
    "TransactionsRegistrars": [
      {"NumFiscal": 4000000011, "NumLocal": 1, "Name": "Каса 1", "Closed": false, "Testing": false},
      {"NumFiscal": "4000000012", "NumLocal": 2, "Name": "Каса 2", "Closed": false, "Testing": true},
      {"NumFiscal": 4000000013, "NumLocal": 3, "Name": "Каса 3", "Closed": true},
      {"NumFiscal": 4000000014, "NumLocal": 4, "Name": "Каса 4"},
      {"NumFiscal": 4000000001, "NumLocal": 5, "Name": "Каса шлюзу", "Closed": false, "Testing": false}
    ]
  }]
}"#;

/// `n` open registers, odd ones on Шевченка street, even ones on Франка street.
fn many(n: u32) -> String {
    let rows: Vec<String> = (1..=n)
        .map(|i| {
            format!(
                r#"{{"NumFiscal": {}, "NumLocal": {i}, "Name": "Каса {i}", "Closed": false}}"#,
                4_000_000_100u64 + u64::from(i)
            )
        })
        .collect();
    let objects: Vec<String> = (1..=n)
        .map(|i| {
            let street = if i % 2 == 1 { "Шевченка" } else { "Франка" };
            format!(
                r#"{{"Tin": "12345678", "Name": "Точка {i}", "Address": "м. Київ, вул. {street}, {i}", "TransactionsRegistrars": [{}]}}"#,
                rows[(i - 1) as usize]
            )
        })
        .collect();
    format!(
        r#"{{"UID": "c0ffee", "TaxObjects": [{}]}}"#,
        objects.join(",")
    )
}

#[derive(Clone)]
enum Answer {
    Objects(String),
    Status(u16),
}

struct Stub(Answer);

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

impl Respond for Stub {
    fn respond(&self, req: &Request) -> ResponseTemplate {
        match &self.0 {
            Answer::Status(code) => ResponseTemplate::new(*code),
            Answer::Objects(body) if contains(&req.body, b"Objects") => {
                ResponseTemplate::new(200).set_body_string(body.clone())
            }
            Answer::Objects(_) => ResponseTemplate::new(400).set_body_string("unknown command"),
        }
    }
}

// ── the stand ────────────────────────────────────────────────────────────────────────────────

#[derive(Clone, Copy)]
enum CommandUrl {
    Stub,
    ClosedPort,
    None,
}

struct Stand {
    dir: tempfile::TempDir,
    main: SqlitePool,
    secure: SqlitePool,
    clock: Arc<TestClock>,
    ca: Arc<SilentCa>,
    state: AdminUiState,
    router: Router,
    stub: MockServer,
    cookie: String,
    csrf: String,
    keys_dir: PathBuf,
}

async fn register(main: &SqlitePool, fiscal_number: &str, mode: &str) {
    sqlx::query(
        "INSERT INTO fiscal_number_config(fiscal_number, tax_number, fiscal_mode) \
         VALUES (?, '12345678', ?)",
    )
    .bind(fiscal_number)
    .bind(mode)
    .execute(main)
    .await
    .unwrap();
}

/// A cashier of `fiscal_number` with its own copy of the test key at `keys/<file>.pfx`.
async fn known_cashier(
    secure: &SqlitePool,
    dir: &Path,
    fiscal_number: &str,
    name: &str,
    file: &str,
) {
    let keys = dir.join("keys");
    std::fs::create_dir_all(&keys).unwrap();
    let key = keys.join(format!("{file}.pfx"));
    std::fs::write(&key, TEST_KEY).unwrap();
    std::fs::write(keys.join(format!("{file}.cer")), TEST_CERT).unwrap();
    operators::insert(
        secure,
        &NewOperator {
            operator_id: "1111111111".into(),
            fiscal_number: fiscal_number.into(),
            name: name.into(),
            key_path: key.display().to_string(),
            key_pass_enc: Coding::encode(KNOWN_PASSWORD.as_bytes()).unwrap(),
        },
    )
    .await
    .unwrap();
}

async fn stand(url: CommandUrl) -> Stand {
    stand_with(url, Answer::Objects(OBJECTS.to_string())).await
}

async fn stand_with(url: CommandUrl, answer: Answer) -> Stand {
    stand_full(url, answer, Fiscal::Production).await
}

/// What the stand's config gives as the main (fiscal) tax-service address.
#[derive(Clone, Copy)]
enum Fiscal {
    /// A production address ([`FISCAL_SERVER`]).
    Production,
    /// None at all.
    Missing,
    /// The demo address ([`DEMO_SERVER`]) — a gateway set up for the test server only.
    Demo,
    /// A production address — and, as the test mode's address, one that is no test server
    /// ([`WRONG_TEST_SERVER`]): only the fiscal mode can work.
    WrongTestAddress,
}

/// A "test" address of the stand's config that is no test server — never dialled.
const WRONG_TEST_SERVER: &str = "dps-test.example.invalid:9443";

/// The fiscal (production) tax-service address of the stand's config — never dialled.
const FISCAL_SERVER: &str = "dps.example.invalid:9443";
/// The demo (test) tax-service address of the stand's config: a loopback simulator's —
/// never dialled.
const DEMO_SERVER: &str = "127.0.0.1:19443";
/// How the flow names the fiscal mode with the stand's config.
const FISCAL_WORDS: &str = "фіскальна (dps.example.invalid:9443)";
/// How the flow names the test mode with the stand's config.
const TEST_WORDS: &str = "тестова — демо (127.0.0.1:19443)";

/// A stand whose config's main tax-service address is `fiscal`.
async fn stand_full(url: CommandUrl, answer: Answer, fiscal: Fiscal) -> Stand {
    stand_loaded(
        url,
        answer,
        fiscal,
        Arc::new(prro::runtime::key_loader::JksOperatorKeyLoader),
        None,
    )
    .await
}

/// [`stand_full`] with `loader` as the page's key loader and, when given, `check` as the PC-clock
/// check the page reads.
async fn stand_loaded(
    url: CommandUrl,
    answer: Answer,
    fiscal: Fiscal,
    loader: Arc<dyn OperatorKeyLoader>,
    check: Option<ClockCheck>,
) -> Stand {
    let dir = tempfile::tempdir().unwrap();
    let stub = MockServer::start().await;
    Mock::given(any())
        .respond_with(Stub(answer))
        .mount(&stub)
        .await;
    let mut cfg = AppConfig::from_toml(&config_toml(dir.path())).unwrap();
    cfg.supervisor.dps.test_endpoint = Some(format!("https://{DEMO_SERVER}"));
    match fiscal {
        Fiscal::Production => {}
        Fiscal::Missing => cfg.supervisor.dps.endpoint = None,
        Fiscal::Demo => cfg.supervisor.dps.endpoint = Some(format!("https://{DEMO_SERVER}")),
        Fiscal::WrongTestAddress => {
            cfg.supervisor.dps.test_endpoint = Some(format!("https://{WRONG_TEST_SERVER}"))
        }
    }
    cfg.supervisor.dps.command_url = match url {
        CommandUrl::Stub => Some(format!("{}/fs/cmd", stub.uri())),
        CommandUrl::ClosedPort => {
            let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = closed.local_addr().unwrap().port();
            drop(closed);
            Some(format!("http://127.0.0.1:{port}/fs/cmd"))
        }
        CommandUrl::None => None,
    };
    let main = open_pool(&cfg.database.db_path).await.unwrap();
    let secure = open_secure_pool(&cfg.database.secure_db_path)
        .await
        .unwrap();
    register(&main, PROD_FN, "prod").await;
    register(&main, TEST_FN, "test").await;
    known_cashier(&secure, dir.path(), PROD_FN, "Олена Бойова", "prod").await;
    known_cashier(&secure, dir.path(), TEST_FN, "Тарас Демо", "demo").await;
    let clock = Arc::new(TestClock(AtomicI64::new(now().timestamp())));
    let ca = Arc::new(SilentCa::default());
    let keys_dir = admin_ui::keys_dir_for(&cfg);
    let settings = AdminSettings {
        keys_dir: keys_dir.clone(),
        config: cfg,
        loader,
        provider: ca.clone(),
    };
    let state = AdminUiState::with_clock(
        main.clone(),
        secure.clone(),
        None,
        admin_ui_common::BOUND.parse().unwrap(),
        clock.clone(),
        10,
    )
    .with_settings(settings);
    let state = match check {
        Some(check) => state.with_clock_check(check),
        None => state,
    };
    let router = admin_ui::router(state.clone());
    let (cookie, csrf) = sign_in(&router).await;
    Stand {
        dir,
        main,
        secure,
        clock,
        ca,
        state,
        router,
        stub,
        cookie,
        csrf,
        keys_dir,
    }
}

/// The draft id of a redirect.
fn draft_of(r: &Resp) -> String {
    let at = r.location().expect("a redirect");
    at.split("d=").nth(1).expect("a draft id").to_string()
}

fn urlencode(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

impl Stand {
    async fn page(&self, path: &str) -> Resp {
        send(&self.router, get(path, Some(&self.cookie))).await
    }

    /// Follow a redirect.
    async fn follow(&self, r: &Resp) -> Resp {
        assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
        self.page(r.location().unwrap()).await
    }

    /// The `key` value the first screen offers for the cashier named `name`.
    async fn key_of(&self, name: &str) -> String {
        let page = self.page("/nova-kasa").await;
        let at = page.body.find(name).expect("the cashier is offered");
        let marker = "<option value=\"";
        let start = page.body[..at].rfind(marker).unwrap() + marker.len();
        let end = page.body[start..].find('"').unwrap() + start;
        page.body[start..end].to_string()
    }

    /// The first screen's POST as session `(cookie, csrf)`.
    async fn first_as(
        &self,
        cookie: &str,
        csrf: &str,
        fields: &[(&str, &str)],
        file: Option<(&str, &[u8])>,
    ) -> Resp {
        let mut all = vec![("csrf", csrf)];
        all.extend_from_slice(fields);
        send(
            &self.router,
            multipart(
                "/nova-kasa/klyuch",
                Some(cookie),
                &all,
                file.map(|(name, data)| ("key_file", name, data)),
            ),
        )
        .await
    }

    async fn first(&self, fields: &[(&str, &str)], file: Option<(&str, &[u8])>) -> Resp {
        self.first_as(&self.cookie, &self.csrf, fields, file).await
    }

    /// A form of the second or third screen for draft `d`.
    async fn form(&self, path: &str, d: &str, fields: &[(&str, &str)]) -> Resp {
        let mut all = vec![("csrf", self.csrf.as_str()), ("d", d)];
        all.extend_from_slice(fields);
        send(&self.router, post(path, Some(&self.cookie), &all)).await
    }

    async fn requests(&self) -> Vec<Request> {
        self.stub.received_requests().await.unwrap()
    }

    async fn registers(&self) -> Vec<(String, String)> {
        sqlx::query_as(
            "SELECT fiscal_number, fiscal_mode FROM fiscal_number_config ORDER BY fiscal_number",
        )
        .fetch_all(&self.main)
        .await
        .unwrap()
    }

    /// (operator_id, key_path, key_pass_enc) of the cashiers of `fiscal_number`.
    async fn cashiers(&self, fiscal_number: &str) -> Vec<(String, String, Vec<u8>)> {
        sqlx::query_as(
            "SELECT operator_id, key_path, key_pass_enc FROM operators WHERE fiscal_number = ? \
             ORDER BY rowid",
        )
        .bind(fiscal_number)
        .fetch_all(&self.secure)
        .await
        .unwrap()
    }
}

const REVIEW_FIELDS: [(&str, &str); 3] = [
    ("offline_enabled", "1"),
    ("min_offline_codes", "0"),
    ("max_offline_codes", "0"),
];

/// The part of a page inside the flow's column, without the old form folded under it.
fn flow_part(body: &str) -> &str {
    let start = body
        .find("<div class=\"flow\">")
        .expect("the flow's column");
    let end = body.find("class=\"flow-old\"").unwrap_or(body.len());
    &body[start..end]
}

/// How many primary buttons (no class) the flow's part of a page has.
fn primary_buttons(body: &str) -> usize {
    flow_part(body).matches("<button type=\"submit\">").count()
}

/// Everything the service logs while a guard is held (TRACE and up), as text.
#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Captured {
    fn install(&self) -> tracing::dispatcher::DefaultGuard {
        let me = self.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_writer(move || me.clone())
            .finish();
        tracing::dispatcher::set_default(&tracing::Dispatch::new(subscriber))
    }
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

// ── the whole way ────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_known_key_lists_its_registers_and_the_register_is_added_with_its_cashier() {
    let s = stand(CommandUrl::Stub).await;
    let entry = s.page("/nova-kasa").await;
    assert_eq!(entry.status, StatusCode::OK, "{}", entry.body);
    let text = visible_text(&entry.body);
    for step in ["<b>1</b> Ключ", "<b>2</b> Каса", "<b>3</b> Перевірка"] {
        assert!(entry.body.contains(step), "{step}: {}", entry.body);
    }
    for shown in [
        "Що має бути зроблено заздалегідь",
        "1-ПРРО",
        "5-ПРРО",
        "Ключ касира зареєстровано в податковій (форма № 5-ПРРО).",
        "1–2 години",
        "Завантажити дані з ДПС",
        "Ввести дані каси вручну",
        "Ввести все вручну (стара форма)",
    ] {
        assert!(text.contains(shown), "{shown}: {text}");
    }
    assert!(
        !text.contains("Налаштування шлюзу:"),
        "all is well: no check block"
    );
    assert_eq!(primary_buttons(&entry.body), 1, "{}", entry.body);
    assert!(
        !flow_part(&entry.body).contains(" required"),
        "no silent browser refocus"
    );
    assert!(
        !flow_part(&entry.body).contains("name=\"key_path\""),
        "a new key comes only as a file"
    );
    assert!(
        s.requests().await.is_empty(),
        "opening the page asks nothing"
    );

    let key = s.key_of("Олена Бойова").await;
    let r = s
        .first(&[("key", &key), ("fiscal_mode", "prod")], None)
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert!(r.location().unwrap().starts_with("/nova-kasa/kasa?d="));
    let d = draft_of(&r);
    assert_eq!(
        s.requests().await.len(),
        1,
        "the key's registers, asked once"
    );

    let list = s.follow(&r).await;
    assert_eq!(list.status, StatusCode::OK, "{}", list.body);
    let text = visible_text(&list.body);
    assert!(
        text.contains("Very Much CA"),
        "what the certificate says: {text}"
    );
    for offered in ["4000000011", "4000000012", "4000000014"] {
        assert!(
            list.body
                .contains(&format!("name=\"fn\" value=\"{offered}\"")),
            "{offered}: {}",
            list.body
        );
    }
    assert!(
        !text.contains("4000000013"),
        "a closed register is left out"
    );
    assert!(
        !list.body.contains("name=\"fn\" value=\"4000000001\""),
        "already here: not offered"
    );
    let apart = &list.body[list.body.find("Вже додані").expect("listed apart")..];
    assert!(visible_text(apart).contains("4000000001"));
    assert!(!text.contains("Пошук за номером або адресою"), "four rows");
    assert!(text.contains("Ввести дані каси вручну"), "always there");
    assert_eq!(primary_buttons(&list.body), 1, "{}", list.body);

    let r = s
        .form("/nova-kasa/kasa/obraty", &d, &[("fn", "4000000011")])
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert!(r.location().unwrap().starts_with("/nova-kasa/perevirka?d="));
    assert_eq!(s.requests().await.len(), 2, "asked again on the pick");

    let review = s.follow(&r).await;
    assert_eq!(review.status, StatusCode::OK, "{}", review.body);
    let text = visible_text(&review.body);
    for shown in [
        "4000000011",
        "Магазин №1",
        "м. Київ, вул. Тестова, 1",
        "12345678",
        "123456789012",
        "з довідника ДПС",
        "1111111111",
        FISCAL_WORDS,
    ] {
        assert!(text.contains(shown), "{shown}: {text}");
    }
    assert!(review.body.contains("ТОВ &quot;Ромашка&quot;"));
    assert!(
        !review.body.contains("name=\"fiscal_mode\""),
        "the mode was asked on the first screen and the tax service agrees: not asked again"
    );
    assert!(review
        .body
        .contains(&format!("<a href=\"/nova-kasa/klyuch?d={d}\">Змінити</a>")));
    assert!(review
        .body
        .contains("name=\"cashier_name\" value=\"Олена Бойова\""));
    assert!(
        !review.body.contains("name=\"cashier_inn\""),
        "the key says whose it is: nothing to retype"
    );
    assert!(
        !review.body.contains("prro admin"),
        "no command names for a shop owner"
    );
    assert_eq!(primary_buttons(&review.body), 1, "{}", review.body);

    let before = audit_rows(&s.main).await.len();
    let mut fields = vec![("fiscal_mode", "prod"), ("cashier_name", "Олена Бойова")];
    fields.extend(REVIEW_FIELDS);
    let r = s.form("/nova-kasa/perevirka", &d, &fields).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let text = visible_text(&r.body);
    assert!(text.contains("Касу 4000000011 додано"), "{text}");
    assert!(!text.contains("Касира не додано"), "{text}");
    for link in ["/kasa/4000000011\"", "/kasa/4000000011/obsluhovuvannia\""] {
        assert!(r.body.contains(link), "{link}: {}", r.body);
    }

    assert!(s
        .registers()
        .await
        .contains(&("4000000011".to_string(), "prod".to_string())));
    let known_path = s.dir.path().join("keys").join("prod.pfx");
    assert_eq!(
        s.cashiers("4000000011").await,
        [(
            "1111111111".to_string(),
            known_path.display().to_string(),
            Coding::encode(KNOWN_PASSWORD.as_bytes()).unwrap()
        )],
        "the known key, its stored password"
    );
    let events: Vec<(String, Option<String>)> = audit_after(&s.main, before)
        .await
        .into_iter()
        .map(|r| (r.2, r.4))
        .collect();
    let admin = Some("admin_ui".to_string());
    assert_eq!(
        events,
        [
            ("ADMIN_FN_REGISTERED".to_string(), admin.clone()),
            ("ADMIN_FN_LISTENER_SET".to_string(), admin.clone()),
            (
                "ADMIN_OPERATOR_REGISTRATION_ATTEMPTED".to_string(),
                admin.clone()
            ),
            ("ADMIN_OPERATOR_REGISTERED".to_string(), admin),
        ]
    );
    assert_eq!(s.state.new_register_drafts(), 0, "dropped on completion");
    let gone = s.page(&format!("/nova-kasa/perevirka?d={d}")).await;
    assert_eq!(gone.status, StatusCode::GONE);
}

/// A new key, uploaded: opened, its certificate shown, the tax service asked with it (signed,
/// the password not in the request); the file written into the keys folder only by «Додати
/// касу»; the password in no page, no log line, no audit row.
#[tokio::test]
async fn a_new_uploaded_key_stays_in_memory_until_the_register_is_added() {
    let s = stand(CommandUrl::Stub).await;
    let key = new_key();
    let logs = Captured::default();
    let guard = logs.install();
    let mut seen: Vec<String> = Vec::new();
    let mut keep = |r: &Resp| {
        seen.push(r.body.clone());
        seen.push(r.location().unwrap_or_default().to_string());
    };

    let r = s
        .first(
            &[
                ("key", "new"),
                ("password", PASSWORD),
                ("fiscal_mode", "prod"),
            ],
            Some(("kasyr.jks", &key)),
        )
        .await;
    keep(&r);
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let d = draft_of(&r);
    assert!(
        !s.keys_dir.join("kasyr.jks").exists(),
        "nothing is written before «Додати касу»"
    );
    let asked = s.requests().await;
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].body.first(), Some(&0x30), "signed (a CMS)");
    assert!(!contains(&asked[0].body, PASSWORD.as_bytes()));
    assert_eq!(s.state.new_register_drafts(), 1);

    let list = s.follow(&r).await;
    keep(&list);
    let text = visible_text(&list.body);
    assert!(text.contains(HOLDER) && text.contains(TIN), "{text}");

    let r = s
        .form("/nova-kasa/kasa/obraty", &d, &[("fn", "4000000012")])
        .await;
    keep(&r);
    let review = s.follow(&r).await;
    keep(&review);
    assert!(
        review
            .body
            .contains("name=\"fiscal_mode\" value=\"test\" checked"),
        "the Testing flag pre-selects the mode: {}",
        review.body
    );
    let text = visible_text(&review.body);
    assert!(
        text.contains(
            "ДПС позначає касу 4000000012 як тестову (Testing), а на першому кроці обрано режим \
             «фіскальна»"
        ),
        "{text}"
    );
    assert!(review
        .body
        .contains(&format!("name=\"cashier_name\" value=\"{HOLDER}\"")));
    assert!(text.contains(TIN), "{text}");
    assert!(!review.body.contains("name=\"cashier_inn\""));

    let before = audit_rows(&s.main).await.len();
    let mut fields = vec![("fiscal_mode", "test"), ("cashier_name", HOLDER)];
    fields.extend(REVIEW_FIELDS);
    let r = s.form("/nova-kasa/perevirka", &d, &fields).await;
    keep(&r);
    drop(guard);
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let text = visible_text(&r.body);
    assert!(text.contains("Касу 4000000012 додано"), "{text}");
    assert!(
        text.contains("Файл ключа збережено в теці ключів шлюзу"),
        "{text}"
    );
    assert!(
        !text.contains("Касу додано так, як ви обрали"),
        "consistent"
    );

    let saved = s.keys_dir.join("kasyr.jks");
    assert_eq!(std::fs::read(&saved).unwrap(), key);
    assert_eq!(
        s.cashiers("4000000012").await,
        [(
            TIN.to_string(),
            std::path::absolute(&saved).unwrap().display().to_string(),
            Coding::encode(PASSWORD.as_bytes()).unwrap()
        )]
    );
    assert_eq!(s.state.new_register_drafts(), 0);

    for (i, text) in seen.iter().enumerate() {
        assert!(!text.contains(PASSWORD), "the password in response {i}");
    }
    assert!(!logs.text().contains(PASSWORD), "the password in the log");
    let rows = audit_rows(&s.main).await;
    assert!(rows.len() > before, "the adding was audited");
    for row in rows {
        assert!(!format!("{row:?}").contains(PASSWORD), "{row:?}");
    }
}

// ── when the tax service gives no list ───────────────────────────────────────────────────────

#[tokio::test]
async fn when_the_tax_service_is_silent_the_register_is_typed_in() {
    let s = stand(CommandUrl::ClosedPort).await;
    let key = s.key_of("Олена Бойова").await;
    let r = s
        .first(&[("key", &key), ("fiscal_mode", "prod")], None)
        .await;
    let d = draft_of(&r);
    let page = s.follow(&r).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(
        visible_text(&page.body).contains("Дані з ДПС не завантажено"),
        "{}",
        page.body
    );
    assert!(page.body.contains("немає зв&#39;язку з її командним API"));
    assert!(page.body.contains("Запитати ДПС ще раз"));
    assert!(
        !page.body.contains("127.0.0.1:"),
        "the address stays in the log"
    );
    assert!(
        page.body
            .contains("<button type=\"submit\">Далі</button></div></form>"),
        "the typed-in form is the way: {}",
        page.body
    );
    assert_eq!(primary_buttons(&page.body), 1);

    // Nothing typed: the page comes back, the two fields marked and named.
    let r = s
        .form("/nova-kasa/kasa", &d, &[("fn", ""), ("tax_number", " ")])
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);
    assert!(
        visible_text(&r.body)
            .contains("Не заповнено: фіскальний номер каси, податковий номер платника"),
        "{}",
        r.body
    );
    assert_eq!(r.body.matches("class=\"field missing\"").count(), 2);
    assert_eq!(r.body.matches("aria-invalid=\"true\"").count(), 2);

    let r = s
        .form(
            "/nova-kasa/kasa",
            &d,
            &[("fn", "40000000"), ("tax_number", "12345678")],
        )
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert!(visible_text(&r.body).contains("Фіскальний номер — рівно 10 цифр"));
    assert!(r
        .body
        .contains("class=\"field missing\"><label for=\"nk-fn\""));
    assert!(
        r.body.contains("value=\"40000000\""),
        "what was typed comes back"
    );

    let r = s
        .form(
            "/nova-kasa/kasa",
            &d,
            &[("fn", PROD_FN), ("tax_number", "12345678")],
        )
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert!(visible_text(&r.body).contains("Каса 4000000001 уже є в шлюзі"));

    let r = s
        .form(
            "/nova-kasa/kasa",
            &d,
            &[
                ("fn", "4000000021"),
                ("tax_number", "12345678"),
                ("org_name", "ФОП Пробний"),
                ("point_name", "Кіоск"),
                ("org_address", "м. Львів, вул. Пробна, 3"),
            ],
        )
        .await;
    let review = s.follow(&r).await;
    let text = visible_text(&review.body);
    assert!(
        text.contains("введено вручну") && text.contains("Кіоск"),
        "{text}"
    );
    assert!(
        text.contains(FISCAL_WORDS) && !review.body.contains("name=\"fiscal_mode\""),
        "the first screen's mode, not asked again: {text}"
    );
    let mut fields = vec![("fiscal_mode", "prod"), ("cashier_name", "Олена Бойова")];
    fields.extend(REVIEW_FIELDS);
    let r = s.form("/nova-kasa/perevirka", &d, &fields).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert!(visible_text(&r.body).contains("Касу 4000000021 додано"));
    assert!(s
        .registers()
        .await
        .contains(&("4000000021".to_string(), "prod".to_string())));
    assert_eq!(s.cashiers("4000000021").await.len(), 1);
}

/// "No register for this key" is told apart from "no answer": the first names form 5-ПРРО and
/// the hour or two the tax service takes; the second is an error to retry.
#[tokio::test]
async fn no_register_for_the_key_is_told_apart_from_no_answer() {
    let s = stand_with(CommandUrl::Stub, Answer::Status(204)).await;
    let key = s.key_of("Олена Бойова").await;
    let r = s
        .first(&[("key", &key), ("fiscal_mode", "prod")], None)
        .await;
    let d = draft_of(&r);
    let page = s.follow(&r).await;
    let text = visible_text(&page.body);
    assert!(
        text.contains("ДПС відповіла, що для цього ключа кас немає"),
        "{text}"
    );
    assert!(
        text.contains("ключ касира ще не зареєстровано в податковій (форма № 5-ПРРО)")
            && text.contains("1–2 години"),
        "{text}"
    );
    assert!(!text.contains("Дані з ДПС не завантажено"), "{text}");
    assert!(
        page.body.contains("name=\"tax_number\""),
        "typed in instead"
    );

    s.stub.reset().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(500).set_body_string("internal"))
        .mount(&s.stub)
        .await;
    let r = s.form("/nova-kasa/kasa/z-dps", &d, &[]).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let page = s.follow(&r).await;
    let text = visible_text(&page.body);
    assert!(
        text.contains("Дані з ДПС не завантажено. ДПС відповіла помилкою (HTTP 500)"),
        "{text}"
    );
    assert!(
        !text.contains("для цього ключа кас немає"),
        "no answer is not «no register»: {text}"
    );
    assert_eq!(s.requests().await.len(), 1, "asked again (after the reset)");
}

/// Where the rules forbid asking — there is no command API address (the register directory's) —
/// nothing is sent for ANY key, in either mode: a known key of production registers, a known
/// key of test registers only, a new key; the page says why, and the register is typed in.
/// (Until 2026-12-16 a key of test registers only, or a new key in test mode, was refused here
/// too; the owner then allowed the read-only `Objects` for any key — see the two tests below.)
#[tokio::test]
async fn when_the_rules_forbid_asking_nothing_is_sent() {
    let s = stand(CommandUrl::None).await;
    let entry = visible_text(&s.page("/nova-kasa").await.body);
    assert!(
        entry.contains("Налаштування шлюзу:")
            && entry.contains("не вказано адресу довідника кас ДПС"),
        "{entry}"
    );
    let production = s.key_of("Олена Бойова").await;
    let demo = s.key_of("Тарас Демо").await;
    for (key, mode) in [
        (production.as_str(), "prod"),
        (production.as_str(), "test"),
        (demo.as_str(), "prod"),
        (demo.as_str(), "test"),
        ("new", "prod"),
        ("new", "test"),
    ] {
        let r = if key == "new" {
            s.first(
                &[
                    ("key", "new"),
                    ("password", PASSWORD),
                    ("fiscal_mode", mode),
                ],
                Some(("kasyr.jks", &new_key())),
            )
            .await
        } else {
            s.first(&[("key", key), ("fiscal_mode", mode)], None).await
        };
        assert_eq!(r.status, StatusCode::SEE_OTHER, "{key} {mode}: {}", r.body);
        let page = s.follow(&r).await;
        let text = visible_text(&page.body);
        assert!(
            text.contains("Адресу командного API ДПС не задано"),
            "{key} {mode}: {text}"
        );
        assert!(!page.body.contains("/nova-kasa/kasa/obraty"), "no list");
    }
    assert!(s.requests().await.is_empty(), "nothing may leave");
}

/// A known key of test registers only asks the production register directory like any key —
/// `Objects` is read-only, and the directory lists test registers too, flagged `Testing` (the
/// owner, 2026-12-16) — in either mode.
#[tokio::test]
async fn a_key_of_test_registers_only_gets_its_list() {
    let s = stand(CommandUrl::Stub).await;
    let demo = s.key_of("Тарас Демо").await;
    for mode in ["prod", "test"] {
        let r = s
            .first(&[("key", &demo), ("fiscal_mode", mode)], None)
            .await;
        let page = s.follow(&r).await;
        let text = visible_text(&page.body);
        assert!(text.contains("4000000012"), "{mode}: {text}");
        assert!(
            page.body.contains("/nova-kasa/kasa/obraty"),
            "{mode}: a list"
        );
        assert!(
            !text.contains("ключ тестових кас") && !text.contains(NOT_SUPPORTED_IN_DEMO),
            "{mode}: {text}"
        );
        assert!(
            !text.contains("Запитати ДПС з цим ключем не можна"),
            "{text}"
        );
    }
    let requests = s.requests().await;
    assert_eq!(requests.len(), 2, "one question per mode");
    for request in &requests {
        assert!(contains(&request.body, br#""Command":"Objects""#));
    }
}

/// A new key with the test mode chosen asks the production register directory too; the
/// certificate's values are still there for typing in.
#[tokio::test]
async fn a_new_key_in_test_mode_gets_its_list() {
    let s = stand(CommandUrl::Stub).await;
    let r = s
        .first(
            &[
                ("key", "new"),
                ("password", PASSWORD),
                ("fiscal_mode", "test"),
            ],
            Some(("kasyr.jks", &new_key())),
        )
        .await;
    let page = s.follow(&r).await;
    let text = visible_text(&page.body);
    assert!(text.contains("4000000012"), "{text}");
    assert!(page.body.contains("/nova-kasa/kasa/obraty"), "a list");
    assert!(
        !text.contains("Запитати ДПС з цим ключем не можна")
            && !text.contains(NOT_SUPPORTED_IN_DEMO),
        "{text}"
    );
    let requests = s.requests().await;
    assert_eq!(requests.len(), 1);
    assert!(contains(&requests[0].body, br#""Command":"Objects""#));
}

// ── the first screen's refusals ──────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_key_that_cannot_be_used_is_refused_on_the_first_screen_in_plain_words() {
    let s = stand(CommandUrl::Stub).await;
    let logs = Captured::default();
    let guard = logs.install();
    let wrong = "Wrong-Pass-55120";
    let refused = |r: &Resp| {
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);
        assert!(r.location().is_none());
        visible_text(&r.body)
    };

    let r = s
        .first(
            &[("key", "new"), ("password", wrong), ("fiscal_mode", "prod")],
            Some(("kasyr.jks", &new_key())),
        )
        .await;
    let text = refused(&r);
    assert!(text.contains("Невірний пароль до ключа"), "{text}");
    assert!(
        text.contains("Файл ключа й пароль шлюз не зберігає"),
        "{text}"
    );
    assert!(!r.body.contains(wrong));

    // 22:13:20 UTC on 14.11.2023 is already the 15th in Kyiv.
    let r = s
        .first(
            &[
                ("key", "new"),
                ("password", PASSWORD),
                ("fiscal_mode", "prod"),
            ],
            Some(("kasyr.jks", &key_file(Some(TIN), FROM, b"231114221320Z"))),
        )
        .await;
    let text = refused(&r);
    assert!(
        text.contains("Сертифікат ключа закінчився 15.11.2023 00:13 (Київ)"),
        "{text}"
    );

    let r = s
        .first(
            &[
                ("key", "new"),
                ("password", PASSWORD),
                ("fiscal_mode", "prod"),
            ],
            Some(("kasyr.jks", &key_file(Some(TIN), b"270101000000Z", UNTIL))),
        )
        .await;
    let text = refused(&r);
    assert!(
        text.contains("Сертифікат ключа ще не діє: він чинний з 01.01.2027 02:00 (Київ)"),
        "{text}"
    );

    // Nothing given: every missing field named and marked.
    let r = s.first(&[("key", "new")], None).await;
    let text = refused(&r);
    assert!(
        text.contains("Не заповнено: файл ключа, пароль до ключа, режим каси"),
        "{text}"
    );
    assert_eq!(r.body.matches("class=\"field missing\"").count(), 3);

    let known = s.key_of("Олена Бойова").await;
    let r = s
        .first(
            &[("key", &known), ("fiscal_mode", "prod")],
            Some(("kasyr.jks", &new_key())),
        )
        .await;
    assert!(refused(&r).contains("Оберіть щось одне: ключ зі списку або файл нового ключа"));

    std::fs::write(s.keys_dir.join("taken.jks"), b"somebody's key").unwrap();
    let r = s
        .first(
            &[
                ("key", "new"),
                ("password", PASSWORD),
                ("fiscal_mode", "prod"),
            ],
            Some(("taken.jks", &new_key())),
        )
        .await;
    assert!(refused(&r).contains("У теці ключів уже є файл «taken.jks»"));

    // An upload that is not a key container, and one larger than any key.
    let r = s
        .first(
            &[
                ("key", "new"),
                ("password", PASSWORD),
                ("fiscal_mode", "prod"),
            ],
            Some(("notes.jks", b"just some text, not a key")),
        )
        .await;
    assert!(refused(&r).contains("Файл не схожий на ключ"));
    let mut too_big = new_key();
    too_big.resize(prro::admin_ui::MAX_KEY_BYTES + 1, 0);
    let r = s
        .first(
            &[
                ("key", "new"),
                ("password", PASSWORD),
                ("fiscal_mode", "prod"),
            ],
            Some(("big.jks", &too_big)),
        )
        .await;
    assert!(refused(&r).contains("Файл ключа завеликий"));

    drop(guard);
    assert!(
        s.requests().await.is_empty(),
        "nothing asked for a refused key"
    );
    assert_eq!(
        s.state.new_register_drafts(),
        0,
        "no draft for a refused key"
    );
    assert!(!logs.text().contains(wrong) && !logs.text().contains(PASSWORD));
    assert!(!s.keys_dir.join("kasyr.jks").exists());
}

// ── the draft ────────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn an_expired_draft_is_gone_and_says_start_again() {
    let s = stand(CommandUrl::Stub).await;
    let key = s.key_of("Олена Бойова").await;
    let r = s
        .first(&[("key", &key), ("fiscal_mode", "prod")], None)
        .await;
    let d = draft_of(&r);
    let path = format!("/nova-kasa/kasa?d={d}");
    s.clock.advance_secs(15 * 60);
    assert_eq!(
        s.page(&path).await.status,
        StatusCode::OK,
        "at the last second"
    );
    s.clock.advance_secs(1);
    let r = s.page(&path).await;
    assert_eq!(r.status, StatusCode::GONE, "{}", r.body);
    assert!(visible_text(&r.body).contains("Почніть спочатку"));
    let r = s
        .form("/nova-kasa/kasa/obraty", &d, &[("fn", "4000000011")])
        .await;
    assert_eq!(r.status, StatusCode::GONE);
    assert_eq!(s.state.new_register_drafts(), 0);
}

#[tokio::test]
async fn a_draft_id_from_another_session_is_refused() {
    let s = stand(CommandUrl::Stub).await;
    let key = s.key_of("Олена Бойова").await;
    let r = s
        .first(&[("key", &key), ("fiscal_mode", "prod")], None)
        .await;
    let d = draft_of(&r);
    let (cookie, csrf) = sign_in(&s.router).await;
    let r = send(
        &s.router,
        get(&format!("/nova-kasa/kasa?d={d}"), Some(&cookie)),
    )
    .await;
    assert_eq!(r.status, StatusCode::GONE, "{}", r.body);
    assert!(visible_text(&r.body).contains("Почніть спочатку"));
    for (path, fields) in [
        ("/nova-kasa/kasa/obraty", vec![("fn", "4000000011")]),
        (
            "/nova-kasa/kasa",
            vec![("fn", "4000000021"), ("tax_number", "12345678")],
        ),
        ("/nova-kasa/kasa/z-dps", vec![]),
        (
            "/nova-kasa/perevirka",
            vec![("fiscal_mode", "prod"), ("cashier_name", "Хтось")],
        ),
    ] {
        let mut all = vec![("csrf", csrf.as_str()), ("d", d.as_str())];
        all.extend(fields);
        let r = send(&s.router, post(path, Some(&cookie), &all)).await;
        assert_eq!(r.status, StatusCode::GONE, "{path}: {}", r.body);
    }
    let r = s
        .first_as(
            &cookie,
            &csrf,
            &[("d", &d), ("key", &key), ("fiscal_mode", "test")],
            None,
        )
        .await;
    assert_eq!(r.status, StatusCode::GONE, "{}", r.body);
    assert_eq!(
        s.page(&format!("/nova-kasa/kasa?d={d}")).await.status,
        StatusCode::OK,
        "still its own session's"
    );
    assert_eq!(
        s.requests().await.len(),
        1,
        "nothing asked for the stranger"
    );
}

#[tokio::test]
async fn sign_out_drops_the_sessions_drafts_only() {
    let s = stand(CommandUrl::Stub).await;
    let key = s.key_of("Олена Бойова").await;
    s.first(&[("key", &key), ("fiscal_mode", "prod")], None)
        .await;
    let (cookie, csrf) = sign_in(&s.router).await;
    let r = s
        .first_as(
            &cookie,
            &csrf,
            &[("key", &key), ("fiscal_mode", "prod")],
            None,
        )
        .await;
    let other = draft_of(&r);
    assert_eq!(s.state.new_register_drafts(), 2);
    let r = send(
        &s.router,
        post("/logout", Some(&s.cookie), &[("csrf", &s.csrf)]),
    )
    .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert_eq!(
        s.state.new_register_drafts(),
        1,
        "the signed-out session's draft is gone"
    );
    let r = send(
        &s.router,
        get(&format!("/nova-kasa/kasa?d={other}"), Some(&cookie)),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "the other session's stays");
}

// ── the half state, said plainly ─────────────────────────────────────────────────────────────

/// The register is added; the cashier is refused (here: the file of the known key chosen on the
/// first screen is gone by then). The page says exactly that and leads to the register's cashier
/// page.
#[tokio::test]
async fn the_register_added_but_the_cashier_refused_is_said_plainly() {
    let s = stand(CommandUrl::Stub).await;
    let key = s.key_of("Олена Бойова").await;
    let r = s
        .first(
            &[("key", &key), ("fiscal_mode", "prod"), ("vruchnu", "1")],
            None,
        )
        .await;
    let d = draft_of(&r);
    assert!(s.requests().await.is_empty(), "typed in: nothing asked");
    let r = s
        .form(
            "/nova-kasa/kasa",
            &d,
            &[
                ("fn", "4000000031"),
                ("tax_number", "12345678"),
                ("org_name", "ТОВ Тест"),
                ("point_name", "Магазин 1"),
                ("org_address", "м. Київ"),
            ],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    std::fs::remove_file(s.dir.path().join("keys").join("prod.pfx")).unwrap();
    let mut fields = vec![("fiscal_mode", "prod"), ("cashier_name", HOLDER)];
    fields.extend(REVIEW_FIELDS);
    let r = s.form("/nova-kasa/perevirka", &d, &fields).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let text = visible_text(&r.body);
    assert!(text.contains("Касу додано, касира — ні"), "{text}");
    assert!(text.contains("Касу 4000000031 додано"), "{text}");
    assert!(
        text.contains("Касира не додано: Файл ключа не знайдено"),
        "{text}"
    );
    assert!(r.body.contains("href=\"/kasa/4000000031/kasyr\""));
    assert!(s
        .registers()
        .await
        .contains(&("4000000031".to_string(), "prod".to_string())));
    assert!(s.cashiers("4000000031").await.is_empty());
    assert_eq!(s.state.new_register_drafts(), 0);
}

/// An uploaded key that carries no certificate: the CA is asked when the register is added (by
/// `add-operator`'s function); it does not answer — the register is added, the cashier refused,
/// said so, and the uploaded file is taken out of the keys folder again.
#[tokio::test]
async fn a_key_without_a_certificate_and_no_ca_adds_the_register_and_says_the_cashier_is_not() {
    let s = stand(CommandUrl::Stub).await;
    let key_only = jks(&param_d(), PASSWORD, &[]);
    let r = s
        .first(
            &[
                ("key", "new"),
                ("password", PASSWORD),
                ("fiscal_mode", "prod"),
            ],
            Some(("bez-sertyfikata.jks", &key_only)),
        )
        .await;
    let d = draft_of(&r);
    let page = s.follow(&r).await;
    let text = visible_text(&page.body);
    assert!(
        text.contains("Сертифіката в ньому немає — шлюз отримає його в АЦСК"),
        "{text}"
    );
    assert!(text.contains("підписати запит до ДПС нема чим"), "{text}");
    assert!(s.requests().await.is_empty());
    let r = s
        .form(
            "/nova-kasa/kasa",
            &d,
            &[
                ("fn", "4000000032"),
                ("tax_number", "12345678"),
                ("org_name", "ТОВ Тест"),
                ("point_name", "Магазин 1"),
                ("org_address", "м. Київ"),
            ],
        )
        .await;
    let review = s.follow(&r).await;
    assert!(
        review.body.contains("name=\"cashier_inn\""),
        "nothing known of the holder: the tax number is asked"
    );
    let mut fields = vec![
        ("fiscal_mode", "prod"),
        ("cashier_name", HOLDER),
        ("cashier_inn", TIN),
    ];
    fields.extend(REVIEW_FIELDS);
    let r = s.form("/nova-kasa/perevirka", &d, &fields).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let text = visible_text(&r.body);
    assert!(text.contains("Касу додано, касира — ні"), "{text}");
    assert!(text.contains("отримати його в АЦСК не вдалося"), "{text}");
    assert!(
        *s.ca.0.lock().unwrap() > 0,
        "the CA was asked (and was silent)"
    );
    assert!(
        !s.keys_dir.join("bez-sertyfikata.jks").exists(),
        "the upload is taken out again"
    );
    assert!(s.cashiers("4000000032").await.is_empty());
}

// ── the review ───────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn the_review_marks_what_is_missing_and_keeps_the_draft() {
    let s = stand(CommandUrl::Stub).await;
    let r = s
        .first(
            &[
                ("key", "new"),
                ("password", PASSWORD),
                ("fiscal_mode", "prod"),
                ("vruchnu", "1"),
            ],
            Some(("bez-nomera.jks", &key_file(None, FROM, UNTIL))),
        )
        .await;
    let d = draft_of(&r);
    let page = s.follow(&r).await;
    assert!(
        page.body
            .contains("name=\"tax_number\" inputmode=\"numeric\" value=\"\""),
        "the certificate names no tax number: {}",
        page.body
    );
    let r = s
        .form(
            "/nova-kasa/kasa",
            &d,
            &[
                ("fn", "4000000041"),
                ("tax_number", "12345678"),
                ("org_name", "ТОВ Тест"),
                ("point_name", "Магазин 1"),
                ("org_address", "м. Київ"),
            ],
        )
        .await;
    let review = s.follow(&r).await;
    assert!(
        review.body.contains("name=\"cashier_inn\""),
        "{}",
        review.body
    );

    let r = s
        .form(
            "/nova-kasa/perevirka",
            &d,
            &[("cashier_name", " "), ("cashier_inn", "")],
        )
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);
    assert!(
        r.body
            .contains("Не заповнено: ім&#39;я касира, податковий номер касира"),
        "{}",
        r.body
    );
    assert_eq!(r.body.matches("class=\"field missing\"").count(), 2);
    assert!(!s.registers().await.iter().any(|(f, _)| f == "4000000041"));
    assert_eq!(s.state.new_register_drafts(), 1, "the draft is kept");
    assert!(!s.keys_dir.join("bez-nomera.jks").exists());

    let r = s
        .form(
            "/nova-kasa/perevirka",
            &d,
            &[
                ("fiscal_mode", "prod"),
                ("cashier_name", HOLDER),
                ("cashier_inn", TIN),
                ("min_offline_codes", "5"),
                ("max_offline_codes", "2"),
            ],
        )
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "add-fn's own check");
    assert!(visible_text(&r.body).contains("Офлайн-коди"), "{}", r.body);
    assert_eq!(s.state.new_register_drafts(), 1);

    // A request that would not bring more than the minimum (the gateway's own 77, left as shown).
    let r = s
        .form(
            "/nova-kasa/perevirka",
            &d,
            &[
                ("fiscal_mode", "prod"),
                ("cashier_name", HOLDER),
                ("cashier_inn", TIN),
                ("min_offline_codes", "77"),
                ("max_offline_codes", "30"),
            ],
        )
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);
    assert!(
        visible_text(&r.body).contains("(30) має бути більшою за мінімум вільних (77)"),
        "{}",
        r.body
    );
    assert!(!s.registers().await.iter().any(|(f, _)| f == "4000000041"));
    assert_eq!(s.state.new_register_drafts(), 1, "the draft is kept");
    assert!(!s.keys_dir.join("bez-nomera.jks").exists());

    let mut fields = vec![
        ("fiscal_mode", "prod"),
        ("cashier_name", HOLDER),
        ("cashier_inn", TIN),
    ];
    fields.extend(REVIEW_FIELDS);
    let r = s.form("/nova-kasa/perevirka", &d, &fields).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert!(visible_text(&r.body).contains("Касу 4000000041 додано"));
    assert_eq!(s.cashiers("4000000041").await[0].0, TIN);
    assert!(s.keys_dir.join("bez-nomera.jks").exists());
}

// ── the list's search ────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn the_search_field_appears_over_eight_rows_and_filters_by_number_or_address() {
    let s = stand_with(CommandUrl::Stub, Answer::Objects(many(8))).await;
    let key = s.key_of("Олена Бойова").await;
    let r = s
        .first(&[("key", &key), ("fiscal_mode", "prod")], None)
        .await;
    let d = draft_of(&r);
    let page = s.follow(&r).await;
    assert_eq!(page.body.matches("name=\"fn\" value=\"").count(), 8);
    assert!(
        !page.body.contains("Пошук за номером або адресою"),
        "eight rows: no search"
    );

    s.stub.reset().await;
    Mock::given(any())
        .respond_with(Stub(Answer::Objects(many(10))))
        .mount(&s.stub)
        .await;
    let r = s.form("/nova-kasa/kasa/z-dps", &d, &[]).await;
    let page = s.follow(&r).await;
    assert!(page.body.contains("Пошук за номером або адресою"));
    assert_eq!(page.body.matches("name=\"fn\" value=\"").count(), 10);

    let stand = &s;
    let found = |q: &str| {
        let path = format!("/nova-kasa/kasa?d={d}&q={}", urlencode(q));
        async move { stand.page(&path).await }
    };
    let page = found("Шевченка").await;
    assert_eq!(page.body.matches("name=\"fn\" value=\"").count(), 5);
    assert!(page.body.contains("name=\"fn\" value=\"4000000101\""));
    assert!(!page.body.contains("name=\"fn\" value=\"4000000102\""));
    let page = found("0000107").await;
    assert_eq!(page.body.matches("name=\"fn\" value=\"").count(), 1);
    assert!(page.body.contains("name=\"fn\" value=\"4000000107\""));
    let page = found("Грушевського").await;
    assert!(visible_text(&page.body).contains("За цим пошуком кас не знайдено"));
}

// ── guards and the old form ──────────────────────────────────────────────────────────────────

#[tokio::test]
async fn the_new_screens_need_a_session_their_token_and_our_origin() {
    let s = stand(CommandUrl::Stub).await;
    let key = s.key_of("Олена Бойова").await;
    let r = s
        .first(&[("key", &key), ("fiscal_mode", "prod")], None)
        .await;
    let d = draft_of(&r);
    let draft: &'static str = Box::leak(d.into_boxed_str());
    for path in [
        "/nova-kasa/kasa",
        "/nova-kasa/kasa/z-dps",
        "/nova-kasa/kasa/obraty",
        "/nova-kasa/perevirka",
    ] {
        let mut form: Vec<(&str, &str)> = vec![("csrf", ""), ("fn", "4000000011"), ("d", draft)];
        let r = send(&s.router, post(path, None, &form)).await;
        assert_eq!(r.status, StatusCode::SEE_OTHER, "{path}: no session");
        assert_eq!(r.location(), Some("/login"));
        form[0].1 = Box::leak("f".repeat(64).into_boxed_str());
        let r = send(&s.router, post(path, Some(&s.cookie), &form)).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{path}: wrong token");
        form[0].1 = Box::leak(s.csrf.clone().into_boxed_str());
        let r = send(
            &s.router,
            post_with(path, Some(&s.cookie), &form, Some("http://evil.example")),
        )
        .await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{path}: foreign origin");
    }
    let fields = [("key", key.as_str()), ("fiscal_mode", "prod")];
    let r = s.first_as("prro_admin=none", &s.csrf, &fields, None).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert_eq!(r.location(), Some("/login"));
    let r = s.first_as(&s.cookie, &"0".repeat(64), &fields, None).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    let mut evil = multipart(
        "/nova-kasa/klyuch",
        Some(&s.cookie),
        &[("csrf", &s.csrf), ("key", &key), ("fiscal_mode", "prod")],
        None,
    );
    evil.headers_mut()
        .insert(header::ORIGIN, "http://evil.example".parse().unwrap());
    assert_eq!(send(&s.router, evil).await.status, StatusCode::FORBIDDEN);
    assert_eq!(
        s.requests().await.len(),
        1,
        "only the first, genuine one asked"
    );
    assert_eq!(s.state.new_register_drafts(), 1);
}

#[tokio::test]
async fn the_old_flat_form_is_folded_on_the_entry_page_and_still_adds() {
    let s = stand(CommandUrl::Stub).await;
    let entry = s.page("/nova-kasa").await;
    let old = &entry.body[entry.body.find("class=\"flow-old\"").expect("folded")..];
    assert!(old.contains("<summary>Ввести все вручну (стара форма)</summary>"));
    assert!(old.contains("action=\"/nova-kasa\""), "{old}");
    assert!(old.contains("Заповнити з ДПС"), "{old}");
    let r = send(
        &s.router,
        post(
            "/nova-kasa",
            Some(&s.cookie),
            &[
                ("csrf", &s.csrf),
                ("fn", "4000000051"),
                ("tax_number", "12345678"),
                ("org_name", "ТОВ Тест"),
                ("point_name", "Магазин 1"),
                ("org_address", "м. Київ"),
                ("fiscal_mode", "test"),
                ("offline_enabled", "1"),
                ("min_offline_codes", "0"),
                ("max_offline_codes", "0"),
            ],
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert!(visible_text(&r.body).contains("Касу 4000000051 додано"));
    assert_eq!(
        s.state.new_register_drafts(),
        0,
        "the old form keeps no draft"
    );
}

/// A PIN change and the PIN lockout end the session — and its drafts go with it, as on
/// sign-out.
#[tokio::test]
async fn a_pin_change_and_the_pin_lockout_drop_the_sessions_drafts() {
    let s = stand(CommandUrl::Stub).await;
    let key = s.key_of("Олена Бойова").await;
    s.first(&[("key", &key), ("fiscal_mode", "prod")], None)
        .await;
    assert_eq!(s.state.new_register_drafts(), 1);
    let r = send(
        &s.router,
        post(
            "/pin",
            Some(&s.cookie),
            &[
                ("csrf", &s.csrf),
                ("current", "2101"),
                ("new", "583914"),
                ("confirm", "583914"),
            ],
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(s.state.new_register_drafts(), 0, "a PIN change");

    let s = stand(CommandUrl::Stub).await;
    s.first(&[("key", &key), ("fiscal_mode", "prod")], None)
        .await;
    assert_eq!(s.state.new_register_drafts(), 1);
    let mut last = StatusCode::OK;
    for _ in 0..5 {
        let r = send(
            &s.router,
            post(
                "/pin",
                Some(&s.cookie),
                &[
                    ("csrf", &s.csrf),
                    ("current", "0000"),
                    ("new", "583914"),
                    ("confirm", "583914"),
                ],
            ),
        )
        .await;
        last = r.status;
    }
    assert_eq!(last, StatusCode::TOO_MANY_REQUESTS, "locked");
    assert_eq!(s.state.new_register_drafts(), 0, "the PIN lockout");
}

// ── the register's mode ──────────────────────────────────────────────────────────────────────

/// The words after the `value` mode radio of a page (outside the folded old form).
fn mode_label(body: &str, value: &str) -> String {
    let part = flow_part(body);
    let at = part
        .find(&format!("name=\"fiscal_mode\" value=\"{value}\""))
        .expect("the radio");
    let rest = &part[at..];
    let start = rest.find('>').unwrap() + 1;
    let end = rest.find("</label>").unwrap();
    rest[start..end].trim().to_string()
}

/// «фіскальна» comes first and is chosen; each line names the server the gateway's config gives
/// THAT mode (and not the other's); no credential of an address reaches the page; the button
/// that asks the tax service is the enabled primary one.
#[tokio::test]
async fn the_mode_is_fiscal_by_default_and_each_line_names_its_own_server() {
    let s = stand(CommandUrl::Stub).await;
    let entry = s.page("/nova-kasa").await;
    let flow = flow_part(&entry.body);
    assert!(flow.contains("name=\"fiscal_mode\" value=\"prod\" checked"));
    assert!(!flow.contains("name=\"fiscal_mode\" value=\"test\" checked"));
    assert!(
        flow.find("value=\"prod\"").unwrap() < flow.find("value=\"test\"").unwrap(),
        "fiscal first"
    );
    assert_eq!(mode_label(&entry.body, "prod"), FISCAL_WORDS);
    assert_eq!(mode_label(&entry.body, "test"), TEST_WORDS);
    assert!(!mode_label(&entry.body, "test").contains(FISCAL_SERVER));
    assert!(!mode_label(&entry.body, "prod").contains(DEMO_SERVER));
    assert!(!entry.body.contains(ADDRESS_SECRET) && !entry.body.contains("operator:"));
    assert!(flow.contains("<button type=\"submit\">Завантажити дані з ДПС</button>"));
    assert!(!flow.contains(" disabled"), "the tax service can be asked");
    assert!(!flow.contains("flow-note"), "no address problem");
}

/// A gateway whose config names no tax-service address says so on both lines.
#[tokio::test]
async fn a_mode_without_an_address_says_so() {
    let s = stand_full(
        CommandUrl::Stub,
        Answer::Objects(OBJECTS.to_string()),
        Fiscal::Missing,
    )
    .await;
    let entry = s.page("/nova-kasa").await;
    assert_eq!(
        mode_label(&entry.body, "prod"),
        "фіскальна (адресу сервера ДПС не налаштовано)"
    );
    assert_eq!(
        mode_label(&entry.body, "test"),
        "тестова — демо (адресу сервера ДПС не налаштовано)"
    );
}

/// The first screen up to the review for `fiscal_number`, with the known key, in `mode`.
async fn review_for(s: &Stand, mode: &str, fiscal_number: &str) -> (String, Resp) {
    let key = s.key_of("Олена Бойова").await;
    let r = s.first(&[("key", &key), ("fiscal_mode", mode)], None).await;
    let d = draft_of(&r);
    let r = s
        .form("/nova-kasa/kasa/obraty", &d, &[("fn", fiscal_number)])
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let review = s.follow(&r).await;
    (d, review)
}

/// The review shows the gateway's own offline-code numbers (the stand's config: 77 free, 500 at
/// a time), not zeros. Left as they are the register follows the gateway (`0`); another number is
/// its own.
#[tokio::test]
async fn the_review_shows_the_gateways_code_numbers_and_stores_only_other_ones() {
    let s = stand(CommandUrl::Stub).await;
    for (fiscal_number, mode, min, max, stored) in [
        ("4000000011", "prod", "77", "500", (0, 0)),
        ("4000000012", "test", "20", "300", (20, 300)),
    ] {
        let (d, review) = review_for(&s, mode, fiscal_number).await;
        for shown in [
            "name=\"min_offline_codes\" inputmode=\"numeric\" value=\"77\"",
            "name=\"max_offline_codes\" inputmode=\"numeric\" value=\"500\"",
            "Типово — як у налаштуваннях шлюзу: 77 і 500.",
        ] {
            assert!(review.body.contains(shown), "{shown}: {}", review.body);
        }
        let fields = [
            ("cashier_name", "Олена Бойова"),
            ("offline_enabled", "1"),
            ("min_offline_codes", min),
            ("max_offline_codes", max),
        ];
        let r = s.form("/nova-kasa/perevirka", &d, &fields).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        let row: (i64, i64) = sqlx::query_as(
            "SELECT min_offline_codes, max_offline_codes FROM fiscal_number_config \
             WHERE fiscal_number = ?",
        )
        .bind(fiscal_number)
        .fetch_one(&s.main)
        .await
        .unwrap();
        assert_eq!(row, stored, "{fiscal_number}");
    }
}

/// The mode is asked once. The review shows it as a line — unless the tax service marks the
/// picked register otherwise (either way round): then it says so and asks again, pre-selected
/// by the tax service's flag; a mode posted without being asked is not read.
#[tokio::test]
async fn the_review_asks_the_mode_again_only_when_the_tax_service_marks_the_register_otherwise() {
    let s = stand(CommandUrl::Stub).await;
    let mut fields = vec![("cashier_name", "Олена Бойова")];
    fields.extend(REVIEW_FIELDS);

    // Fiscal, not flagged: a line; a forged mode is not read.
    let (d, review) = review_for(&s, "prod", "4000000011").await;
    assert!(
        !review.body.contains("name=\"fiscal_mode\""),
        "{}",
        review.body
    );
    assert!(visible_text(&review.body).contains(FISCAL_WORDS));
    let mut forged = fields.clone();
    forged.push(("fiscal_mode", "test"));
    let r = s.form("/nova-kasa/perevirka", &d, &forged).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert!(s
        .registers()
        .await
        .contains(&("4000000011".to_string(), "prod".to_string())));

    // Test, not flagged at all: a line.
    let (_, review) = review_for(&s, "test", "4000000014").await;
    assert!(
        !review.body.contains("name=\"fiscal_mode\""),
        "{}",
        review.body
    );
    assert!(visible_text(&review.body).contains(TEST_WORDS));

    // Fiscal chosen, flagged test: said, asked again, the flag's mode pre-selected.
    let (d, review) = review_for(&s, "prod", "4000000012").await;
    assert!(
        visible_text(&review.body).contains(
            "ДПС позначає касу 4000000012 як тестову (Testing), а на першому кроці обрано режим \
             «фіскальна»"
        ),
        "{}",
        review.body
    );
    assert!(review
        .body
        .contains("name=\"fiscal_mode\" value=\"test\" checked"));
    assert_eq!(mode_label(&review.body, "test"), TEST_WORDS);
    let r = s.form("/nova-kasa/perevirka", &d, &fields).await;
    assert_eq!(
        r.status,
        StatusCode::BAD_REQUEST,
        "asked again: it must be given"
    );
    assert!(visible_text(&r.body).contains("Не заповнено: режим каси"));
    let mut chosen = fields.clone();
    chosen.push(("fiscal_mode", "test"));
    let r = s.form("/nova-kasa/perevirka", &d, &chosen).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert!(s
        .registers()
        .await
        .contains(&("4000000012".to_string(), "test".to_string())));

    // Test chosen, flagged fiscal: said, asked again, «фіскальна» pre-selected.
    let s = stand(CommandUrl::Stub).await;
    let (_, review) = review_for(&s, "test", "4000000011").await;
    assert!(
        visible_text(&review.body).contains(
            "ДПС позначає касу 4000000011 як фіскальну, а на першому кроці обрано режим \
             «тестова»"
        ),
        "{}",
        review.body
    );
    assert!(review
        .body
        .contains("name=\"fiscal_mode\" value=\"prod\" checked"));
}

/// The first screen starts on a mode that can work: «тестова — демо» on a gateway set up for the
/// test server only (its fiscal address is the demo one); «фіскальна» when only the fiscal mode
/// can work (the test mode's address is no test server — its note stays under its radio), when
/// both can, and when neither can (no address at all).
#[tokio::test]
async fn the_mode_that_can_work_is_preselected() {
    for (case, fiscal, checked, unchecked) in [
        ("test server only", Fiscal::Demo, "test", "prod"),
        ("fiscal only", Fiscal::WrongTestAddress, "prod", "test"),
        ("both", Fiscal::Production, "prod", "test"),
        ("neither", Fiscal::Missing, "prod", "test"),
    ] {
        let s = stand_full(
            CommandUrl::Stub,
            Answer::Objects(OBJECTS.to_string()),
            fiscal,
        )
        .await;
        let entry = s.page("/nova-kasa").await;
        let flow = flow_part(&entry.body);
        assert!(
            flow.contains(&format!("name=\"fiscal_mode\" value=\"{checked}\" checked")),
            "{case}: {flow}"
        );
        assert!(
            !flow.contains(&format!(
                "name=\"fiscal_mode\" value=\"{unchecked}\" checked"
            )),
            "{case}: {flow}"
        );
        if case == "fiscal only" {
            let note = flow
                .find(&format!(
                    "Для тестових кас у налаштуваннях шлюзу вказано робочий (не тестовий) \
                     сервер ДПС ({WRONG_TEST_SERVER})"
                ))
                .expect("the test mode's problem");
            assert!(
                flow.find("value=\"test\"").unwrap() < note,
                "under its radio"
            );
        }
    }
}

/// A gateway set up for the test server only, without the command API's address: its settings
/// are said plainly (the fiscal mode's problem under the fiscal radio only); the button that
/// would ask the tax service is disabled and typing in is the primary one; a FISCAL register —
/// one the service would not start with — is refused on the first screen, both ways; a test one
/// goes on.
#[tokio::test]
async fn a_register_the_service_would_not_start_with_is_refused_on_the_first_screen() {
    let s = stand_full(
        CommandUrl::None,
        Answer::Objects(OBJECTS.to_string()),
        Fiscal::Demo,
    )
    .await;
    let sentence = "Для фіскальних кас у налаштуваннях шлюзу вказано тестовий сервер ДПС \
                    (127.0.0.1:19443). Фіскальну касу з такою адресою додати не можна. Для \
                    адміністратора: адреса ДПС у prro.toml.";
    let entry = s.page("/nova-kasa").await;
    let flow = flow_part(&entry.body);
    let fiscal_at = flow.find("value=\"prod\"").unwrap();
    let test_at = flow.find("value=\"test\"").unwrap();
    let note_at = flow.find(sentence).expect("the fiscal mode's problem");
    assert!(
        fiscal_at < note_at && note_at < test_at,
        "under the fiscal radio"
    );
    assert_eq!(
        flow.matches("flow-note").count(),
        1,
        "the test mode is fine"
    );
    let text = visible_text(flow);
    assert!(
        text.contains("Налаштування шлюзу:")
            && text.contains(
                "У налаштуваннях шлюзу не вказано адресу довідника кас ДПС, тому завантажити \
                 список кас не вдасться — дані каси треба ввести вручну. Для адміністратора: \
                 prro.toml, [supervisor.dps] command_url."
            ),
        "{text}"
    );
    assert!(flow.contains(
        "<button type=\"submit\" class=\"secondary\" disabled>Завантажити дані з ДПС</button>"
    ));
    assert!(flow.contains(
        "<button type=\"submit\" name=\"vruchnu\" value=\"1\">Ввести дані каси вручну</button>"
    ));

    let key = s.key_of("Олена Бойова").await;
    for manual in [false, true] {
        let mut fields = vec![("key", key.as_str()), ("fiscal_mode", "prod")];
        if manual {
            fields.push(("vruchnu", "1"));
        }
        let r = s.first(&fields, None).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{manual}: {}", r.body);
        assert!(r.location().is_none());
        assert!(visible_text(&r.body).contains(sentence), "{}", r.body);
    }
    assert_eq!(s.state.new_register_drafts(), 0, "nothing begun");

    let r = s
        .first(
            &[("key", &key), ("fiscal_mode", "test"), ("vruchnu", "1")],
            None,
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
}

// ── «Додати касу» whose request is dropped half-way ─────────────────────────────────────────

/// How long a test waits for something the flow does at once — a bound, so that a flow that
/// never does it fails the test instead of hanging it.
const WAIT: Duration = Duration::from_secs(10);

/// The service's own key loader that, armed, parks the next load until released — the point of
/// «Додати касу» where the register is already added and its cashier not yet
/// (`register_operator` opens the key just before it writes the cashier) — or panics there.
#[derive(Default)]
struct HoldingLoader {
    armed: AtomicBool,
    panic_next: AtomicBool,
    reached: Notify,
    release: Notify,
}

#[async_trait]
impl OperatorKeyLoader for HoldingLoader {
    async fn load(
        &self,
        operator_id: &str,
        key_path: &Path,
        password: &[u8],
    ) -> Result<SigningContext, KeyLoadFailure> {
        if self.panic_next.swap(false, Ordering::SeqCst) {
            panic!("test loader: a panic while the cashier is being added");
        }
        if self.armed.swap(false, Ordering::SeqCst) {
            self.reached.notify_one();
            self.release.notified().await;
        }
        prro::runtime::key_loader::JksOperatorKeyLoader
            .load(operator_id, key_path, password)
            .await
    }
}

/// A new uploaded key up to the review of register 4000000011; the draft id and the final form.
async fn up_to_the_review(s: &Stand) -> (String, Vec<(&'static str, String)>) {
    let r = s
        .first(
            &[
                ("key", "new"),
                ("password", PASSWORD),
                ("fiscal_mode", "prod"),
            ],
            Some(("kasyr.jks", &new_key())),
        )
        .await;
    let d = draft_of(&r);
    let r = s
        .form("/nova-kasa/kasa/obraty", &d, &[("fn", "4000000011")])
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert!(
        r.location()
            .is_some_and(|at| at.starts_with("/nova-kasa/perevirka")),
        "the pick leads to the review: {:?}",
        r.location()
    );
    let mut fields = vec![
        ("csrf", s.csrf.clone()),
        ("d", d.clone()),
        ("cashier_name", HOLDER.to_string()),
    ];
    fields.extend(REVIEW_FIELDS.iter().map(|(k, v)| (*k, v.to_string())));
    (d, fields)
}

/// The browser goes away while «Додати касу» is half-way — the register added, its cashier not
/// yet — and the request is dropped there, as the server drops the request of a client that is
/// gone (here: its task aborted where it waits). The adding still finishes: the cashier is
/// registered, his uploaded key file stays in the keys folder, the draft is done with. (It used
/// to be cut off there: a register without its cashier, and the key file taken out again.)
#[tokio::test]
async fn a_dropped_request_does_not_cut_the_adding_off_half_way() {
    let loader = Arc::new(HoldingLoader::default());
    let s = stand_loaded(
        CommandUrl::Stub,
        Answer::Objects(OBJECTS.to_string()),
        Fiscal::Production,
        loader.clone(),
        None,
    )
    .await;
    let (_, fields) = up_to_the_review(&s).await;
    let fields: Vec<(&str, &str)> = fields.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let request = post("/nova-kasa/perevirka", Some(&s.cookie), &fields);

    loader.armed.store(true, Ordering::SeqCst);
    let router = s.router.clone();
    let in_flight = tokio::spawn(async move { router.oneshot(request).await });
    // Bounded: an adding that never gets as far as the cashier's key fails here at once — it
    // does not leave the test waiting for a key that is never opened.
    if tokio::time::timeout(WAIT, loader.reached.notified())
        .await
        .is_err()
    {
        let answered = if in_flight.is_finished() {
            match in_flight.await {
                Ok(Ok(r)) => format!("answered {}", r.status()),
                _ => "failed".to_string(),
            }
        } else {
            in_flight.abort();
            "was still running".to_string()
        };
        panic!(
            "«Додати касу» did not get as far as the cashier's key within {WAIT:?}: the request \
             {answered}"
        );
    }
    assert!(
        s.registers()
            .await
            .contains(&("4000000011".to_string(), "prod".to_string())),
        "parked after the register was added"
    );
    // The client is gone: the request's future is dropped where it waits.
    in_flight.abort();
    match in_flight.await {
        Err(e) => assert!(e.is_cancelled(), "{e}"),
        Ok(_) => panic!("the request was not dropped"),
    }
    loader.release.notify_one();
    tokio::time::timeout(WAIT, s.state.settings_idle())
        .await
        .expect("the adding finished: its settings lock was given back");

    assert_eq!(
        s.cashiers("4000000011").await.len(),
        1,
        "the cashier is registered"
    );
    assert!(
        s.keys_dir.join("kasyr.jks").exists(),
        "his key file stays in the keys folder"
    );
    assert_eq!(s.state.new_register_drafts(), 0, "the draft is done with");
}

/// A panic while the register is being added is the generic failure page — never a success.
#[tokio::test]
async fn a_panic_while_adding_is_the_failure_page_never_a_success() {
    let loader = Arc::new(HoldingLoader::default());
    let s = stand_loaded(
        CommandUrl::Stub,
        Answer::Objects(OBJECTS.to_string()),
        Fiscal::Production,
        loader.clone(),
        None,
    )
    .await;
    let (_, fields) = up_to_the_review(&s).await;
    let fields: Vec<(&str, &str)> = fields.iter().map(|(k, v)| (*k, v.as_str())).collect();
    loader.panic_next.store(true, Ordering::SeqCst);
    let r = send(
        &s.router,
        post("/nova-kasa/perevirka", Some(&s.cookie), &fields),
    )
    .await;
    assert_eq!(r.status, StatusCode::INTERNAL_SERVER_ERROR, "{}", r.body);
    let text = visible_text(&r.body);
    assert!(
        text.contains("Помилка") && !text.contains("додано"),
        "{text}"
    );
    tokio::time::timeout(WAIT, s.state.settings_idle())
        .await
        .expect("the settings lock was given back");
    assert!(s.cashiers("4000000011").await.is_empty());
    assert!(
        !s.keys_dir.join("kasyr.jks").exists(),
        "the uploaded key file is taken out again"
    );
}

// ── what the mutation gate found unpinned (PR #560): each a thing a person sees ──────────────

/// A known key's draft up to the review of register 4000000011 (the third screen); its id.
async fn at_the_review(s: &Stand) -> String {
    let key = s.key_of("Олена Бойова").await;
    let r = s
        .first(&[("key", &key), ("fiscal_mode", "prod")], None)
        .await;
    let d = draft_of(&r);
    let r = s
        .form("/nova-kasa/kasa/obraty", &d, &[("fn", "4000000011")])
        .await;
    assert!(
        r.location()
            .is_some_and(|at| at.starts_with("/nova-kasa/perevirka")),
        "at the review: {:?} {}",
        r.location(),
        r.body
    );
    d
}

/// A browser posts the file field even when no file was chosen: a part with an empty name and
/// no bytes. That is no file — a key chosen from the list goes on; it is not «a key AND a
/// file».
#[tokio::test]
async fn an_empty_file_field_is_no_file() {
    let s = stand(CommandUrl::Stub).await;
    let key = s.key_of("Олена Бойова").await;
    let r = s
        .first(
            &[("key", &key), ("fiscal_mode", "prod")],
            Some(("", &b""[..])),
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", visible_text(&r.body));
}

/// A file the person chose is that file even when it is empty: it is judged (not a key) — not
/// taken for no file at all.
#[tokio::test]
async fn a_chosen_but_empty_key_file_is_judged_not_taken_for_none() {
    let s = stand(CommandUrl::Stub).await;
    let r = s
        .first(
            &[
                ("key", "new"),
                ("password", PASSWORD),
                ("fiscal_mode", "prod"),
            ],
            Some(("kasyr.jks", &b""[..])),
        )
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);
    let text = visible_text(&r.body);
    assert!(
        text.contains("Файл не схожий на ключ, який шлюз уміє відкрити"),
        "{text}"
    );
    assert!(!text.contains("Не заповнено"), "{text}");
}

/// «Give the key file and its password again» is said only when a file came with the form (the
/// gateway keeps neither) — not when no file was given at all.
#[tokio::test]
async fn give_the_file_again_is_said_only_when_a_file_came() {
    let s = stand(CommandUrl::Stub).await;
    let r = s
        .first(&[("key", "new"), ("fiscal_mode", "prod")], None)
        .await;
    let text = visible_text(&r.body);
    assert!(
        text.contains("Не заповнено: файл ключа, пароль до ключа."),
        "{text}"
    );
    assert!(!text.contains("вкажіть їх ще раз"), "no file came: {text}");

    let r = s
        .first(
            &[("key", "new"), ("fiscal_mode", "prod")],
            Some(("kasyr.jks", &new_key())),
        )
        .await;
    let text = visible_text(&r.body);
    assert!(
        text.contains("Не заповнено: пароль до ключа.")
            && text.contains("Файл ключа й пароль шлюз не зберігає — вкажіть їх ще раз."),
        "a file came: {text}"
    );
}

/// The key list keeps the person's choice: «Новий ключ» on the entry page; after a refusal, the
/// known key chosen — that option and no other is `selected`.
#[tokio::test]
async fn the_key_list_keeps_the_choice() {
    let s = stand(CommandUrl::Stub).await;
    let entry = s.page("/nova-kasa").await;
    let flow = flow_part(&entry.body);
    assert_eq!(flow.matches(" selected>").count(), 1, "{flow}");
    assert!(flow.contains("<option value=\"new\" selected>"), "{flow}");

    let key = s.key_of("Олена Бойова").await;
    let r = s.first(&[("key", &key)], None).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "no mode: refused");
    let flow = flow_part(&r.body);
    assert_eq!(flow.matches(" selected>").count(), 1, "{flow}");
    assert!(
        flow.contains(&format!("<option value=\"{key}\" selected>")),
        "{flow}"
    );
}

/// The PC-clock line of the gateway's settings: nothing while no check has gone without an
/// answer; from the first check without one, the sentence with the count.
#[tokio::test]
async fn the_clock_check_line_appears_from_the_first_check_without_an_answer() {
    let check = ClockCheck::default();
    let s = stand_loaded(
        CommandUrl::Stub,
        Answer::Objects(OBJECTS.to_string()),
        Fiscal::Production,
        Arc::new(prro::runtime::key_loader::JksOperatorKeyLoader),
        Some(check.clone()),
    )
    .await;
    let entry = visible_text(&s.page("/nova-kasa").await.body);
    assert!(
        !entry.contains("пройшли без відповіді") && !entry.contains("Налаштування шлюзу:"),
        "no check without an answer yet: {entry}"
    );

    // One check without an answer: the tax service's address is a closed local port.
    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = closed.local_addr().unwrap().port();
    drop(closed);
    let cfg = AppConfig::from_toml(&config_toml(s.dir.path())).unwrap();
    let client = UnsignedCommandClient::new(CommandClientSettings::new(format!(
        "http://127.0.0.1:{port}/fs/cmd"
    )));
    check_once(
        &s.main,
        &cfg.supervisor,
        &client,
        s.clock.as_ref(),
        Duration::from_secs(60),
        &check,
    )
    .await;
    assert_eq!(check.status().consecutive_failures, 1);
    let entry = visible_text(&s.page("/nova-kasa").await.body);
    assert!(
        entry.contains("Останні перевірки годинника за ДПС (1) пройшли без відповіді"),
        "{entry}"
    );
}

/// A failure page keeps its own status: when the gateway's data cannot be read, a page of the
/// flow is the error page (500) — not the flow's «gone» (410) it would otherwise be.
#[tokio::test]
async fn a_failure_page_keeps_its_status() {
    let s = stand(CommandUrl::Stub).await;
    s.secure.close().await;
    let r = s.page("/nova-kasa/kasa?d=no-such-draft").await;
    assert_eq!(r.status, StatusCode::INTERNAL_SERVER_ERROR, "{}", r.body);
    assert!(visible_text(&r.body).contains("Помилка"), "{}", r.body);
}

/// A known key that no longer opens (its file gone) is refused on the first screen in the
/// gateway's words for that.
#[tokio::test]
async fn a_known_key_whose_file_is_gone_is_refused_in_plain_words() {
    let s = stand(CommandUrl::Stub).await;
    let key = s.key_of("Олена Бойова").await;
    std::fs::remove_file(s.dir.path().join("keys").join("prod.pfx")).unwrap();
    let r = s
        .first(&[("key", &key), ("fiscal_mode", "prod")], None)
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);
    let text = visible_text(&r.body);
    assert!(
        text.contains("Файл ключа не знайдено або його не вдалося прочитати — перевірте шлях."),
        "{text}"
    );
}

/// Each register of the list carries its name as the tax service gives it.
#[tokio::test]
async fn a_listed_register_carries_its_name() {
    let s = stand(CommandUrl::Stub).await;
    let key = s.key_of("Олена Бойова").await;
    let r = s
        .first(&[("key", &key), ("fiscal_mode", "prod")], None)
        .await;
    let page = s.follow(&r).await;
    for row in ["4000000011</b> · Каса 1", "4000000014</b> · Каса 4"] {
        assert!(page.body.contains(row), "{row}: {}", page.body);
    }
}

/// The search field counts every row the list shows — the registers to pick AND those already
/// in this gateway: nine rows, four of them already added, get it.
#[tokio::test]
async fn the_search_field_counts_the_registers_already_added_too() {
    let s = stand_with(CommandUrl::Stub, Answer::Objects(many(9))).await;
    for f in ["4000000101", "4000000102", "4000000103", "4000000104"] {
        register(&s.main, f, "prod").await;
    }
    let key = s.key_of("Олена Бойова").await;
    let r = s
        .first(&[("key", &key), ("fiscal_mode", "prod")], None)
        .await;
    let page = s.follow(&r).await;
    assert_eq!(
        page.body.matches("name=\"fn\" value=\"").count(),
        5,
        "five to pick"
    );
    assert!(
        page.body.contains("Пошук за номером або адресою"),
        "nine rows: the search field"
    );
}

/// From the review, the register screen opens again (the «Змінити касу» link): its list is
/// shown, it does not send the person back to the review.
#[tokio::test]
async fn the_register_screen_opens_again_from_the_review() {
    let s = stand(CommandUrl::Stub).await;
    let d = at_the_review(&s).await;
    let page = s.page(&format!("/nova-kasa/kasa?d={d}")).await;
    assert_eq!(page.status, StatusCode::OK, "{:?}", page.location());
    assert!(page.body.contains("name=\"fn\" value=\"4000000014\""));
}

/// From the review, «Запитати ДПС ще раз» on the register screen asks again and comes back to
/// the register screen.
#[tokio::test]
async fn asking_again_after_the_review_asks() {
    let s = stand(CommandUrl::Stub).await;
    let d = at_the_review(&s).await;
    let before = s.requests().await.len();
    let r = s.form("/nova-kasa/kasa/z-dps", &d, &[]).await;
    assert!(
        r.location()
            .is_some_and(|at| at.starts_with("/nova-kasa/kasa?")),
        "back to the register screen: {:?}",
        r.location()
    );
    assert_eq!(s.requests().await.len(), before + 1, "asked once more");
}

/// From the review, a register typed in on the register screen replaces the picked one.
#[tokio::test]
async fn a_register_typed_in_after_the_review_replaces_the_picked_one() {
    let s = stand(CommandUrl::Stub).await;
    let d = at_the_review(&s).await;
    let r = s
        .form(
            "/nova-kasa/kasa",
            &d,
            &[
                ("fn", "4000000031"),
                ("tax_number", "12345678"),
                ("org_name", "ТОВ Тест"),
                ("point_name", "Магазин 1"),
                ("org_address", "м. Київ"),
            ],
        )
        .await;
    assert!(
        r.location()
            .is_some_and(|at| at.starts_with("/nova-kasa/perevirka")),
        "{:?} {}",
        r.location(),
        r.body
    );
    let text = visible_text(&s.page(&format!("/nova-kasa/perevirka?d={d}")).await.body);
    assert!(
        text.contains("4000000031") && !text.contains("4000000011"),
        "{text}"
    );
}

/// The header a register is added with must be whole. Typed in without a requisite — refused on that
/// very screen, by the field's name, with what was typed; picked from the tax service's list, which
/// has no address of it — refused at the review with the way out. No register is added.
#[tokio::test]
async fn a_register_without_a_whole_header_is_refused_where_it_can_be_filled() {
    let answer = Answer::Objects(OBJECTS.replace("м. Київ, вул. Тестова, 1", ""));
    let s = stand_with(CommandUrl::Stub, answer).await;
    let before = s.registers().await;
    let d = at_the_review(&s).await;
    let mut fields = vec![("cashier_name", "Олена Бойова")];
    fields.extend(REVIEW_FIELDS);
    let r = s.form("/nova-kasa/perevirka", &d, &fields).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);
    let text = visible_text(&r.body);
    assert!(
        text.contains("Поле «Адреса» порожнє")
            && text.contains("Поверніться до кроку «Каса» і введіть дані каси вручну."),
        "{text}"
    );

    for (org, point, address, says) in [
        ("", "Кіоск", "м. Київ", "Поле «Назва підприємства» порожнє"),
        ("ТОВ Тест", "", "м. Київ", "Поле «Назва точки» порожнє"),
        ("ТОВ Тест", "Кіоск", " ", "Поле «Адреса» порожнє"),
        ("ТОВ Тест", "Кіоск", "Київ → Львів", "символ «→»"),
    ] {
        let fields = [
            ("fn", "4000000031"),
            ("tax_number", "12345678"),
            ("org_name", org),
            ("point_name", point),
            ("org_address", address),
        ];
        let r = s.form("/nova-kasa/kasa", &d, &fields).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{says}: {}", r.body);
        assert!(visible_text(&r.body).contains(says), "{says}: {}", r.body);
        assert!(r.body.contains("value=\"4000000031\""), "typed comes back");
    }
    assert_eq!(s.registers().await, before);
}

/// The review's offline box is what the register gets: ticked — it may work offline; not
/// ticked — it may not.
#[tokio::test]
async fn the_offline_box_is_what_the_register_gets() {
    let s = stand(CommandUrl::Stub).await;
    for (fiscal_number, offline) in [("4000000011", true), ("4000000014", false)] {
        let key = s.key_of("Олена Бойова").await;
        let r = s
            .first(&[("key", &key), ("fiscal_mode", "prod")], None)
            .await;
        let d = draft_of(&r);
        s.form("/nova-kasa/kasa/obraty", &d, &[("fn", fiscal_number)])
            .await;
        let mut fields = vec![
            ("cashier_name", "Олена Бойова"),
            ("min_offline_codes", "0"),
            ("max_offline_codes", "0"),
        ];
        if offline {
            fields.push(("offline_enabled", "1"));
        }
        let r = s.form("/nova-kasa/perevirka", &d, &fields).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        let got: bool = sqlx::query_scalar(
            "SELECT offline_enabled FROM fiscal_number_config WHERE fiscal_number = ?",
        )
        .bind(fiscal_number)
        .fetch_one(&s.main)
        .await
        .unwrap();
        assert_eq!(got, offline, "{fiscal_number}");
    }
}

/// The value of the hidden field `name` in `html` (the first one), as the browser would send it.
fn hidden_value(html: &str, name: &str) -> Option<String> {
    let marker = format!("<input type=\"hidden\" name=\"{name}\" value=\"");
    let start = html.find(&marker)? + marker.len();
    let end = html[start..].find('"')? + start;
    Some(html[start..end].to_string())
}

/// The POST form of a page that goes to `action`, up to its end.
fn post_form<'a>(html: &'a str, action: &str) -> &'a str {
    let marker = format!("<form method=\"post\" action=\"{action}\"");
    let start = html
        .find(&marker)
        .unwrap_or_else(|| panic!("a form to {action}: {html}"));
    let end = html[start..].find("</form>").expect("the form's end") + start;
    &html[start..end]
}

/// The hidden fields a form carries, as the browser sends them back.
fn carried(form: &str) -> Vec<(&'static str, String)> {
    ["csrf", "d"]
        .into_iter()
        .filter_map(|name| hidden_value(form, name).map(|v| (name, v)))
        .collect()
}

/// The key step opens again for a draft (the step bar's «1 Ключ», the review's «Змінити»): it
/// answers the page itself, with its form — the draft's id in it, the key chosen before offered
/// and selected, the mode kept — and that form, sent back as it is, goes on to the register step.
#[tokio::test]
async fn the_key_step_opens_again_for_a_draft_and_its_form_goes_on() {
    let s = stand(CommandUrl::Stub).await;
    let key = s.key_of("Олена Бойова").await;
    let r = s
        .first(&[("key", &key), ("fiscal_mode", "prod")], None)
        .await;
    let d = draft_of(&r);

    let page = s.page(&format!("/nova-kasa/klyuch?d={d}")).await;
    assert_eq!(page.status, StatusCode::OK, "{:?}", page.location());
    let form = post_form(&page.body, "/nova-kasa/klyuch");
    assert_eq!(
        hidden_value(form, "d").as_deref(),
        Some(d.as_str()),
        "{form}"
    );
    assert_eq!(
        hidden_value(form, "csrf").as_deref(),
        Some(s.csrf.as_str()),
        "{form}"
    );
    assert!(
        form.contains("<option value=\"current\" selected>"),
        "{form}"
    );
    assert!(
        form.contains("name=\"fiscal_mode\" value=\"prod\" checked"),
        "{form}"
    );

    let csrf = hidden_value(form, "csrf").unwrap_or_default();
    let r = s
        .first_as(
            &s.cookie,
            &csrf,
            &[("d", &d), ("key", "current"), ("fiscal_mode", "prod")],
            None,
        )
        .await;
    assert!(
        r.location()
            .is_some_and(|at| at.starts_with(&format!("/nova-kasa/kasa?d={d}"))),
        "{:?} {}",
        r.location(),
        r.body
    );
}

/// What the next step needs is in the page's forms: the register screen's forms (the pick and
/// the typed-in one) and the review's carry the session's token and the draft's id as hidden
/// fields — and the steps taken with exactly what the pages carried arrive where they should:
/// the pick at the review, «Додати касу» at the register added.
#[tokio::test]
async fn the_pages_forms_carry_what_the_next_step_needs() {
    let s = stand(CommandUrl::Stub).await;
    let key = s.key_of("Олена Бойова").await;
    let r = s
        .first(&[("key", &key), ("fiscal_mode", "prod")], None)
        .await;
    let d = draft_of(&r);
    let expected = vec![("csrf", s.csrf.clone()), ("d", d.clone())];

    let list = s.follow(&r).await;
    let pick = post_form(&list.body, "/nova-kasa/kasa/obraty");
    assert_eq!(carried(pick), expected, "the pick: {pick}");
    let typed = post_form(&list.body, "/nova-kasa/kasa");
    assert_eq!(carried(typed), expected, "typed in: {typed}");

    let mut fields = carried(pick);
    fields.push(("fn", "4000000011".to_string()));
    let fields: Vec<(&str, &str)> = fields.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let r = send(
        &s.router,
        post("/nova-kasa/kasa/obraty", Some(&s.cookie), &fields),
    )
    .await;
    assert!(
        r.location()
            .is_some_and(|at| at.starts_with("/nova-kasa/perevirka")),
        "the pick with the page's own fields: {:?} {}",
        r.location(),
        r.body
    );

    let review = s.follow(&r).await;
    let add = post_form(&review.body, "/nova-kasa/perevirka");
    assert_eq!(carried(add), expected, "the review: {add}");
    let mut fields = carried(add);
    fields.push(("cashier_name", "Олена Бойова".to_string()));
    fields.extend(REVIEW_FIELDS.iter().map(|(k, v)| (*k, v.to_string())));
    let fields: Vec<(&str, &str)> = fields.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let r = send(
        &s.router,
        post("/nova-kasa/perevirka", Some(&s.cookie), &fields),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert!(
        visible_text(&r.body).contains("Касу 4000000011 додано"),
        "«Додати касу» with the review's own fields"
    );
}

/// From the review, another register picked from the list replaces the one picked before.
#[tokio::test]
async fn a_register_picked_after_the_review_replaces_the_picked_one() {
    let s = stand(CommandUrl::Stub).await;
    let d = at_the_review(&s).await;
    let r = s
        .form("/nova-kasa/kasa/obraty", &d, &[("fn", "4000000014")])
        .await;
    assert!(
        r.location()
            .is_some_and(|at| at.starts_with("/nova-kasa/perevirka")),
        "{:?} {}",
        r.location(),
        r.body
    );
    let text = visible_text(&s.page(&format!("/nova-kasa/perevirka?d={d}")).await.body);
    assert!(
        text.contains("4000000014") && !text.contains("4000000011"),
        "{text}"
    );
}

/// A draft refused at the review (something missing) keeps the time it had left: a moment later
/// — the runtime's timers given the chance to fire — it is still there, and «Додати касу» with
/// what was missing adds the register.
#[tokio::test]
async fn a_draft_refused_at_the_review_is_still_there_a_moment_later() {
    let s = stand(CommandUrl::Stub).await;
    let d = at_the_review(&s).await;
    let mut fields = vec![("cashier_name", "")];
    fields.extend(REVIEW_FIELDS);
    let r = s.form("/nova-kasa/perevirka", &d, &fields).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);

    // A sweep due now fires within this; the draft's own is some fifteen minutes away.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        s.state.new_register_drafts(),
        1,
        "still there a moment later"
    );

    let mut fields = vec![("cashier_name", "Олена Бойова")];
    fields.extend(REVIEW_FIELDS);
    let r = s.form("/nova-kasa/perevirka", &d, &fields).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert!(
        visible_text(&r.body).contains("Касу 4000000011 додано"),
        "{}",
        r.body
    );
}
