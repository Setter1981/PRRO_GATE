//! The listener fronts (`runtime::ingress::fronts`): a client always gets an answer while the
//! core is away — and a request the core was already answering finishes first.
//!
//! * A fixed refusal answers EVERY route — `503`, its code, `Retry-After`, its text — and
//!   touches nothing: no inbox row, the same request id repeated later is a first request
//!   (frozen invariant #4).
//! * The order of an install's stop: the front refuses BEFORE the core stops, a document the
//!   core is issuing when the refusal comes is finished and answered for real, and the core's
//!   stop waits for it (`ListenerFronts::quiesced`).
//! * The same fronts serve the next round (an install that changed nothing): the real routers
//!   again.
//! * The status route shows what the fronts' owner publishes (`pending_restart`), `null`
//!   otherwise.

mod common;

use std::net::SocketAddr;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::FutureExt;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use prro::app::App;
use prro::config::AppConfig;
use prro::crypto::session::SigningSession;
use prro::db::models::enums::FiscalMode;
use prro::db::repositories::{fiscal_number_config as fn_cfg, operators as ops_repo};
use prro::runtime::bindings::{BindingsRegistry, KeyLoadFailure, OperatorKeyLoader};
use prro::runtime::coding::Coding;
use prro::runtime::ingress::dto::PendingRestart;
use prro::runtime::ingress::fronts::{FixedRefusal, ListenerFronts};
use prro::services::write_path::stage_sign::SigningContext;
use prro::transports::dps::channel::DpsChannel;
use prro::transports::dps::dto::{
    CheckAck, CheckEnvelope, CheckSignBlob, OfflineCodesResponse, RroInfo, StatusSnapshot,
};
use prro::transports::dps::error::DpsError;

const FN: &str = "4000000001";
/// A listener whose register is not provisioned.
const FN_UNKNOWN: &str = "4000000002";
const CASHIER: &str = "front-cashier";
const FIXTURE_CERT_DER: &[u8] = include_bytes!("fixtures/SELF_SIGNED_ENC_6929.cer");

const STARTING: FixedRefusal = FixedRefusal {
    code: "GATEWAY_STARTING",
    retry_after_secs: 5,
    message: "Програма запускається. Повторіть операцію за кілька секунд.",
};
const UPDATING: FixedRefusal = FixedRefusal {
    code: "GATEWAY_UPDATING",
    retry_after_secs: 30,
    message: "Програма оновлюється. Повторіть операцію за хвилину.",
};

// ─── the tax service: accepts everything; a send can be held at a gate ─────

#[derive(Clone)]
struct Gate {
    open: Arc<tokio::sync::watch::Sender<bool>>,
    held: Arc<AtomicUsize>,
}

impl Gate {
    fn new() -> Self {
        Self {
            open: Arc::new(tokio::sync::watch::channel(true).0),
            held: Arc::new(AtomicUsize::new(0)),
        }
    }
    fn close(&self) {
        self.open.send_replace(false);
    }
    fn open(&self) {
        self.open.send_replace(true);
    }
}

struct GatedDps {
    gate: Gate,
    seq: AtomicUsize,
    last_sfn: Mutex<String>,
}

