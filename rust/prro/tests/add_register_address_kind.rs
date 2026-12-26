//! A register whose mode is not of the kind of the DPS address the configuration gives that
//! mode is refused by `admin_w4_z0::add_fn_by` — before anything is written — at every entry
//! point on this branch: the command line (`prro admin add-fn`, `run_add_fn`) and the admin
//! page's «Нова каса» form. Added anyway, it stops the gateway's NEXT start: `supervisor::run`
//! makes the same check (`runtime::environment_guard::route`) over every register and does
//! not start (see `environment_guard::the_gateway_does_not_start_with_a_production_register_
//! on_a_test_endpoint`). A register of the address's kind is added as before — the kit's path
//! among them: TEST registers by `prro admin add-fn` on a gateway whose address is a test one.
//!
//! Nothing is dialled: every address is a loopback one where nothing listens, or under
//! `.invalid`. All numbers are invented.

mod admin_ui_common;
mod admin_ui_write_common;

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use prro::admin_ui::{self, AdminSettings, AdminUiState};
use prro::admin_w4_z0::{run_add_fn, AddFnArgs, CfgAdminError};
use prro::config::AppConfig;
use prro::db::models::enums::FiscalMode;
use prro::db::repositories::fiscal_number_config as fn_repo;
use prro::db::{open_pool, open_secure_pool};
use prro::runtime::environment_guard::EnvironmentError;
use prro::runtime::supervisor;
use prro::App;
use sqlx::SqlitePool;

use admin_ui_common::{post, send, visible_text};
use admin_ui_write_common::{config_toml, sign_in, NoNetwork};

/// A production-like address: a name that never resolves (RFC 6761).
const PRODUCTION_LIKE: &str = "https://fiscal.prod.invalid:443";

/// A loopback address (a TEST one) where nothing listens, for the rest of the test process:
/// a socket bound and never listening holds the port.
async fn test_address() -> String {
    let socket = tokio::net::TcpSocket::new_v4().expect("socket");
    socket
        .bind("127.0.0.1:0".parse().expect("addr"))
        .expect("bind");
    let addr: SocketAddr = socket.local_addr().expect("local_addr");
    std::mem::forget(socket);
    format!("http://{addr}")
}

fn slashes(p: &Path) -> String {
    p.display().to_string().replace('\\', "/")
}

/// A gateway with the supervisor on and `endpoint` as its DPS address (`None`: no address at
/// all): its config file beside its databases, which are migrated. The file's path and text.
async fn gateway(dir: &Path, endpoint: Option<&str>) -> (PathBuf, String) {
    let endpoint_line = endpoint
        .map(|e| format!("endpoint = \"{e}\"\n"))
        .unwrap_or_default();
    let text = format!(
        r#"
app_name = "prro"
version = "0.1.0"

[database]
db_path = "{db}"
secure_db_path = "{secure}"

[admin_ui]
enabled = false
listen = "127.0.0.1:8081"

[supervisor]
enabled = true

[supervisor.dps]
{endpoint_line}request_timeout_seconds = 2
"#,
        db = slashes(&dir.join("main.db")),
        secure = slashes(&dir.join("secure.db")),
    );
    let path = dir.join("prro.toml");
    std::fs::write(&path, &text).expect("write config");
    drop(
        App::boot(AppConfig::from_toml(&text).expect("cfg"))
            .await
            .expect("boot"),
    );
    (path, text)
}

fn args(fiscal_number: &str, mode: &str) -> AddFnArgs {
    AddFnArgs {
        fiscal_number: fiscal_number.into(),
        tax_number: "12345678".into(),
        fiscal_mode: mode.into(),
        vat_payer_inn: None,
        org_name: Some("ТОВ Тест".into()),
        point_name: Some("Магазин 1".into()),
        org_address: Some("м. Київ".into()),
        no_offline: false,
        national_check: false,
        tsp: false,
        min_offline_codes: 0,
        max_offline_codes: 0,
    }
}

/// The gateway's start (`App::boot` + `supervisor::run`, stopped after a moment).
async fn start(text: &str) -> anyhow::Result<()> {
    let app = App::boot(AppConfig::from_toml(text).expect("cfg"))
        .await
        .expect("boot");
    tokio::time::timeout(
        Duration::from_secs(20),
        supervisor::run(app, async {
            tokio::time::sleep(Duration::from_millis(300)).await;
        }),
    )
    .await
    .expect("the supervisor must not hang")
}

