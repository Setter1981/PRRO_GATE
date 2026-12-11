//! K6 — "Заповнити з ДПС" on the admin page's "Нова каса": a cashier's key the gateway knows
//! asks the tax service's `Objects` (signed, read-only) and a pick fills the form; the tax
//! service's test flag must agree with the chosen mode; a demo key is told the demo server
//! has no command API and nothing is sent; no answer is a plain message. Through the real
//! router, the service's own key loader and the repository's loadable test key
//! (`prro_crypto/tests/fixtures/test_key40a0.pfx` + its `.cer`, password `password`), and a
//! local stub of the command API.
//!
//! Nothing here reaches the tax service: the command API is the local stub (or a closed local
//! port); the fiscal address is under `.invalid` and never dialled. All names and numbers are
//! invented.

mod admin_ui_common;
mod admin_ui_write_common;

use std::path::Path;
use std::sync::Arc;

use axum::http::StatusCode;
use axum::Router;
use prro::admin_ui::{self, AdminSettings, AdminUiState};
use prro::config::AppConfig;
use prro::db::repositories::operators::{self, NewOperator};
use prro::db::{open_pool, open_secure_pool};
use prro::runtime::coding::Coding;
use prro::transports::dps_cmd::NOT_SUPPORTED_IN_DEMO;
use sqlx::SqlitePool;
use wiremock::matchers::any;
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use admin_ui_common::{get, post, send, visible_text, Resp};
use admin_ui_write_common::{config_toml, sign_in, NoNetwork};

const TEST_KEY: &[u8] = include_bytes!("../../prro_crypto/tests/fixtures/test_key40a0.pfx");
const TEST_CERT: &[u8] = include_bytes!("../../prro_crypto/tests/fixtures/test_key40a0.cer");
const PASSWORD: &str = "password";

/// A production register of the gateway (its cashier's key is a production key).
const PROD_FN: &str = "4000000001";
/// A test register of the gateway (its cashier's key serves test registers only).
const TEST_FN: &str = "4000000002";

/// The stub command API: `Objects` lists the key's registers; `TransactionsRegistrarState`
/// says the register is a test one.
struct DpsStub;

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

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

impl Respond for DpsStub {
    fn respond(&self, req: &Request) -> ResponseTemplate {
        if contains(&req.body, b"TransactionsRegistrarState") {
            ResponseTemplate::new(200).set_body_string("{\"ShiftState\":0,\"Testing\":true}")
        } else if contains(&req.body, b"Objects") {
            ResponseTemplate::new(200).set_body_string(OBJECTS)
        } else {
            ResponseTemplate::new(400).set_body_string("unknown command")
        }
    }
}

struct Stand {
    dir: tempfile::TempDir,
    main: SqlitePool,
    router: Router,
    stub: MockServer,
    cookie: String,
    csrf: String,
}

#[derive(Clone, Copy)]
enum CommandUrl {
    Stub,
    ClosedPort,
    None,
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
async fn cashier(secure: &SqlitePool, dir: &Path, fiscal_number: &str, name: &str, file: &str) {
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
            key_pass_enc: Coding::encode(PASSWORD.as_bytes()).unwrap(),
        },
    )
    .await
    .unwrap();
}

async fn stand(url: CommandUrl) -> Stand {
    let dir = tempfile::tempdir().unwrap();
    let stub = MockServer::start().await;
    Mock::given(any()).respond_with(DpsStub).mount(&stub).await;
    let mut cfg = AppConfig::from_toml(&config_toml(dir.path())).unwrap();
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
    cashier(&secure, dir.path(), PROD_FN, "Олена Бойова", "prod").await;
    cashier(&secure, dir.path(), TEST_FN, "Тарас Демо", "demo").await;
    let settings = AdminSettings {
        keys_dir: admin_ui::keys_dir_for(&cfg),
        config: cfg,
        loader: Arc::new(prro::runtime::key_loader::JksOperatorKeyLoader),
        provider: Arc::new(NoNetwork),
    };
    let state = AdminUiState::with_clock(
        main.clone(),
        secure,
        None,
        admin_ui_common::BOUND.parse().unwrap(),
        Arc::new(prro::services::time_budget::SystemClock),
        10,
    )
    .with_settings(settings);
    let router = admin_ui::router(state);
    let (cookie, csrf) = sign_in(&router).await;
    Stand {
        dir,
        main,
        router,
        stub,
        cookie,
        csrf,
    }
}