#[async_trait]
impl DpsChannel for GatedDps {
    async fn send_chk(&self, _e: CheckEnvelope) -> Result<CheckAck, DpsError> {
        let mut open = self.gate.open.subscribe();
        if !*open.borrow_and_update() {
            self.gate.held.fetch_add(1, Ordering::SeqCst);
            while !*open.borrow_and_update() {
                if open.changed().await.is_err() {
                    break;
                }
            }
        }
        let sfn = format!("FRONT-SFN-{}", self.seq.fetch_add(1, Ordering::SeqCst));
        *self.last_sfn.lock().unwrap() = sfn.clone();
        Ok(CheckAck {
            id: sfn,
            id_sign: vec![],
            data_sign: vec![],
        })
    }
    async fn send_chk_observed(
        &self,
        envelope: CheckEnvelope,
    ) -> (
        Result<CheckAck, DpsError>,
        prro::transports::dps::RawSendObservation,
    ) {
        let legacy = self.send_chk(envelope).await;
        let observation = prro::transports::dps::dto::observe_faithful_from_legacy(&legacy);
        (legacy, observation)
    }
    async fn last_chk(&self, _: &CheckSignBlob) -> Result<CheckAck, DpsError> {
        Ok(CheckAck {
            id: self.last_sfn.lock().unwrap().clone(),
            id_sign: vec![],
            data_sign: vec![0xDE; 64],
        })
    }
    async fn ping(&self, _: CheckEnvelope) -> Result<CheckAck, DpsError> {
        Err(DpsError::Transport("stub: no ping".into()))
    }
    async fn status_rro(&self, _: &CheckSignBlob) -> Result<StatusSnapshot, DpsError> {
        Err(DpsError::Transport("stub: no status".into()))
    }
    async fn info_rro(&self, _: &CheckSignBlob) -> Result<RroInfo, DpsError> {
        Err(DpsError::Transport("stub: no operator list".into()))
    }
    async fn ask_offline_codes(&self, _: CheckEnvelope) -> Result<OfflineCodesResponse, DpsError> {
        Err(DpsError::Transport("stub: no offline codes".into()))
    }
}

struct FixtureLoader;
#[async_trait]
impl OperatorKeyLoader for FixtureLoader {
    async fn load(
        &self,
        operator_id: &str,
        _key_path: &Path,
        _password: &[u8],
    ) -> Result<SigningContext, KeyLoadFailure> {
        let mut ctx = common::det_signing_ctx_for(operator_id);
        ctx.session = SigningSession::new_for_test(
            operator_id.to_string(),
            [7u8; 32],
            FIXTURE_CERT_DER.to_vec(),
        );
        Ok(ctx)
    }
}

// ─── the stand ─────────────────────────────────────────────────────────────

/// A loopback port reserved for this test process (`pilot_boot_without_fn`: a socket bound with
/// `SO_REUSEADDR` and never listening; the fronts' own bind still succeeds on it).
fn free_loopback_port() -> u16 {
    let socket = tokio::net::TcpSocket::new_v4().expect("socket");
    socket.set_reuseaddr(true).expect("SO_REUSEADDR");
    socket
        .bind("127.0.0.1:0".parse().expect("addr"))
        .expect("bind ephemeral port");
    let port = socket.local_addr().expect("local_addr").port();
    std::mem::forget(socket);
    port
}

fn slashes(p: &Path) -> String {
    p.display().to_string().replace('\\', "/")
}

struct Stand {
    _dir: tempfile::TempDir,
    cfg: AppConfig,
    db: std::path::PathBuf,
    port: u16,
    port_unknown: u16,
}