/// The register's row, its `ADMIN_FN_REGISTERED` rows, and all audit rows.
async fn written(db: &Path, fiscal_number: &str) -> (Option<FiscalMode>, i64, i64) {
    let pool = open_pool(db).await.expect("main db");
    let row = fn_repo::get(&pool, fiscal_number)
        .await
        .expect("read")
        .map(|r| r.fiscal_mode);
    let registered = count(
        &pool,
        "SELECT COUNT(*) FROM audit_log WHERE event_type = 'ADMIN_FN_REGISTERED'",
    )
    .await;
    let all = count(&pool, "SELECT COUNT(*) FROM audit_log").await;
    pool.close().await;
    (row, registered, all)
}

async fn count(pool: &SqlitePool, sql: &str) -> i64 {
    sqlx::query_scalar(sql)
        .fetch_one(pool)
        .await
        .expect("count")
}

// ── the command line ─────────────────────────────────────────────────────────────────────────

/// A FISCAL register on a gateway whose address is a test one: refused, with the start's own
/// reason, the neighbouring refusals' exit code, and nothing written (no row; no audit row —
/// the neighbouring refusals write none either); the gateway still starts.
#[tokio::test]
async fn the_command_line_refuses_a_fiscal_register_on_a_test_address_and_writes_nothing() {
    let dir = tempfile::tempdir().expect("tempdir");
    let address = test_address().await;
    let (cfg, text) = gateway(dir.path(), Some(&address)).await;
    let db = dir.path().join("main.db");
    run_add_fn(&cfg, args("4000000001", "test"))
        .await
        .expect("a test register");
    let before = written(&db, "4000000007").await;

    let refused = run_add_fn(&cfg, args("4000000007", "prod"))
        .await
        .expect_err("a fiscal register on a test address");
    assert!(
        matches!(
            &refused,
            CfgAdminError::AddressOfOtherKind(f, EnvironmentError::ProductionRegisterOnTestEndpoint { .. })
                if f == "4000000007"
        ),
        "{refused:?}"
    );
    assert_eq!(refused.exit_code(), 64, "as the neighbouring refusals");
    let said = refused.to_string();
    assert!(
        said.contains("4000000007") && said.contains("would not start"),
        "{said}"
    );
    assert_eq!(written(&db, "4000000007").await, before, "nothing written");
    assert_eq!(before.0, None);

    start(&text).await.expect("the gateway still starts");
}

/// The kit's path (`gateway-add-register.cmd`): TEST registers by `prro admin add-fn` on a
/// gateway whose address is a test one — added, audited, and the gateway starts with them.
#[tokio::test]
async fn the_command_line_adds_a_test_register_on_a_test_address() {
    let dir = tempfile::tempdir().expect("tempdir");
    let address = test_address().await;
    let (cfg, text) = gateway(dir.path(), Some(&address)).await;
    let db = dir.path().join("main.db");

    run_add_fn(&cfg, args("4000000001", "test"))
        .await
        .expect("a test register on a test address");
    run_add_fn(&cfg, args("4000000002", "test"))
        .await
        .expect("and another");
    let (row, registered, _) = written(&db, "4000000001").await;
    assert_eq!(row, Some(FiscalMode::Test));
    assert_eq!(registered, 2);

    start(&text)
        .await
        .expect("the gateway starts with its test registers");
}

/// The header's texts are kept as a document will carry them: a tab and a line break (as pasted from
/// a form) are a space each, in the organisation's name, the point's name and the address alike.
#[tokio::test]
async fn a_new_registers_header_is_kept_as_a_document_carries_it() {
    let dir = tempfile::tempdir().expect("tempdir");
    let address = test_address().await;
    let (cfg, _) = gateway(dir.path(), Some(&address)).await;
    let mut pasted = args("4000000001", "test");
    pasted.org_name = Some("ТОВ\t«Тест»\r\nта партнери".into());
    pasted.point_name = Some("Магазин\n1".into());
    pasted.org_address = Some("м. Київ,\tвул. Тестова, 1".into());
    run_add_fn(&cfg, pasted).await.expect("a test register");

    let pool = open_pool(&dir.path().join("main.db"))
        .await
        .expect("main db");
    let row = fn_repo::get(&pool, "4000000001")
        .await
        .expect("read")
        .expect("the register's row");
    pool.close().await;
    assert_eq!(row.org_name.as_deref(), Some("ТОВ «Тест» та партнери"));
    assert_eq!(row.point_name.as_deref(), Some("Магазин 1"));
    assert_eq!(
        row.org_address.as_deref(),
        Some("м. Київ, вул. Тестова, 1")
    );
}

/// A FISCAL register on a gateway whose address is a production one is added as before.
#[tokio::test]
async fn the_command_line_adds_a_fiscal_register_on_a_production_address() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (cfg, _) = gateway(dir.path(), Some(PRODUCTION_LIKE)).await;

    run_add_fn(&cfg, args("4000000007", "prod"))
        .await
        .expect("a fiscal register on a production address");
    let (row, registered, _) = written(&dir.path().join("main.db"), "4000000007").await;
    assert_eq!(row, Some(FiscalMode::Prod));
    assert_eq!(registered, 1);
}

