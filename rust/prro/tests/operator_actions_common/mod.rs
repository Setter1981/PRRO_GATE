//! Harness of the operator-action tests (slice D): a folder with a config and real migrated
//! databases, one register; an in-process "service" (the app booted — the singleton lock —, the
//! service's mark, the ONE action runner, optionally its control channel on 127.0.0.1:0); the
//! admin page's router with that runner. Nothing goes to the network: the registry's tax-service
//! channel is a lazy one to a closed local port. A person's ruling asks the tax service first (bd
//! `PRRO_GATE-dv7n`): [`Stand::answered_by`] puts one on a local port, [`add_test_cashier`] gives the
//! register the key the question is signed with.
#![allow(dead_code)]

use std::collections::VecDeque;
use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

use axum::Router;
use prro::app::App;
use prro::config::AppConfig;
use prro::db::models::ids::DocumentId;
use prro::db::repositories::delivery_reservation::{self, NewReservation};
use prro::db::tx::with_immediate;
use prro::operator_actions::ActionRunner;
use prro::runtime::bindings::{BindingsRegistry, RegistryHandle};
use prro::runtime::control::{self, ControlState};
use prro::runtime::singleton::{self, PidLock};
use prro::transports::dps::gen::chk_income_service_server::{
    ChkIncomeService, ChkIncomeServiceServer,
};
use prro::transports::dps::gen::{
    check_response, Check, CheckRequest, CheckResponse, RroInfoResponse, StatusResponse,
};
use sqlx::SqlitePool;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::admin_ui_common::{get, post, send, BOUND};

pub const FN: &str = "4000000077";
/// The held document's local number in [`seed_pending`].
pub const HELD_LND: i64 = 17;
pub const RES_HEX: &str = "01010101010101010101010101010101";

pub fn config_toml(dir: &Path, control_enabled: bool) -> String {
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
listen = "127.0.0.1:18090"

[control]
enabled = {control_enabled}
listen = "127.0.0.1:0"

[supervisor]
enabled = true

[supervisor.dps]
endpoint = "http://127.0.0.1:9"
"#,
        main = p("main.db"),
        secure = p("secure.db"),
    )
}

/// A folder, its config, the migrated main database with one register (ONLINE, shift open).
pub struct Stand {
    pub dir: tempfile::TempDir,
    pub config_path: PathBuf,
    pub cfg: AppConfig,
    /// An observer pool on the main database (the test's own reads and seeding).
    pub pool: SqlitePool,
}

/// The two automatic settings are off here: what they do is not these tests' subject (a test of
/// theirs turns them on).
pub async fn stand(control_enabled: bool) -> Stand {
    let dir = tempfile::tempdir().expect("tempdir");
    let text = config_toml(dir.path(), control_enabled)
        + "\n[offline]\nauto_enter_on_unreachable = false\nauto_replenish_codes = false\n";
    let config_path = dir.path().join("prro.toml");
    std::fs::write(&config_path, &text).unwrap();
    let cfg = AppConfig::from_toml(&text).expect("config");
    let pool = prro::db::open_pool(&cfg.database.db_path)
        .await
        .expect("open_pool runs migrations");
    sqlx::query(
        "INSERT INTO fiscal_number_config(fiscal_number, tax_number, fiscal_mode) \
         VALUES (?, '12345678', 'test')",
    )
    .bind(FN)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO node_state (fiscal_number, mode, shift_state, next_lnd) \
         VALUES (?, 'ONLINE', 'OPENED', 100)",
    )
    .bind(FN)
    .execute(&pool)
    .await
    .unwrap();
    Stand {
        dir,
        config_path,
        cfg,
        pool,
    }
}

impl Stand {
    /// The register's tax service from here on: one on a local port, `lastChk` answered from
    /// `answers` in turn, everything else with an error status. Before the service starts; it lives
    /// as long as the test's runtime.
    pub async fn answered_by(&mut self, answers: Vec<CheckResponse>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let service = LocalTax(Mutex::new(answers.into()));
        tokio::spawn(async move {
            let _ = tonic::transport::Server::builder()
                .add_service(ChkIncomeServiceServer::new(service))
                .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener))
                .await;
        });
        let text = std::fs::read_to_string(&self.config_path)
            .unwrap()
            .replace(NO_TAX_SERVICE, &endpoint);
        std::fs::write(&self.config_path, &text).unwrap();
        self.cfg = AppConfig::from_toml(&text).expect("config");
    }
}

/// The closed local port of [`config_toml`].
const NO_TAX_SERVICE: &str = "http://127.0.0.1:9";

/// `lastChk`: the register's latest check is `id` over `data_sign`; both empty — "no document of
/// this register".
pub fn latest_check(id: &str, data_sign: &[u8]) -> CheckResponse {
    CheckResponse {
        id: id.into(),
        status: check_response::Status::Ok as i32,
        id_sign: Vec::new(),
        data_sign: data_sign.to_vec(),
        error_message: String::new(),
    }
}