impl Stand {
    /// Two listeners — a provisioned register with a cashier, and one not provisioned — and a
    /// migrated pair of databases.
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let port = free_loopback_port();
        let port_unknown = free_loopback_port();
        let text = format!(
            r#"
app_name = "prro"
version = "0.1.0"

[database]
db_path = "{db}"
secure_db_path = "{secure}"

[admin_ui]
enabled = false
listen = "127.0.0.1:0"

[[listeners]]
type = "rest_http"
port = {port}
driver_id = "drv-front"
fn = "{FN}"
listen_addr = "127.0.0.1"

[[listeners]]
type = "rest_http"
port = {port_unknown}
driver_id = "drv-front-2"
fn = "{FN_UNKNOWN}"
listen_addr = "127.0.0.1"
"#,
            db = slashes(&dir.path().join("main.db")),
            secure = slashes(&dir.path().join("secure.db")),
        );
        let cfg = AppConfig::from_toml(&text).expect("cfg");
        let db = cfg.database.db_path.clone();
        let app = App::boot(cfg.clone()).await.expect("boot");
        fn_cfg::insert(
            app.db(),
            &fn_cfg::NewFnConfig {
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
        ops_repo::insert(
            app.db_secure(),
            &ops_repo::NewOperator {
                operator_id: CASHIER.into(),
                fiscal_number: FN.into(),
                name: "Cashier".into(),
                key_path: "/nonexistent/front.dat".into(),
                key_pass_enc: Coding::encode(b"secret1").unwrap(),
            },
        )
        .await
        .unwrap();
        prro::runtime::bootstrap::bootstrap_fn_defaults(app.db_secure(), FN)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO node_state (fiscal_number, mode, shift_state, current_shift_id, next_lnd, \
             backend_profile_id, transport_profile_id, next_z_report_number) \
             VALUES (?, 'ONLINE', 'CLOSED', NULL, 1, 'b', 't', 1)",
        )
        .bind(FN)
        .execute(app.db())
        .await
        .unwrap();
        app.db().close().await;
        app.db_secure().close().await;
        drop(app);
        Self {
            _dir: dir,
            cfg,
            db,
            port,
            port_unknown,
        }
    }

    fn addr(&self) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], self.port))
    }

    fn addr_unknown(&self) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], self.port_unknown))
    }

    async fn count(&self, sql: &str) -> i64 {
        let pool = prro::db::open_pool_no_migrate(&self.db).await.unwrap();
        let n: i64 = sqlx::query_scalar(sql).fetch_one(&pool).await.unwrap();
        pool.close().await;
        n
    }

    /// The bindings over `dps` — ONE tax service for every round: its latest check is the
    /// gateway's own (a fresh stub would say another program issued since, and the register
    /// would be blocked for re-adoption).
    async fn registry(&self, app: &App, dps: &Arc<GatedDps>) -> Arc<BindingsRegistry> {
        Arc::new(
            BindingsRegistry::build_from_db(
                app.db_secure(),
                app.db(),
                Arc::clone(dps) as Arc<dyn DpsChannel>,
                &FixtureLoader,
            )
            .await
            .unwrap(),
        )
    }
}

fn tax_service(gate: &Gate) -> Arc<GatedDps> {
    Arc::new(GatedDps {
        gate: gate.clone(),
        seq: AtomicUsize::new(0),
        last_sfn: Mutex::new(String::new()),
    })
}

// ─── a raw HTTP/1.1 client ─────────────────────────────────────────────────

#[derive(Debug)]
struct Answer {
    status: u16,
    retry_after: Option<String>,
    body: serde_json::Value,
}

/// One exchange; `None` — nothing accepted the connection.
async fn http(addr: SocketAddr, method: &str, path: &str, body: &str) -> Option<Answer> {
    let mut s = tokio::net::TcpStream::connect(addr).await.ok()?;
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    s.write_all(req.as_bytes()).await.ok()?;
    let mut out = Vec::new();
    s.read_to_end(&mut out).await.ok()?;
    let text = String::from_utf8_lossy(&out).into_owned();
    let (head, rest) = text.split_once("\r\n\r\n")?;
    let status: u16 = head.split(' ').nth(1)?.parse().ok()?;
    let retry_after = head.lines().find_map(|l| {
        l.to_ascii_lowercase()
            .strip_prefix("retry-after:")
            .map(|v| v.trim().to_string())
    });
    Some(Answer {
        status,
        retry_after,
        body: serde_json::from_str(rest).unwrap_or(serde_json::Value::Null),
    })
}

