//! K6 — "Заповнити з ДПС" on the admin page's "Нова каса": a cashier's key the gateway knows
//! asks the tax service's `Objects` (signed, read-only) and a pick fills every field of the
//! form BUT the mode, which stays the operator's choice; the production directory's `Testing`
//! flag is only shown; "тестова" for a register filled from the production directory is
//! warned about (its demo instance must exist separately), never refused; a key of test
//! registers only asks the production directory too (the owner, 2026-12-16: "it is only
//! reading"); without the command API's address nothing is sent; no answer is a plain message.
//! Through the real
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

/// How the page shows the production directory's `Testing` flag (information only).
const TESTING_NOTE: &str = "ДПС позначає цю касу як тестову (Testing)";

/// The stub command API: `Objects` lists the key's registers. It would also answer
/// `TransactionsRegistrarState` — which the page must no longer ask.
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
    secure: SqlitePool,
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
        secure.clone(),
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
        secure,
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

    async fn list(&self, key: &str) -> Resp {
        send(
            &self.router,
            post(
                "/nova-kasa/z-dps",
                Some(&self.cookie),
                &[("csrf", &self.csrf), ("key", key)],
            ),
        )
        .await
    }

    async fn pick(&self, key: &str, fiscal_number: &str) -> Resp {
        send(
            &self.router,
            post(
                "/nova-kasa/z-dps/obraty",
                Some(&self.cookie),
                &[("csrf", &self.csrf), ("key", key), ("fn", fiscal_number)],
            ),
        )
        .await
    }

    /// "Додати касу" for `fiscal_number` in `mode`, with the hidden fields a pick left in the
    /// form (`picked`: the pick's page; `None` — a form typed by hand).
    async fn add(&self, fiscal_number: &str, mode: &str, picked: Option<&Resp>) -> Resp {
        let hidden = picked.map(|r| pick_markers(&r.body)).unwrap_or_default();
        let mut form = vec![
            ("csrf", self.csrf.as_str()),
            ("fn", fiscal_number),
            ("tax_number", "12345678"),
            ("fiscal_mode", mode),
            ("vat_payer_inn", "123456789012"),
            ("org_name", "ТОВ Ромашка"),
            ("point_name", "Магазин №1"),
            ("org_address", "м. Київ, вул. Тестова, 1"),
            ("offline_enabled", "1"),
            ("min_offline_codes", "0"),
            ("max_offline_codes", "0"),
        ];
        form.extend(hidden.iter().map(|(k, v)| (k.as_str(), v.as_str())));
        send(&self.router, post("/nova-kasa", Some(&self.cookie), &form)).await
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

/// The hidden `z_dps…` fields of the "Нова каса" form on a page: (name, value).
fn pick_markers(body: &str) -> Vec<(String, String)> {
    let marker = "<input type=\"hidden\" name=\"z_dps";
    body.match_indices(marker)
        .map(|(at, _)| {
            let tag = &body[at..at + body[at..].find('>').unwrap()];
            let attr = |name: &str| {
                let start = tag.find(&format!("{name}=\"")).unwrap() + name.len() + 2;
                tag[start..start + tag[start..].find('"').unwrap()].to_string()
            };
            (attr("name"), attr("value"))
        })
        .collect()
}

/// Which mode radio of the "Нова каса" form is checked.
fn checked_mode(body: &str) -> Option<&'static str> {
    let test = body.contains("name=\"fiscal_mode\" value=\"test\" required checked>");
    let prod = body.contains("name=\"fiscal_mode\" value=\"prod\" checked>");
    match (test, prod) {
        (true, false) => Some("test"),
        (false, true) => Some("prod"),
        (false, false) => None,
        (true, true) => panic!("both modes checked"),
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
    // The card asks for a key only — the mode is chosen in the form.
    let card = &page.body[page.body.find("/nova-kasa/z-dps").unwrap()..];
    assert!(!card.contains("name=\"fiscal_mode\""));
}

/// One key file that serves two registers is ONE key on the card — the oldest cashier's row —
/// with BOTH registers, each named once (mutation diff gate: `!` deleted in `known_keys` kept
/// only the first register, so the demo rule and the card would see half of what the key
/// serves).
#[tokio::test]
async fn one_key_on_two_registers_is_offered_once_with_both() {
    let s = stand(CommandUrl::Stub).await;
    register(&s.main, "4000000003", "prod").await;
    cashier(&s.secure, s.dir.path(), "4000000003", "Ірина Друга", "prod").await;
    let page = send(&s.router, get("/nova-kasa", Some(&s.cookie))).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let text = visible_text(&page.body);
    assert!(
        text.contains("Олена Бойова — каси 4000000001, 4000000003"),
        "{text}"
    );
    assert!(
        !text.contains("Ірина Друга"),
        "the same key file is one key, not two: {text}"
    );
}

#[tokio::test]
async fn a_production_key_lists_its_registers_with_one_signed_objects() {
    let s = stand(CommandUrl::Stub).await;
    let key = s.key_of("Олена Бойова").await;
    let r = s.list(&key).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let text = visible_text(&r.body);
    for shown in [
        "Каси ключа «Олена Бойова» у ДПС",
        "4000000011",
        "Каса 1",
        "Магазин №1",
        "м. Київ, вул. Тестова, 1",
        "12345678",
        "закрита",
        "уже в шлюзі",
    ] {
        assert!(text.contains(shown), "{shown}: {text}");
    }
    // The flag is information: shown for the one register flagged, nothing for the rest.
    assert_eq!(text.matches(TESTING_NOTE).count(), 1, "{text}");
    assert_eq!(
        r.body.matches("/nova-kasa/z-dps/obraty").count(),
        3,
        "open, not yet added"
    );
    assert!(
        !r.body.contains("type=\"hidden\" name=\"fiscal_mode\""),
        "a pick carries no mode"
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

/// The canary of the pre-selection: the mode follows the tax service's `Testing` flag (true
/// → "тестова", false → "фіскальна", absent → none); inverted, this turns RED.
#[tokio::test]
async fn a_pick_fills_the_form_and_preselects_the_mode_from_the_flag() {
    let s = stand(CommandUrl::Stub).await;
    let key = s.key_of("Олена Бойова").await;

    // Testing = false → "фіскальна".
    let r = s.pick(&key, "4000000011").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let text = visible_text(&r.body);
    assert!(
        text.contains("Поля заповнено з довідника фіскального сервера ДПС (каса 4000000011)"),
        "{text}"
    );
    assert!(
        text.contains("Режим «фіскальна» обрано за позначкою ДПС"),
        "{text}"
    );
    assert!(!text.contains(TESTING_NOTE), "not flagged: nothing shown");
    assert_eq!(form_fn(&r.body), "4000000011");
    assert_eq!(checked_mode(&r.body), Some("prod"));
    for value in [
        "name=\"tax_number\" inputmode=\"numeric\" required value=\"12345678\"",
        "name=\"vat_payer_inn\" inputmode=\"numeric\" value=\"123456789012\"",
        "name=\"org_name\" value=\"ТОВ &quot;Ромашка&quot;\"",
        "name=\"point_name\" value=\"Магазин №1\"",
        "name=\"org_address\" value=\"м. Київ, вул. Тестова, 1\"",
    ] {
        assert!(r.body.contains(value), "{value}: {}", r.body);
    }
    assert_eq!(
        pick_markers(&r.body),
        [
            ("z_dps".to_string(), "1".to_string()),
            ("z_dps_testing".to_string(), "0".to_string())
        ]
    );
    // Asked again at the pick — the browser's copy of the list is not the tax service's word.
    assert_eq!(s.requests().await.len(), 1);
    assert!(
        s.registers().await == [PROD_FN, TEST_FN],
        "the pick only fills the form"
    );

    // Testing = true → "тестова", and the flag is shown.
    let r = s.pick(&key, "4000000012").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert!(visible_text(&r.body).contains(TESTING_NOTE));
    assert_eq!(form_fn(&r.body), "4000000012");
    assert_eq!(checked_mode(&r.body), Some("test"));
    assert_eq!(pick_markers(&r.body)[1].1, "1");

    // No flag → no mode chosen; nothing more is asked.
    let r = s.pick(&key, "4000000014").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert!(!visible_text(&r.body).contains(TESTING_NOTE));
    assert!(visible_text(&r.body).contains("ДПС не позначила режим каси — оберіть його самі"));
    assert_eq!(checked_mode(&r.body), None);
    assert_eq!(
        pick_markers(&r.body),
        [("z_dps".to_string(), "1".to_string())]
    );
    let asked = s.requests().await;
    assert_eq!(asked.len(), 3, "one Objects a pick");
    assert!(asked
        .iter()
        .all(|q| !contains(&q.body, b"TransactionsRegistrarState")));

    // A register the key does not have, and a closed one, are refused.
    let r = s.pick(&key, "4000000099").await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert!(visible_text(&r.body).contains("Каси 4000000099 немає серед кас цього ключа"));
    let r = s.pick(&key, "4000000013").await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert!(visible_text(&r.body).contains("Каса 4000000013 у ДПС закрита"));
    assert_eq!(form_fn(&r.body), "");
    assert_eq!(checked_mode(&r.body), None);
}

const CONTRADICTS: &str = "Касу додано так, як ви обрали";
const DEMO_INSTANCE: &str = "«Тестова» в цьому шлюзі означає демо-сервер ДПС: демо-екземпляр \
                             цієї каси має існувати там окремо";

/// The canary of the contradiction warning: a mode that contradicts the picked register's
/// flag is added as chosen WITH a plain warning; a consistent one shows none. Not a refusal.
#[tokio::test]
async fn a_mode_against_the_flag_is_added_with_a_warning() {
    let s = stand(CommandUrl::Stub).await;
    let key = s.key_of("Олена Бойова").await;
    let mode_of = |fiscal_number: &'static str| {
        let main = s.main.clone();
        async move {
            sqlx::query_scalar::<_, String>(
                "SELECT fiscal_mode FROM fiscal_number_config WHERE fiscal_number = ?",
            )
            .bind(fiscal_number)
            .fetch_one(&main)
            .await
            .unwrap()
        }
    };

    // Flagged testing, added as "фіскальна": added, warned.
    let picked = s.pick(&key, "4000000012").await;
    let r = s.add("4000000012", "prod", Some(&picked)).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let text = visible_text(&r.body);
    assert!(text.contains("Касу 4000000012 додано"), "{text}");
    assert!(
        text.contains("ДПС позначає касу 4000000012 як тестову, а ви обрали режим «фіскальна»"),
        "{text}"
    );
    assert!(!text.contains(DEMO_INSTANCE), "{text}");
    assert_eq!(mode_of("4000000012").await, "prod");

    // Not flagged, added as "тестова": added, warned twice — against the flag, and the demo
    // instance must exist separately.
    let picked = s.pick(&key, "4000000011").await;
    let r = s.add("4000000011", "test", Some(&picked)).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let text = visible_text(&r.body);
    assert!(
        text.contains("ДПС позначає касу 4000000011 як фіскальну, а ви обрали режим «тестова»"),
        "{text}"
    );
    assert!(text.contains(DEMO_INSTANCE), "{text}");
    assert_eq!(mode_of("4000000011").await, "test");
}

/// A choice that agrees with the flag shows no warning; "тестова" without a flag keeps the
/// demo-instance warning only; a form typed by hand has none.
#[tokio::test]
async fn a_consistent_choice_shows_no_warning() {
    let s = stand(CommandUrl::Stub).await;
    let key = s.key_of("Олена Бойова").await;

    let picked = s.pick(&key, "4000000012").await;
    let r = s.add("4000000012", "test", Some(&picked)).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let text = visible_text(&r.body);
    assert!(text.contains("Касу 4000000012 додано"), "{text}");
    assert!(!text.contains(CONTRADICTS), "{text}");
    assert!(
        !text.contains(DEMO_INSTANCE),
        "flagged testing: test is consistent"
    );

    let picked = s.pick(&key, "4000000011").await;
    let r = s.add("4000000011", "prod", Some(&picked)).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let text = visible_text(&r.body);
    assert!(
        !text.contains(CONTRADICTS) && !text.contains(DEMO_INSTANCE),
        "{text}"
    );

    // No flag: nothing to contradict; "тестова" still warns about the demo instance.
    let picked = s.pick(&key, "4000000014").await;
    let r = s.add("4000000014", "test", Some(&picked)).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let text = visible_text(&r.body);
    assert!(!text.contains(CONTRADICTS), "{text}");
    assert!(text.contains(DEMO_INSTANCE), "{text}");

    // Typed by hand: no warning at all.
    let r = s.add("4000000015", "test", None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let text = visible_text(&r.body);
    assert!(
        !text.contains(CONTRADICTS) && !text.contains(DEMO_INSTANCE),
        "{text}"
    );
}

/// A key of test registers only (a "demo key") asks the production register directory like any
/// other — `Objects` is read-only and the directory lists test registers too, with their
/// `Testing` flag (the owner, 2026-12-16). The name is the old one (it pinned the opposite:
/// told so, nothing sent); the test inventory tracks names.
#[tokio::test]
async fn a_demo_key_is_told_so_and_nothing_is_sent() {
    let s = stand(CommandUrl::Stub).await;
    let key = s.key_of("Тарас Демо").await;
    let listed = s.list(&key).await;
    assert_eq!(listed.status, StatusCode::OK, "{}", listed.body);
    let text = visible_text(&listed.body);
    assert!(text.contains("Каси ключа «Тарас Демо» у ДПС"), "{text}");
    assert!(text.contains("4000000012"), "{text}");
    assert_eq!(text.matches(TESTING_NOTE).count(), 1, "{text}");
    let picked = s.pick(&key, "4000000012").await;
    assert_eq!(picked.status, StatusCode::OK, "{}", picked.body);
    assert_eq!(form_fn(&picked.body), "4000000012");
    assert_eq!(
        checked_mode(&picked.body),
        Some("test"),
        "pre-selected by the flag"
    );
    for r in [&listed, &picked] {
        let text = visible_text(&r.body);
        assert!(
            !text.contains("ключ тестових кас") && !text.contains(NOT_SUPPORTED_IN_DEMO),
            "{text}"
        );
    }
    let requests = s.requests().await;
    assert_eq!(requests.len(), 2, "the list, then the pick asks again");
    for request in &requests {
        assert_eq!(request.body.first(), Some(&0x30), "signed");
        assert!(contains(&request.body, br#""Command":"Objects""#));
    }
}

#[tokio::test]
async fn no_answer_is_a_plain_message() {
    let s = stand(CommandUrl::ClosedPort).await;
    let key = s.key_of("Олена Бойова").await;
    let r = s.list(&key).await;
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
    let r = s.pick(&key, "4000000011").await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert!(visible_text(&r.body).contains("ДПС відповіла помилкою (HTTP 500)"));
    assert_eq!(form_fn(&r.body), "");
}

#[tokio::test]
async fn without_a_command_address_nothing_is_asked() {
    let s = stand(CommandUrl::None).await;
    for name in ["Олена Бойова", "Тарас Демо"] {
        let key = s.key_of(name).await;
        for r in [s.list(&key).await, s.pick(&key, "4000000011").await] {
            assert_eq!(r.status, StatusCode::BAD_REQUEST, "{name}");
            assert!(
                visible_text(&r.body).contains("Адресу командного API ДПС не задано"),
                "{name}: {}",
                r.body
            );
        }
    }
    assert!(s.requests().await.is_empty());
}