struct LocalTax(Mutex<VecDeque<CheckResponse>>);

type Served<T> = Result<tonic::Response<T>, tonic::Status>;

#[async_trait::async_trait]
impl ChkIncomeService for LocalTax {
    async fn send_chk_v2(&self, _: tonic::Request<Check>) -> Served<CheckResponse> {
        Err(tonic::Status::internal("not scripted"))
    }
    async fn last_chk(&self, _: tonic::Request<CheckRequest>) -> Served<CheckResponse> {
        let next = self.0.lock().unwrap().pop_front();
        next.map(tonic::Response::new)
            .ok_or_else(|| tonic::Status::internal("not scripted"))
    }
    async fn ping(&self, _: tonic::Request<Check>) -> Served<CheckResponse> {
        Err(tonic::Status::internal("not scripted"))
    }
    async fn status_rro(&self, _: tonic::Request<CheckRequest>) -> Served<StatusResponse> {
        Err(tonic::Status::internal("not scripted"))
    }
    async fn info_rro(&self, _: tonic::Request<CheckRequest>) -> Served<RroInfoResponse> {
        Err(tonic::Status::internal("not scripted"))
    }
}

/// The register's cashier with the repository's loadable test key, through `prro admin
/// add-operator` (the password on stdin), before the service starts — so its registry holds the
/// register's binding.
pub fn add_test_cashier(stand: &Stand) {
    let keys = stand.dir.path().join("keys");
    std::fs::create_dir_all(&keys).unwrap();
    let key = keys.join("cashier.pfx");
    let fixture = |ext: &str| {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../prro_crypto/tests/fixtures");
        std::fs::read(format!("{dir}/test_key40a0.{ext}")).unwrap()
    };
    std::fs::write(&key, fixture("pfx")).unwrap();
    std::fs::write(keys.join("cashier.cer"), fixture("cer")).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_prro"))
        .args(["admin", "add-operator", "--config"])
        .arg(&stand.config_path)
        .args(["--inn", "1111111111", "--name", "Cashier", "--key-path"])
        .arg(&key)
        .args(["--fn", FN])
        .env("RUST_LOG", "error")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"password\n")
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "add-operator: {}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

pub async fn set_mode(pool: &SqlitePool, mode: &str) {
    sqlx::query("UPDATE node_state SET mode = ? WHERE fiscal_number = ?")
        .bind(mode)
        .bind(FN)
        .execute(pool)
        .await
        .unwrap();
}

pub async fn mode(pool: &SqlitePool) -> String {
    sqlx::query_scalar("SELECT mode FROM node_state WHERE fiscal_number = ?")
        .bind(FN)
        .fetch_one(pool)
        .await
        .unwrap()
}