/// A POST whose BODY is held back until `release`: its headers are sent at once, so the front
/// has handed it to the core's router — which waits for the body — before the body comes.
fn post_held_body(
    addr: SocketAddr,
    path: &'static str,
    body: String,
    release: tokio::sync::oneshot::Receiver<()>,
) -> tokio::task::JoinHandle<Option<Answer>> {
    tokio::spawn(async move {
        let mut s = tokio::net::TcpStream::connect(addr).await.ok()?;
        let head = format!(
            "POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        s.write_all(head.as_bytes()).await.ok()?;
        let _ = release.await;
        s.write_all(body.as_bytes()).await.ok()?;
        let mut out = Vec::new();
        s.read_to_end(&mut out).await.ok()?;
        let text = String::from_utf8_lossy(&out).into_owned();
        let (head, rest) = text.split_once("\r\n\r\n")?;
        Some(Answer {
            status: head.split(' ').nth(1)?.parse().ok()?,
            retry_after: None,
            body: serde_json::from_str(rest).unwrap_or(serde_json::Value::Null),
        })
    })
}

fn command(command_type: &str, key: &str, payload: &str) -> String {
    format!(
        r#"{{"schema_version":"1.0","fiscal_number":"{FN}","command_type":"{command_type}",
            "idempotency_key":"{key}","cashier_id":"{CASHIER}","department":null,
            "return_check_number":null,"payload":{payload}}}"#
    )
}

const SHIFT_OPEN: &str = r#"{"direction":"SALE","totals":{"sale_kopecks":0,"return_kopecks":0}}"#;
const SELL: &str = r#"{"direction":"SALE",
    "goods":[{"name":"Bread","quantity_milli":1000,"price_kopecks":10000,
              "tax_group_1":1,"tax_group_2":0,"article_code":42}],
    "payments":[{"type":"CASH","amount_kopecks":10000}],
    "totals":{"sale_kopecks":10000,"return_kopecks":0}}"#;

/// Every route the gateway serves, and one it does not.
fn every_route() -> Vec<(&'static str, String, String)> {
    vec![
        (
            "POST",
            "/v1/ingress/webcheck".to_string(),
            command("SELL", "refused-1", SELL),
        ),
        ("GET", format!("/v1/status/{FN}"), String::new()),
        ("GET", format!("/v1/print/{FN}?last=1"), String::new()),
        ("GET", "/anything/else".to_string(), String::new()),
    ]
}

/// The refusal on `addr`, on every route: `503`, the code, `Retry-After`, the text.
async fn assert_refuses_every_route(addr: SocketAddr, refusal: &FixedRefusal) {
    for (method, path, body) in every_route() {
        let a = http(addr, method, &path, &body)
            .await
            .unwrap_or_else(|| panic!("{method} {path}: nothing answered"));
        assert_eq!(a.status, 503, "{method} {path}: {a:?}");
        assert_eq!(a.body["ok"], false, "{method} {path}: {a:?}");
        assert_eq!(a.body["error_code"], refusal.code, "{method} {path}: {a:?}");
        assert_eq!(
            a.body["error_message"], refusal.message,
            "{method} {path}: {a:?}"
        );
        assert_eq!(
            a.retry_after.as_deref(),
            Some(refusal.retry_after_secs.to_string().as_str()),
            "{method} {path}: {a:?}"
        );
    }
}