/// No DPS address at all: the service does not start whatever its registers are, so the
/// register is not the cause — nothing is refused here (the start's own refusal stands).
#[tokio::test]
async fn without_a_dps_address_the_command_line_refuses_nothing() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (cfg, _) = gateway(dir.path(), None).await;

    run_add_fn(&cfg, args("4000000007", "prod"))
        .await
        .expect("no address: not refused");
    run_add_fn(&cfg, args("4000000001", "test"))
        .await
        .expect("no address: not refused");
}

// ── the admin page's «Нова каса» form ───────────────────────────────────────────────────────

struct Page {
    _dir: tempfile::TempDir,
    db: PathBuf,
    router: Router,
    cookie: String,
    csrf: String,
}

/// The admin page of a gateway whose DPS address is `endpoint` (the rest: the admin tests'
/// own config — its test registers' address is the demo server's, never dialled here).
async fn page_on(endpoint: &str) -> Page {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut cfg = AppConfig::from_toml(&config_toml(dir.path())).expect("config");
    cfg.supervisor.dps.endpoint = Some(endpoint.to_string());
    let main = open_pool(&cfg.database.db_path).await.expect("main");
    let secure = open_secure_pool(&cfg.database.secure_db_path)
        .await
        .expect("secure");
    let db = cfg.database.db_path.clone();
    let settings = AdminSettings {
        keys_dir: admin_ui::keys_dir_for(&cfg),
        config: cfg,
        loader: Arc::new(prro::runtime::key_loader::JksOperatorKeyLoader),
        provider: Arc::new(NoNetwork),
    };
    let state = AdminUiState::with_clock(
        main,
        secure,
        None,
        admin_ui_common::BOUND.parse().unwrap(),
        Arc::new(prro::services::time_budget::SystemClock),
        10,
    )
    .with_settings(settings);
    let router = admin_ui::router(state);
    let (cookie, csrf) = sign_in(&router).await;
    Page {
        _dir: dir,
        db,
        router,
        cookie,
        csrf,
    }
}

impl Page {
    /// «Додати касу» on the form; the page's text.
    async fn add(&self, fiscal_number: &str, mode: &str) -> String {
        let r = send(
            &self.router,
            post(
                "/nova-kasa",
                Some(&self.cookie),
                &[
                    ("csrf", self.csrf.as_str()),
                    ("fn", fiscal_number),
                    ("tax_number", "12345678"),
                    ("fiscal_mode", mode),
                    ("org_name", "ТОВ Тест"),
                    ("point_name", "Магазин 1"),
                    ("org_address", "м. Київ"),
                    ("offline_enabled", "1"),
                    ("min_offline_codes", "0"),
                    ("max_offline_codes", "0"),
                ],
            ),
        )
        .await;
        visible_text(&r.body)
    }
}

/// The form refuses a FISCAL register on a gateway whose address is a test one, in plain
/// words, and writes nothing.
#[tokio::test]
async fn the_new_register_form_refuses_a_fiscal_register_on_a_test_address() {
    let page = page_on(&test_address().await).await;
    let before = written(&page.db, "4000000007").await;

    let text = page.add("4000000007", "prod").await;
    assert!(
        text.contains(
            "Касу 4000000007 не додано: фіскальна каса, а адреса тестова — служба з такими \
             налаштуваннями не запуститься. Для адміністратора: адреса ДПС у prro.toml."
        ),
        "{text}"
    );
    assert!(!text.contains("Касу 4000000007 додано"), "{text}");
    assert_eq!(
        written(&page.db, "4000000007").await,
        before,
        "nothing written"
    );
    assert_eq!(before.0, None);
}

/// The form adds a register of the address's kind as before: a test one on a test address, a
/// fiscal one on a production address.
#[tokio::test]
async fn the_new_register_form_adds_a_register_of_the_addresss_kind() {
    let page = page_on(&test_address().await).await;
    let text = page.add("4000000001", "test").await;
    assert!(text.contains("Касу 4000000001 додано"), "{text}");
    assert_eq!(
        written(&page.db, "4000000001").await.0,
        Some(FiscalMode::Test)
    );

    let page = page_on(PRODUCTION_LIKE).await;
    let text = page.add("4000000007", "prod").await;
    assert!(text.contains("Касу 4000000007 додано"), "{text}");
    assert_eq!(
        written(&page.db, "4000000007").await.0,
        Some(FiscalMode::Prod)
    );
}