pub async fn doc_state(pool: &SqlitePool) -> String {
    sqlx::query_scalar("SELECT state FROM fiscal_documents WHERE fiscal_number = ? AND lnd = ?")
        .bind(FN)
        .bind(HELD_LND)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// A SELL whose send crashed after the wire marker, resumed at boot: `OUTCOME_OBSERVED` +
/// `PENDING_APPLY`, the node in `STOP_MODE` — the hold an operator ruling resolves (the
/// realistic path of `tests/operator_completion.rs`).
pub async fn seed_pending(pool: &SqlitePool) {
    let doc_bytes = vec![0x11u8; 16];
    sqlx::query(
        "INSERT INTO fiscal_documents(document_id, request_id, fiscal_number, lnd, doc_type, \
            state, backend_profile_id, transport_profile_id, fs_mode, business_ts, payload_json, \
            payload_sha256_canonical, unsigned_xml_sha256, total_sum_kop) \
         VALUES (?, ?, ?, ?, 'SELL', 'SENDING', 'b1', 't1', 'ONLINE', \
            '2026-07-17T12:34:56Z', '{}', ?, ?, 15000)",
    )
    .bind(&doc_bytes)
    .bind(vec![0xEEu8; 16])
    .bind(FN)
    .bind(HELD_LND)
    .bind(vec![0u8; 32])
    .bind(vec![0x77u8; 32])
    .execute(pool)
    .await
    .expect("seed fiscal_documents");
    let doc = DocumentId::from_bytes(<[u8; 16]>::try_from(doc_bytes.as_slice()).unwrap());
    let row = NewReservation {
        reservation_id: [0x01; 16],
        document_id: doc,
        fiscal_number: FN.to_string(),
        dps_protocol_id: "FSCO_ZZD".to_string(),
        protocol_contract_version: 1,
        capability_profile_version: None,
        endpoint_config_revision: None,
        envelope_hash: [0xAB; 32],
    };
    with_immediate(pool, move |tx| {
        Box::pin(async move {
            delivery_reservation::authorize_submission(tx, row, "2026-07-20T00:00:00Z")
                .await
                .map_err(anyhow::Error::from)
        })
    })
    .await
    .expect("authorize");
    with_immediate(pool, move |tx| {
        Box::pin(async move {
            delivery_reservation::resume_crashed_reservation(tx, [0x01; 16], FN)
                .await
                .map_err(anyhow::Error::from)
        })
    })
    .await
    .expect("resume to PENDING + STOP");
}

/// `(severity, actor, payload)` of every audit row of `event`, oldest first.
pub async fn rows(pool: &SqlitePool, event: &str) -> Vec<(String, Option<String>, String)> {
    sqlx::query_as(
        "SELECT severity, actor, coalesce(event_payload_json, '') FROM audit_log \
         WHERE event_type = ? ORDER BY audit_id",
    )
    .bind(event)
    .fetch_all(pool)
    .await
    .unwrap()
}

/// The service, in this process: the app (singleton lock), the service's mark, the runner,
/// and — when asked — the control channel with its key file.
pub struct Service {
    pub app: App,
    _serving: PidLock,
    pub runner: Arc<ActionRunner>,
    pub channel: Option<Channel>,
}

pub struct Channel {
    pub addr: SocketAddr,
    pub key: String,
    pub key_path: PathBuf,
    shutdown: watch::Sender<bool>,
    handle: JoinHandle<anyhow::Result<()>>,
}

impl Service {
    pub async fn start(stand: &Stand, with_channel: bool) -> Self {
        let endpoint = stand.cfg.supervisor.dps.endpoint.as_deref();
        let dps = prro::transports::dps::grpc::GrpcDpsChannel::connect_lazy(
            endpoint.expect("config_toml's"),
            std::time::Duration::from_secs(2),
        )
        .expect("lazy channel");
        Self::start_with_dps(stand, with_channel, Arc::new(dps)).await
    }

    /// [`Service::start`] with `dps` as the registry's tax-service channel (a scripted one).
    pub async fn start_with_dps(
        stand: &Stand,
        with_channel: bool,
        dps: Arc<dyn prro::transports::dps::channel::DpsChannel>,
    ) -> Self {
        let app = App::boot(stand.cfg.clone()).await.expect("boot");
        let serving = singleton::acquire_serving(&stand.cfg.database.db_path).expect("mark");
        let registry = BindingsRegistry::build_from_db(
            app.db_secure(),
            app.db(),
            dps,
            &prro::runtime::key_loader::JksOperatorKeyLoader,
        )
        .await
        .expect("registry");
        let runner = Arc::new(ActionRunner::in_service(
            app.clone(),
            RegistryHandle::fixed(Arc::new(registry)),
        ));
        let channel = if with_channel {
            let cfg = prro::config::ControlCfg {
                enabled: true,
                listen: "127.0.0.1:0".into(),
            };
            let listener = control::bind_if_enabled(&cfg)
                .await
                .expect("bind")
                .expect("enabled");
            let addr = listener.local_addr().unwrap();
            let published = control::publish_key(&stand.cfg.database.db_path, addr).expect("key");
            let key = published.key().to_string();
            let key_path = published.path().to_path_buf();
            let state = ControlState::new(runner.clone(), &key, app.db().clone());
            let (shutdown, rx) = watch::channel(false);
            let handle = tokio::spawn(control::serve(listener, state, published, rx));
            Some(Channel {
                addr,
                key,
                key_path,
                shutdown,
                handle,
            })
        } else {
            None
        };
        Service {
            app,
            _serving: serving,
            runner,
            channel,
        }
    }

    /// A clean stop: the channel shut down (its key file removed), the locks given back.
    pub async fn stop(self) {
        if let Some(ch) = self.channel {
            let _ = ch.shutdown.send(true);
            ch.handle.await.expect("join").expect("serve");
        }
        drop(self.runner);
        drop(self.app);
    }

    /// The admin page's router, with this service's runner.
    pub fn admin_router(&self) -> Router {
        let state = prro::admin_ui::AdminUiState::with_clock(
            self.app.db().clone(),
            self.app.db_secure().clone(),
            None,
            BOUND.parse().unwrap(),
            Arc::new(prro::services::time_budget::SystemClock),
            10,
        )
        .with_actions(self.runner.clone());
        prro::admin_ui::router(state)
    }
}

/// Sign in with the factory PIN: the session cookie and its CSRF token.
pub async fn sign_in(router: &Router) -> (String, String) {
    let page = send(router, get("/login", None)).await;
    let token = page.cookie_value("prro_login_csrf").expect("login csrf");
    let r = send(
        router,
        post(
            "/login",
            Some(&format!("prro_login_csrf={token}")),
            &[("csrf", &token), ("pin", "2101")],
        ),
    )
    .await;
    assert_eq!(r.status.as_u16(), 303, "{}", r.body);
    let cookie = format!("prro_admin={}", r.cookie_value("prro_admin").unwrap());
    let csrf = send(router, get("/pin", Some(&cookie))).await.csrf();
    (cookie, csrf)
}