async fn wait_for(what: &str, mut ok: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while !ok() {
        assert!(std::time::Instant::now() < deadline, "timed out: {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn wait_for_status(addr: SocketAddr, status: u16) -> Answer {
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(a) = http(addr, "GET", &format!("/v1/status/{FN}"), "").await {
            if a.status == status {
                return a;
            }
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the status route never answered {status}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

// ─── the tests ─────────────────────────────────────────────────────────────

/// Before any core serves: every route of every listener answers the refusal the fronts were
/// bound with — the provisioned register's and the one that is not — and nothing reaches the
/// inbox; with no refusal in force, an empty front answers `FN_NOT_PROVISIONED` as before.
#[tokio::test(flavor = "multi_thread")]
async fn a_refusal_answers_every_route_of_every_listener_and_records_nothing() {
    let stand = Stand::new().await;
    let fronts = ListenerFronts::bind(&stand.cfg.listeners, Some(STARTING), None)
        .await
        .expect("bind");
    fronts.open();
    assert_refuses_every_route(stand.addr(), &STARTING).await;
    assert_refuses_every_route(stand.addr_unknown(), &STARTING).await;
    // The same request id again: refused again, still nothing recorded.
    let again = http(
        stand.addr(),
        "POST",
        "/v1/ingress/webcheck",
        &command("SELL", "refused-1", SELL),
    )
    .await
    .unwrap();
    assert_eq!(again.body["error_code"], "GATEWAY_STARTING");
    assert_eq!(stand.count("SELECT COUNT(*) FROM ingress_inbox").await, 0);

    fronts.refuse(UPDATING);
    assert_refuses_every_route(stand.addr(), &UPDATING).await;

    // No refusal, no core: an empty front answers as it always did.
    fronts.serve();
    let a = http(stand.addr(), "GET", &format!("/v1/status/{FN}"), "")
        .await
        .unwrap();
    assert_eq!(a.status, 503, "{a:?}");
    assert_eq!(a.body["error_code"], "FN_NOT_PROVISIONED", "{a:?}");
    assert_eq!(a.retry_after, None, "{a:?}");
    assert_eq!(stand.count("SELECT COUNT(*) FROM ingress_inbox").await, 0);
}

/// A stop the owner ASKED for (`stop_servers`) is not a listener's death. While the servers
/// serve with no refusal in force, a core behind them can still be reached — the set is not
/// quiesced — and nothing died. Asked to stop, every server ends: the port answers nothing any
/// more, the set is quiesced, and `died` stays unresolved — a round's fronts task waits on it to
/// tell a listener that stopped serving BY ITSELF (a loop death) from its own shutdown.
#[tokio::test(flavor = "multi_thread")]
async fn an_asked_stop_ends_every_server_and_is_not_a_death() {
    let stand = Stand::new().await;
    let fronts = ListenerFronts::bind(&stand.cfg.listeners, None, None)
        .await
        .expect("bind");
    fronts.open();
    let served = http(stand.addr(), "GET", &format!("/v1/status/{FN}"), "")
        .await
        .expect("served");
    assert_eq!(
        served.body["error_code"], "FN_NOT_PROVISIONED",
        "{served:?}"
    );
    assert!(
        fronts.quiesced().now_or_never().is_none(),
        "the servers serve, no refusal in force: not quiesced"
    );
    assert!(fronts.died().now_or_never().is_none(), "nothing died");

    fronts.stop_servers();
    tokio::time::timeout(Duration::from_secs(10), fronts.quiesced())
        .await
        .expect("asked to stop, every server ends");
    assert!(
        http(stand.addr(), "GET", &format!("/v1/status/{FN}"), "")
            .await
            .is_none(),
        "nothing serves the port any more"
    );
    assert!(
        fronts.died().now_or_never().is_none(),
        "a stop that was asked for is not a death"
    );
}

/// The set lists the listeners it bound, in config order — each one's register, address and
/// name (`ingress:rest:<fn>:<ip>:<port>`) — and finds one by its register.
#[tokio::test(flavor = "multi_thread")]
async fn the_set_lists_its_bound_listeners_in_config_order() {
    let stand = Stand::new().await;
    let fronts = ListenerFronts::bind(&stand.cfg.listeners, None, None)
        .await
        .expect("bind");
    let names = [
        format!("ingress:rest:{FN}:127.0.0.1:{}", stand.port),
        format!("ingress:rest:{FN_UNKNOWN}:127.0.0.1:{}", stand.port_unknown),
    ];
    let listed: Vec<(&str, SocketAddr, &str)> = fronts
        .ports()
        .iter()
        .map(|p| (p.fiscal_number.as_str(), p.addr, p.name.as_str()))
        .collect();
    assert_eq!(
        listed,
        vec![
            (FN, stand.addr(), names[0].as_str()),
            (FN_UNKNOWN, stand.addr_unknown(), names[1].as_str()),
        ]
    );
    assert_eq!(
        fronts.port_for(FN_UNKNOWN).map(|p| p.addr),
        Some(stand.addr_unknown())
    );
    assert!(fronts.port_for("4000000003").is_none());
}

/// The order of an install's stop, with the production write path behind the fronts:
///
/// 1. until the core serves: `GATEWAY_STARTING`;
/// 2. a SELL is on its way to the tax service (held there) and a second one is in the core's
///    router (its body held back) when the install is asked: the front refuses at once — every
///    route `GATEWAY_UPDATING`, the same request id twice, no inbox row — while both are still
///    being answered and the core's stop waits for them;
/// 3. released, the SELL is answered for real (`200`, its fiscal number) and its document is
///    whole (`ACK`); the core still waits for the second (no write path of it ran yet — only
///    the front knows it), which is answered for real once its body comes; then the core's
///    stop ends;
/// 4. the next round on the SAME fronts (an install that changed nothing): `GATEWAY_STARTING`,
///    then the real router — the refused request id is a first request now, and its repeat is
///    its replay (frozen invariant #4); the not-provisioned listener says so again.
#[tokio::test(flavor = "multi_thread")]
async fn an_install_refuses_new_requests_and_lets_the_one_inside_finish() {
    let stand = Stand::new().await;
    let fronts = Arc::new(
        ListenerFronts::bind(&stand.cfg.listeners, Some(STARTING), None)
            .await
            .expect("bind"),
    );
    fronts.open();
    let gate = Gate::new();
    let dps = tax_service(&gate);

    // ── round 1 ──
    let app = App::boot(stand.cfg.clone()).await.expect("boot");
    app.attach_listener_fronts(Arc::clone(&fronts));
    let registry = stand.registry(&app, &dps).await;
    // Before the core serves.
    assert_refuses_every_route(stand.addr(), &STARTING).await;

    let (install_tx, install_rx) = tokio::sync::oneshot::channel::<()>();
    let owner = Arc::clone(&fronts);
    // The serving process's shutdown future: an install puts the refusal in force BEFORE the
    // core's stop begins (`update::serve`).
    let shutdown = async move {
        let _ = install_rx.await;
        owner.refuse(UPDATING);
    };
    // Whether the core's stop has ended (the supervisor returned).
    let core_stopped = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let server = {
        let core_stopped = Arc::clone(&core_stopped);
        async move {
            let r = prro::runtime::supervisor::run_with_registry(app, registry, shutdown).await;
            core_stopped.store(true, Ordering::SeqCst);
            r
        }
    };
    let client = async {
        wait_for_status(stand.addr(), 200).await;
        let opened = http(
            stand.addr(),
            "POST",
            "/v1/ingress/webcheck",
            &command("SHIFT_OPEN", "open-1", SHIFT_OPEN),
        )
        .await
        .unwrap();
        assert_eq!(opened.status, 200, "{opened:?}");
        // The SELL waits at the tax service.
        gate.close();
        let addr = stand.addr();
        let inside = tokio::spawn(async move {
            http(
                addr,
                "POST",
                "/v1/ingress/webcheck",
                &command("SELL", "sell-1", SELL),
            )
            .await
        });
        let held = Arc::clone(&gate.held);
        wait_for("the SELL reaches the tax service", || {
            held.load(Ordering::SeqCst) == 1
        })
        .await;
        assert_eq!(fronts.in_flight(), 1);
        // A second SELL is in the core's router, its body still on the way: no write path
        // runs for it yet, only the front counts it.
        let (body_tx, body_rx) = tokio::sync::oneshot::channel::<()>();
        let in_router = post_held_body(
            stand.addr(),
            "/v1/ingress/webcheck",
            command("SELL", "sell-3", SELL),
            body_rx,
        );
        wait_for("the second SELL is handed to the core", || {
            fronts.in_flight() == 2
        })
        .await;
        let rows_before = stand.count("SELECT COUNT(*) FROM ingress_inbox").await;

        install_tx.send(()).unwrap();
        wait_for("the refusal is in force", || fronts.refusal().is_some()).await;
        assert_refuses_every_route(stand.addr(), &UPDATING).await;
        for _ in 0..2 {
            let refused = http(
                stand.addr(),
                "POST",
                "/v1/ingress/webcheck",
                &command("SELL", "sell-2", SELL),
            )
            .await
            .unwrap();
            assert_eq!(refused.status, 503, "{refused:?}");
            assert_eq!(refused.body["error_code"], "GATEWAY_UPDATING");
        }
        assert_eq!(
            stand.count("SELECT COUNT(*) FROM ingress_inbox").await,
            rows_before,
            "nothing refused reached the inbox"
        );
        assert_eq!(
            stand
                .count("SELECT COUNT(*) FROM ingress_inbox WHERE idempotency_key IN ('sell-2', 'refused-1')")
                .await,
            0
        );
        // The SELLs inside are still being answered: the core has not stopped under them.
        assert!(!inside.is_finished());
        assert_eq!(fronts.in_flight(), 2);
        assert!(!core_stopped.load(Ordering::SeqCst));

        gate.open();
        let answered = inside.await.unwrap().expect("the SELL is answered");
        assert_eq!(answered.status, 200, "its real answer: {answered:?}");
        assert!(
            answered.body["fiscal_id"]
                .as_str()
                .is_some_and(|f| f.starts_with("FRONT-SFN-")),
            "{answered:?}"
        );
        // Its write path is done, but the core still waits for the SELL it was handed and has
        // not got the body of yet (`ListenerFronts::quiesced`) — no half-closed core for it.
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(
            !core_stopped.load(Ordering::SeqCst),
            "the core stopped under a request it was handed"
        );
        body_tx.send(()).unwrap();
        let second = in_router
            .await
            .unwrap()
            .expect("the second SELL is answered");
        assert_eq!(second.status, 200, "its real answer: {second:?}");
        answered
    };
    let (stopped, answered) = tokio::time::timeout(Duration::from_secs(60), async {
        tokio::join!(server, client)
    })
    .await
    .expect("neither the core nor the client hangs");
    assert!(stopped.is_ok(), "the core stopped cleanly: {stopped:?}");
    assert_eq!(fronts.in_flight(), 0);
    assert_eq!(
        fronts.refusal(),
        Some(UPDATING),
        "the refusal stays while the install runs"
    );
    // The SELL's document is whole.
    let state: String = {
        let pool = prro::db::open_pool_no_migrate(&stand.db).await.unwrap();
        let s = sqlx::query_scalar(
            "SELECT fd.state FROM fiscal_documents fd \
             JOIN ingress_inbox ii ON ii.request_id = fd.request_id \
             WHERE ii.idempotency_key = 'sell-1'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        pool.close().await;
        s
    };
    assert_eq!(state, "ACK", "{answered:?}");
    assert_refuses_every_route(stand.addr(), &UPDATING).await;

    // ── round 2: the install changed nothing; this program serves again ──
    fronts.refuse(STARTING);
    // The stopped round let go of the database (the fronts hold none of its app).
    let app = App::boot(stand.cfg.clone())
        .await
        .expect("the database is free again");
    app.attach_listener_fronts(Arc::clone(&fronts));
    let registry = stand.registry(&app, &dps).await;
    assert_refuses_every_route(stand.addr(), &STARTING).await;
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let owner = Arc::clone(&fronts);
    let shutdown = async move {
        let _ = stop_rx.await;
        owner.stop_servers();
    };
    let server = prro::runtime::supervisor::run_with_registry(app, registry, shutdown);
    let client = async {
        wait_for_status(stand.addr(), 200).await;
        let first = http(
            stand.addr(),
            "POST",
            "/v1/ingress/webcheck",
            &command("SELL", "sell-2", SELL),
        )
        .await
        .unwrap();
        assert_eq!(first.status, 200, "a first request now: {first:?}");
        let replay = http(
            stand.addr(),
            "POST",
            "/v1/ingress/webcheck",
            &command("SELL", "sell-2", SELL),
        )
        .await
        .unwrap();
        assert_eq!(replay.status, 200, "{replay:?}");
        assert_eq!(
            replay.body["fiscal_id"], first.body["fiscal_id"],
            "a replay"
        );
        let unknown = http(stand.addr_unknown(), "GET", "/v1/status/4000000002", "")
            .await
            .unwrap();
        assert_eq!(unknown.status, 503, "{unknown:?}");
        assert_eq!(
            unknown.body["error_code"], "FN_NOT_PROVISIONED",
            "{unknown:?}"
        );
        stop_tx.send(()).unwrap();
    };
    let (stopped, ()) = tokio::time::timeout(Duration::from_secs(60), async {
        tokio::join!(server, client)
    })
    .await
    .expect("round 2 does not hang");
    assert!(stopped.is_ok(), "{stopped:?}");
    assert_eq!(
        stand
            .count("SELECT COUNT(*) FROM ingress_inbox WHERE idempotency_key = 'sell-2'")
            .await,
        1,
        "one request, one row"
    );
}

/// The status route adds what the fronts' owner publishes — `pending_restart` — and says
/// `null` when nothing is published (a listener served without a front has nothing either).
#[tokio::test(flavor = "multi_thread")]
async fn the_status_route_shows_a_pending_restart_only_while_one_is_published() {
    let stand = Stand::new().await;
    let (notes_tx, notes_rx) = tokio::sync::watch::channel(None::<PendingRestart>);
    let fronts = Arc::new(
        ListenerFronts::bind(&stand.cfg.listeners, Some(STARTING), Some(notes_rx))
            .await
            .expect("bind"),
    );
    fronts.open();
    let gate = Gate::new();
    let dps = tax_service(&gate);
    let app = App::boot(stand.cfg.clone()).await.expect("boot");
    app.attach_listener_fronts(Arc::clone(&fronts));
    let registry = stand.registry(&app, &dps).await;
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let owner = Arc::clone(&fronts);
    let shutdown = async move {
        let _ = stop_rx.await;
        owner.stop_servers();
    };
    let server = prro::runtime::supervisor::run_with_registry(app, registry, shutdown);
    let client = async {
        let none = wait_for_status(stand.addr(), 200).await;
        assert!(
            none.body
                .as_object()
                .is_some_and(|o| o.contains_key("pending_restart")),
            "{none:?}"
        );
        assert!(none.body["pending_restart"].is_null(), "{none:?}");
        notes_tx.send_replace(Some(PendingRestart {
            reason: "update".into(),
            version: Some("0.9.0".into()),
            since: "2026-12-20T10:00:00Z".into(),
            waits_for: "shift_open".into(),
        }));
        let some = wait_for_status(stand.addr(), 200).await;
        assert_eq!(
            some.body["pending_restart"],
            serde_json::json!({
                "reason": "update", "version": "0.9.0",
                "since": "2026-12-20T10:00:00Z", "waits_for": "shift_open",
            }),
            "{some:?}"
        );
        notes_tx.send_replace(None);
        let gone = wait_for_status(stand.addr(), 200).await;
        assert!(gone.body["pending_restart"].is_null(), "{gone:?}");
        stop_tx.send(()).unwrap();
    };
    let (stopped, ()) = tokio::time::timeout(Duration::from_secs(60), async {
        tokio::join!(server, client)
    })
    .await
    .expect("does not hang");
    assert!(stopped.is_ok(), "{stopped:?}");
}