impl Stand {
    /// The `key` value the card offers for the cashier named `name`.
    async fn key_of(&self, name: &str) -> String {
        let page = send(&self.router, get("/nova-kasa", Some(&self.cookie))).await;
        let at = page.body.find(name).expect("the cashier is offered");
        let marker = "<option value=\"";
        let start = page.body[..at].rfind(marker).unwrap() + marker.len();
        let end = page.body[start..].find('"').unwrap() + start;
        page.body[start..end].to_string()
    }

    async fn list(&self, key: &str, mode: &str) -> Resp {
        send(
            &self.router,
            post(
                "/nova-kasa/z-dps",
                Some(&self.cookie),
                &[("csrf", &self.csrf), ("key", key), ("fiscal_mode", mode)],
            ),
        )
        .await
    }

    async fn pick(&self, key: &str, mode: &str, fiscal_number: &str) -> Resp {
        send(
            &self.router,
            post(
                "/nova-kasa/z-dps/obraty",
                Some(&self.cookie),
                &[
                    ("csrf", &self.csrf),
                    ("key", key),
                    ("fiscal_mode", mode),
                    ("fn", fiscal_number),
                ],
            ),
        )
        .await
    }

    async fn requests(&self) -> Vec<Request> {
        self.stub.received_requests().await.unwrap()
    }

    async fn registers(&self) -> Vec<String> {
        sqlx::query_scalar("SELECT fiscal_number FROM fiscal_number_config ORDER BY fiscal_number")
            .fetch_all(&self.main)
            .await
            .unwrap()
    }
}

/// The form's `fn` field holds `value`.
fn form_fn(body: &str) -> String {
    let marker = "name=\"fn\" inputmode=\"numeric\" required value=\"";
    let start = body.find(marker).expect("the register form") + marker.len();
    let end = body[start..].find('"').unwrap() + start;
    body[start..end].to_string()
}

#[tokio::test]
async fn the_card_offers_the_known_keys_never_their_files() {
    let s = stand(CommandUrl::Stub).await;
    let page = send(&s.router, get("/nova-kasa", Some(&s.cookie))).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let text = visible_text(&page.body);
    assert!(text.contains("Заповнити з ДПС"), "{text}");
    assert!(text.contains("Олена Бойова — каси 4000000001"), "{text}");
    assert!(text.contains("Тарас Демо — каси 4000000002"), "{text}");
    for secret in [".pfx", ".cer", s.dir.path().to_str().unwrap()] {
        assert!(!page.body.contains(secret), "{secret} on the page");
    }
    // (The PIN form's `type="password"` is markup; the key's password is no text of the page.)
    assert!(!text.contains(PASSWORD));
    assert!(
        s.requests().await.is_empty(),
        "opening the page asks nothing"
    );
}

#[tokio::test]
async fn a_production_key_lists_its_registers_with_one_signed_objects() {
    let s = stand(CommandUrl::Stub).await;
    let key = s.key_of("Олена Бойова").await;
    let r = s.list(&key, "prod").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let text = visible_text(&r.body);
    for shown in [
        "Каси ключа «Олена Бойова» у ДПС",
        "4000000011",
        "Каса 1",
        "Магазин №1",
        "м. Київ, вул. Тестова, 1",
        "12345678",
        "бойова",
        "тестова",
        "закрита",
        "уже в шлюзі",
        "перевіримо при виборі",
    ] {
        assert!(text.contains(shown), "{shown}: {text}");
    }
    assert_eq!(
        r.body.matches("/nova-kasa/z-dps/obraty").count(),
        3,
        "open, not yet added"
    );

    let requests = s.requests().await;
    assert_eq!(requests.len(), 1);
    let body = &requests[0].body;
    assert_eq!(
        body.first(),
        Some(&0x30),
        "signed: a CMS (DER SEQUENCE), not bare JSON"
    );
    assert!(contains(body, br#""Command":"Objects""#));
    assert!(!contains(body, PASSWORD.as_bytes()));
    assert!(
        s.registers().await == [PROD_FN, TEST_FN],
        "nothing is added"
    );
}

#[tokio::test]
async fn a_pick_fills_the_form_and_adds_nothing() {
    let s = stand(CommandUrl::Stub).await;
    let key = s.key_of("Олена Бойова").await;
    let r = s.pick(&key, "prod", "4000000011").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert!(visible_text(&r.body).contains("Поля заповнено з ДПС (каса 4000000011, бойова)"));
    assert_eq!(form_fn(&r.body), "4000000011");
    for value in [
        "name=\"tax_number\" inputmode=\"numeric\" required value=\"12345678\"",
        "value=\"prod\" checked",
        "name=\"vat_payer_inn\" inputmode=\"numeric\" value=\"123456789012\"",
        "name=\"org_name\" value=\"ТОВ &quot;Ромашка&quot;\"",
        "name=\"point_name\" value=\"Магазин №1\"",
        "name=\"org_address\" value=\"м. Київ, вул. Тестова, 1\"",
    ] {
        assert!(r.body.contains(value), "{value}: {}", r.body);
    }
    assert!(!r.body.contains("value=\"test\" required checked"));
    // Asked again at the pick — the browser's copy of the list is not the tax service's word.
    assert_eq!(s.requests().await.len(), 1);
    assert!(
        s.registers().await == [PROD_FN, TEST_FN],
        "the pick only fills the form"
    );

    // A register the key does not have, and a closed one, are refused.
    let r = s.pick(&key, "prod", "4000000099").await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert!(visible_text(&r.body).contains("Каси 4000000099 немає серед кас цього ключа"));
    let r = s.pick(&key, "prod", "4000000013").await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert!(visible_text(&r.body).contains("Каса 4000000013 у ДПС закрита"));
    assert_eq!(form_fn(&r.body), "");
}

/// The canary of the test-flag rule: without it each refusal below would fill the form.
#[tokio::test]
async fn the_tax_services_test_flag_must_agree_with_the_chosen_mode() {
    let s = stand(CommandUrl::Stub).await;
    let key = s.key_of("Олена Бойова").await;

    let r = s.pick(&key, "prod", "4000000012").await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);
    assert!(
        visible_text(&r.body)
            .contains("Каса 4000000012 у ДПС зареєстрована як тестова, а обрано режим «бойова»"),
        "{}",
        r.body
    );
    assert_eq!(form_fn(&r.body), "", "not filled");

    let r = s.pick(&key, "test", "4000000011").await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);
    assert!(
        visible_text(&r.body).contains("Каса 4000000011 у ДПС бойова, а обрано режим «тестова»")
    );
    assert_eq!(form_fn(&r.body), "");

    let r = s.pick(&key, "test", "4000000012").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(form_fn(&r.body), "4000000012");
    assert!(r.body.contains("value=\"test\" required checked"));

    // `Objects` without the flag: the register's own state is asked, and the rule holds.
    let before = s.requests().await.len();
    let r = s.pick(&key, "prod", "4000000014").await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);
    assert!(visible_text(&r.body).contains("Каса 4000000014 у ДПС зареєстрована як тестова"));
    let asked = s.requests().await;
    assert_eq!(
        asked.len(),
        before + 2,
        "Objects, then the register's state"
    );
    assert!(contains(
        &asked[before + 1].body,
        b"TransactionsRegistrarState"
    ));
    let r = s.pick(&key, "test", "4000000014").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(form_fn(&r.body), "4000000014");
}

#[tokio::test]
async fn a_demo_key_is_told_so_and_nothing_is_sent() {
    let s = stand(CommandUrl::Stub).await;
    let key = s.key_of("Тарас Демо").await;
    for r in [
        s.list(&key, "test").await,
        s.list(&key, "prod").await,
        s.pick(&key, "test", "4000000012").await,
    ] {
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);
        let text = visible_text(&r.body);
        assert!(
            text.contains("Ключ «Тарас Демо» — ключ тестових кас"),
            "{text}"
        );
        assert!(text.contains(NOT_SUPPORTED_IN_DEMO), "{text}");
    }
    assert!(
        s.requests().await.is_empty(),
        "no request may leave for a demo key"
    );
}

#[tokio::test]
async fn no_answer_is_a_plain_message() {
    let s = stand(CommandUrl::ClosedPort).await;
    let key = s.key_of("Олена Бойова").await;
    let r = s.list(&key, "prod").await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);
    assert!(
        r.body
            .contains("Не вдалося запитати ДПС: немає зв&#39;язку з її командним API"),
        "{}",
        r.body
    );
    assert!(
        !r.body.contains("127.0.0.1:"),
        "the address stays in the log"
    );

    let s = stand(CommandUrl::Stub).await;
    s.stub.reset().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(500).set_body_string("internal"))
        .mount(&s.stub)
        .await;
    let key = s.key_of("Олена Бойова").await;
    let r = s.pick(&key, "prod", "4000000011").await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert!(visible_text(&r.body).contains("ДПС відповіла помилкою (HTTP 500)"));
    assert_eq!(form_fn(&r.body), "");
}

#[tokio::test]
async fn without_a_command_address_nothing_is_asked() {
    let s = stand(CommandUrl::None).await;
    let key = s.key_of("Олена Бойова").await;
    let r = s.list(&key, "prod").await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert!(visible_text(&r.body).contains("Адресу командного API ДПС не задано"));
    assert!(s.requests().await.is_empty());
}
