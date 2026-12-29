//! "Installed it, opened the web interface, added a register — on the fly" (operator,
//! 2026-12-23), end to end: the whole gateway (`supervisor::run_with_reload`, its mark held as
//! `prro serve` holds it) with its own settings page on a real port, a tax service that accepts
//! everything, and the cash-register program's requests over real sockets.
//!
//! * No register and no listener at the start; a register added on the page is served — a status
//!   request and documents — without a restart, and after one, from the table.
//! * Nobody is asked about a port: the next free one is taken, a busy one passed over, and the
//!   socket that proved it free IS the listener (that test runs without the watch loop).
//! * None free: the register is added all the same, and the page says what the system said.
//! * A typed port that is busy: refused, nothing saved.
//! * A saved port busy at the start: the register is up, its listener is not; said on the page
//!   and in the audit log once; the port is not changed by itself; another one works at once,
//!   and so does the same one when it is free again.
//! * A changed port: the new one answers before the old one is closed, a request being answered
//!   on the old one finishes, and a new port that cannot be bound leaves the old one serving.
//! * The config file wins, and no row — a clash, an address beyond this computer — stops the
//!   gateway from starting or is bound.
//! * The command line beside the service: the same functions, served at the next look.
//! * The audit row of a moved listener names the register's own earlier address.
//! * The fronts of the serving process keep a page-made listener across the core's rounds.
//! * A page-made listener accepts the source names the configuration lists, as the config file's.
//!
//! The cashier is written as `prro admin add-operator` leaves him: opening a real key is not
//! this file's subject.

mod common;

use std::future::Future;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use prro::admin_w4_z0::{
    run_add_fn_on_port, run_set_listener, set_listener_by, AddFnArgs, LISTENER_AUDIT_EVENT,
};
use prro::config::AppConfig;
use prro::crypto::session::SigningSession;
use prro::db::repositories::register_listeners::{self, RegisterListener};
use prro::db::repositories::{fiscal_number_config as fn_repo, operators as ops_repo};
use prro::runtime::bindings::{
    registry_channel, BindingsRegistry, KeyLoadFailure, OperatorKeyLoader, RegistryHandle,
};
use prro::runtime::coding::Coding;
use prro::runtime::ingress::fronts::{FixedRefusal, ListenerFronts};
use prro::runtime::ingress::server::FN_NOT_PROVISIONED;
use prro::runtime::page_listeners::{
    bind_before_the_core, CANDIDATES, NOT_SERVING_EVENT, RECOVERED_EVENT,
};
use prro::runtime::registry_reload::{fingerprint, Reloader};
use prro::runtime::singleton::{acquire_serving, acquire_without_update_gate};
use prro::services::write_path::stage_sign::SigningContext;
use prro::transports::dps::channel::DpsChannel;
use prro::transports::dps::dto::{
    CheckAck, CheckEnvelope, CheckSignBlob, OfflineCodesResponse, RroInfo, StatusSnapshot,
};
use prro::transports::dps::error::DpsError;
use prro::App;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const FN: &str = "4000000001";
const OTHER_FN: &str = "4000000002";
const CASHIER: &str = "3000000001";
/// A loopback address: a test one — the main address of a TEST gateway.
const TEST_GATEWAY: &str = "http://127.0.0.1:1";
const FIXTURE_CERT_DER: &[u8] = include_bytes!("fixtures/SELF_SIGNED_ENC_6929.cer");
/// The watch loop looks every few moments …
const OFTEN: Option<Duration> = Some(Duration::from_millis(40));
/// … or there is no watch loop: what works then works without it.
const NEVER: Option<Duration> = None;

// ─── the tax service: accepts everything; a send can be held ───────────────

struct TaxService {
    open: tokio::sync::watch::Sender<bool>,
    held: AtomicUsize,
    seq: AtomicUsize,
    last: Mutex<String>,
}

impl TaxService {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            open: tokio::sync::watch::channel(true).0,
            held: AtomicUsize::new(0),
            seq: AtomicUsize::new(0),
            last: Mutex::new(String::new()),
        })
    }
}

#[async_trait]
impl DpsChannel for TaxService {
    async fn send_chk(&self, _e: CheckEnvelope) -> Result<CheckAck, DpsError> {
        let mut open = self.open.subscribe();
        if !*open.borrow_and_update() {
            self.held.fetch_add(1, Ordering::SeqCst);
            open.wait_for(|open| *open).await.unwrap();
        }
        let id = format!("PAGE-SFN-{}", self.seq.fetch_add(1, Ordering::SeqCst));
        *self.last.lock().unwrap() = id.clone();
        Ok(CheckAck {
            id,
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
            id: self.last.lock().unwrap().clone(),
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

/// Every key loads, over a real certificate.
struct Keys;

#[async_trait]
impl OperatorKeyLoader for Keys {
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

// ─── ports ─────────────────────────────────────────────────────────────────

//
// Every port a test uses, or lets the gateway walk over, is reserved in the kernel for the
// life of the process before anything binds it — so the tests cannot meet, as threads of one
// process (`cargo test`) or as processes side by side (nextest). `free_port` alone is not
// enough for a walk: its socket keeps the kernel from handing the port out, but not an explicit
// `SO_REUSEADDR` bind — the gateway's, `occupy`'s — made by a test that only knows a port
// near it.

/// A loopback port reserved for this test process: bound with `SO_REUSEADDR`, never listening —
/// the kernel gives it to nobody else, the gateway's own bind succeeds on it. Nothing may be
/// assumed about the ports around it ([`free_ports_from`]).
fn free_port() -> u16 {
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.set_reuseaddr(true).unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let port = socket.local_addr().unwrap().port();
    std::mem::forget(socket);
    port
}

/// The gateway's walk: the port of a listener and the [`CANDIDATES`] after it.
const WALK: u16 = CANDIDATES as u16 + 1;

/// The first of [`WALK`] ports in a row, all reserved for this test process. Each is bound
/// WITHOUT `SO_REUSEADDR`, which fails when anybody at all has the port — a [`free_port`] or a
/// row of another test included — and only then opened to the gateway's bind, as a
/// [`free_port`] is.
fn free_ports_from() -> u16 {
    let reserve = |port: u16| {
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.set_reuseaddr(false).unwrap();
        socket.bind(at(port)).ok()?;
        Some(socket)
    };
    for first in (20_000..32_000).step_by(WALK.into()) {
        let row: Option<Vec<_>> = (first..first + WALK).map(reserve).collect();
        if let Some(row) = row {
            for socket in row {
                socket.set_reuseaddr(true).unwrap();
                std::mem::forget(socket);
            }
            return first;
        }
    }
    panic!("no {WALK} free ports in a row");
}

/// Another program listening on `port`, one of this test's own.
fn occupy(port: u16) -> std::net::TcpListener {
    std::net::TcpListener::bind(("127.0.0.1", port)).expect("reserved for this test")
}

fn at(port: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], port))
}

async fn accepts(port: u16) -> bool {
    tokio::net::TcpStream::connect(at(port)).await.is_ok()
}

// ─── a raw HTTP/1.1 client ─────────────────────────────────────────────────

struct Answer {
    status: u16,
    head: String,
    body: String,
}

impl Answer {
    fn cookie(&self, name: &str) -> String {
        self.head
            .lines()
            .filter_map(|l| l.split_once(": "))
            .filter(|(k, _)| k.eq_ignore_ascii_case("set-cookie"))
            .find_map(|(_, v)| v.strip_prefix(&format!("{name}=")))
            .map(|v| v.split(';').next().unwrap().to_string())
            .unwrap_or_else(|| panic!("no cookie {name}: {}", self.head))
    }

    fn csrf(&self) -> String {
        let (_, rest) = self
            .body
            .split_once("name=\"csrf\" value=\"")
            .unwrap_or_else(|| panic!("a form: {}", self.body));
        rest.split('"').next().unwrap().to_string()
    }
}

async fn exchange(addr: SocketAddr, head: &str, body: &str) -> std::io::Result<Answer> {
    let mut s = tokio::net::TcpStream::connect(addr).await?;
    let req = format!(
        "{head}\r\nHost: {addr}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    s.write_all(req.as_bytes()).await?;
    let mut out = Vec::new();
    s.read_to_end(&mut out).await?;
    let text = String::from_utf8_lossy(&out).into_owned();
    let (head, body) = text.split_once("\r\n\r\n").expect("an HTTP answer");
    Ok(Answer {
        status: head.split(' ').nth(1).unwrap().parse().unwrap(),
        head: head.to_string(),
        body: body.to_string(),
    })
}

async fn status(port: u16, fiscal_number: &str) -> std::io::Result<Answer> {
    exchange(
        at(port),
        &format!("GET /v1/status/{fiscal_number} HTTP/1.1"),
        "",
    )
    .await
}

async fn document(port: u16, command_type: &str, key: &str) -> Answer {
    let payload = match command_type {
        "SHIFT_OPEN" => r#"{"direction":"SALE","totals":{"sale_kopecks":0,"return_kopecks":0}}"#,
        _ => {
            r#"{"direction":"SALE",
            "goods":[{"name":"Bread","quantity_milli":1000,"price_kopecks":10000,
                      "tax_group_1":1,"tax_group_2":0,"article_code":42}],
            "payments":[{"type":"CASH","amount_kopecks":10000}],
            "totals":{"sale_kopecks":10000,"return_kopecks":0}}"#
        }
    };
    let body = format!(
        r#"{{"schema_version":"1.0","fiscal_number":"{FN}","command_type":"{command_type}",
            "idempotency_key":"{key}","cashier_id":"{CASHIER}","department":null,
            "return_check_number":null,"payload":{payload}}}"#
    );
    let head = "POST /v1/ingress/webcheck HTTP/1.1\r\nContent-Type: application/json";
    exchange(at(port), head, &body).await.expect("answered")
}

fn assert_issued(a: &Answer) {
    let body: serde_json::Value = serde_json::from_str(&a.body).expect("json");
    assert_eq!((a.status, &body["ok"]), (200, &true.into()), "{}", a.body);
}

// ─── the gateway ───────────────────────────────────────────────────────────

struct Stand {
    dir: tempfile::TempDir,
    cfg: AppConfig,
    admin: u16,
    dps: Arc<TaxService>,
}

/// A running gateway, for the test's client.
struct Running {
    app: App,
    live: RegistryHandle,
    admin: u16,
}

impl Stand {
    /// Installed: no register; `listeners` — the config file's `(register, port)`, if any.
    fn new(listeners: &[(&str, u16)]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let admin = free_port();
        let path = |name: &str| {
            dir.path()
                .join(name)
                .display()
                .to_string()
                .replace('\\', "/")
        };
        // Nothing listens at the registers' address, the documents go to the test's own tax
        // service: the automatic offline entry and the automatic code request stay off.
        let mut text = format!(
            "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"{}\"\n\
             secure_db_path = \"{}\"\n\n[admin_ui]\nenabled = true\nlisten = \"127.0.0.1:{admin}\"\n\n\
             [offline]\nauto_enter_on_unreachable = false\nauto_replenish_codes = false\n",
            path("main.db"),
            path("secure.db"),
        );
        for (fiscal_number, port) in listeners {
            text.push_str(&format!(
                "\n[[listeners]]\ntype = \"rest_http\"\nport = {port}\ndriver_id = \"drv\"\n\
                 fn = \"{fiscal_number}\"\nlisten_addr = \"127.0.0.1\"\n"
            ));
        }
        std::fs::write(dir.path().join("prro.toml"), &text).unwrap();
        Self {
            cfg: AppConfig::from_toml(&text).unwrap(),
            dir,
            admin,
            dps: TaxService::new(),
        }
    }

    fn cfg_path(&self) -> std::path::PathBuf {
        self.dir.path().join("prro.toml")
    }

    /// The gateway that ran before in this process has given its lock back. In the product a
    /// next start is a new process, and the system frees the lock when the old one exits; here
    /// both starts live in one process, and the last holders of the stopped gateway (its tasks,
    /// a settings action of the page) may end a moment after the service returns — a next
    /// `App::boot` then met "another prro process is already running" by chance (bd
    /// `PRRO_GATE-6wrk`, twice in CI on 2026-12-25). A start waits for that moment; a lock that
    /// is never given back fails here, by name.
    async fn lock_given_back(&self) {
        let db_path = &self.cfg.database.db_path;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        loop {
            match acquire_without_update_gate(db_path) {
                Ok(lock) => {
                    drop(lock);
                    return;
                }
                Err(held) => {
                    assert!(
                        tokio::time::Instant::now() < deadline,
                        "the gateway that ran before keeps its lock: {held}"
                    );
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }
        }
    }

    /// The gateway starts and runs while `client` does, then stops cleanly. `fronts` — those of
    /// the serving process, when the test keeps them across rounds.
    async fn serving<T, Fut: Future<Output = T>>(
        &self,
        watch: Option<Duration>,
        fronts: Option<&Arc<ListenerFronts>>,
        client: impl FnOnce(Running) -> Fut,
    ) -> T {
        self.lock_given_back().await;
        let app = App::boot(self.cfg.clone()).await.expect("boot");
        let _serving = acquire_serving(&self.cfg.database.db_path).expect("the service's mark");
        if let Some(fronts) = fronts {
            app.attach_listener_fronts(Arc::clone(fronts));
        }
        let dps: Arc<dyn DpsChannel> = Arc::clone(&self.dps) as Arc<dyn DpsChannel>;
        let known_at_start = fn_repo::list_all(app.db())
            .await
            .unwrap()
            .into_iter()
            .map(|c| c.fiscal_number)
            .collect();
        let built_from = fingerprint(&app).await.unwrap();
        let first =
            BindingsRegistry::build_from_db(app.db_secure(), app.db(), Arc::clone(&dps), &Keys)
                .await
                .unwrap()
                .with_main_endpoint(TEST_GATEWAY);
        let (publisher, live) = registry_channel(Arc::new(first));
        let reloader = watch.map(|every| Reloader {
            endpoint: TEST_GATEWAY.into(),
            dps,
            test_route: None,
            loader: Arc::new(Keys),
            known_at_start,
            every,
            built_from: Some(built_from),
        });
        let running = Running {
            app: app.clone(),
            live: live.clone(),
            admin: self.admin,
        };
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let service = async move {
            use prro::runtime::supervisor::{run_with_registry_handle, run_with_reload};
            let stopped = async {
                let _ = stopped.await;
            };
            match reloader {
                Some(reloader) => run_with_reload(app, live, publisher, reloader, stopped).await,
                None => run_with_registry_handle(app, live, stopped).await,
            }
        };
        let client = client(running);
        let run = async {
            tokio::pin!(service);
            tokio::pin!(client);
            tokio::select! {
                biased;
                ended = &mut service => panic!("the service stopped by itself: {ended:?}"),
                out = &mut client => {
                    stop.send(()).unwrap();
                    (service.await, out)
                }
            }
        };
        let (served, out) = tokio::time::timeout(Duration::from_secs(120), run)
            .await
            .expect("the service must not hang");
        served.expect("the service runs and shuts down cleanly");
        out
    }

    /// The databases of a gateway that is not running.
    async fn at_rest<T, Fut: Future<Output = T>>(&self, work: impl FnOnce(App) -> Fut) -> T {
        self.lock_given_back().await;
        let app = App::boot(self.cfg.clone()).await.expect("boot");
        let out = work(app.clone()).await;
        app.db().close().await;
        app.db_secure().close().await;
        out
    }
}

/// The settings page over its real port, signed in.
struct Page {
    admin: u16,
    cookie: String,
    csrf: String,
}

impl Running {
    async fn sign_in(&self) -> Page {
        until("the settings page answers", || accepts(self.admin)).await;
        let mut page = Page {
            admin: self.admin,
            cookie: String::new(),
            csrf: String::new(),
        };
        let login = page.get("/login").await;
        page.csrf = login.csrf();
        page.cookie = format!("prro_login_csrf={}", login.cookie("prro_login_csrf"));
        let signed_in = page.post("/login", &[("pin", "2101")]).await;
        assert_eq!(signed_in.status, 303, "{}", signed_in.body);
        page.cookie = format!("prro_admin={}", signed_in.cookie("prro_admin"));
        page.csrf = page.get("/pin").await.csrf();
        page
    }

    /// The register's cashier, as `prro admin add-operator` leaves him.
    async fn cashier(&self, dir: &Path) {
        let key_path = dir.join("cashier.dat");
        std::fs::write(&key_path, b"key").unwrap();
        ops_repo::insert(
            self.app.db_secure(),
            &ops_repo::NewOperator {
                operator_id: CASHIER.into(),
                fiscal_number: FN.into(),
                name: "Cashier".into(),
                key_path: key_path.display().to_string(),
                key_pass_enc: Coding::encode(b"secret1").unwrap(),
            },
        )
        .await
        .unwrap();
    }

    /// Wait until `port` serves the register's status.
    async fn served_at(&self, port: u16) {
        until("the listener serves the register", || async {
            matches!(status(port, FN).await, Ok(a) if a.status == 200)
        })
        .await;
    }

    async fn audited(&self, fiscal_number: &str, event: &str) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM audit_log WHERE entity_id = ? AND event_type = ?")
            .bind(fiscal_number)
            .bind(event)
            .fetch_one(self.app.db())
            .await
            .unwrap()
    }
}

impl Page {
    async fn get(&self, path: &str) -> Answer {
        let head = format!("GET {path} HTTP/1.1\r\nCookie: {}", self.cookie);
        exchange(at(self.admin), &head, "").await.unwrap()
    }

    async fn post(&self, path: &str, form: &[(&str, &str)]) -> Answer {
        let mut body = format!("csrf={}", self.csrf);
        for (k, v) in form {
            body.push_str(&format!("&{k}={v}"));
        }
        let head = format!(
            "POST {path} HTTP/1.1\r\nCookie: {}\r\nOrigin: http://127.0.0.1:{}\r\n\
             Content-Type: application/x-www-form-urlencoded",
            self.cookie, self.admin
        );
        exchange(at(self.admin), &head, &body).await.unwrap()
    }

    /// "Нова каса" with nothing but the register's own facts; `port` — the folded field.
    async fn add_register(&self, port: &str) -> Answer {
        let form = [
            ("fn", FN),
            ("tax_number", "12345678"),
            ("fiscal_mode", "test"),
            ("org_name", "Shop"),
            ("point_name", "Till"),
            ("org_address", "Kyiv"),
            ("offline_enabled", "1"),
            ("listener_port", port),
        ];
        self.post("/nova-kasa", &form).await
    }

    async fn set_port(&self, port: u16) -> Answer {
        let path = format!("/kasa/{FN}/nalashtuvannia/slukhach");
        self.post(&path, &[("listener_port", &port.to_string())])
            .await
    }
}

async fn stored(app: &App) -> Vec<(String, u16)> {
    register_listeners::list_all(app.db())
        .await
        .unwrap()
        .into_iter()
        .map(|r| (r.fiscal_number, r.port))
        .collect()
}

async fn until<F: FnMut() -> Fut, Fut: Future<Output = bool>>(what: &str, mut check: F) {
    for _ in 0..1500 {
        if check().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("not within 30 s: {what}");
}

/// A register with a cashier and a page-made listener on `port`, on a gateway at rest.
async fn installed_with(stand: &Stand, port: u16) {
    let dir = stand.dir.path();
    stand
        .serving(OFTEN, None, |g| async move {
            let page = g.sign_in().await;
            let added = page.add_register(&port.to_string()).await;
            assert_eq!(added.status, 200, "{}", added.body);
            g.cashier(dir).await;
            g.served_at(port).await;
        })
        .await;
}

// ─── the tests ─────────────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread")]
async fn a_register_added_on_the_page_is_served_at_once_and_after_a_restart() {
    let stand = Stand::new(&[]);
    let port = free_port();
    let dir = stand.dir.path();
    stand
        .serving(OFTEN, None, |g| async move {
            assert!(!accepts(port).await, "nothing is served before");
            let page = g.sign_in().await;
            let added = page.add_register(&port.to_string()).await;
            assert_eq!(added.status, 200, "{}", added.body);
            assert!(
                added.body.contains(&format!("http://127.0.0.1:{port}")),
                "the address for the cash-register program: {}",
                added.body
            );
            // Its listener is there already; the register has nobody to sign yet.
            let early = status(port, FN).await.expect("the listener accepts");
            assert_eq!(early.status, 503, "{}", early.body);
            assert!(early.body.contains(FN_NOT_PROVISIONED), "{}", early.body);

            g.cashier(dir).await;
            g.served_at(port).await;
            assert_issued(&document(port, "SHIFT_OPEN", "open-1").await);
            until("the activation is written down", || async {
                g.audited(FN, "LISTENER_ACTIVATED").await == 1
            })
            .await;
            assert_eq!(g.audited(FN, "REGISTER_HAS_NO_LISTENER").await, 0);
            assert_eq!(g.audited(FN, LISTENER_AUDIT_EVENT).await, 1);
            // The page shows the listener and where it is changed.
            let settings = page.get(&format!("/kasa/{FN}/nalashtuvannia")).await;
            assert!(settings.body.contains("Змінити порт"), "{}", settings.body);
        })
        .await;
    assert!(!accepts(port).await, "a stopped gateway serves nothing");

    // The next start: the listener is the start's own work — there is no watch loop.
    stand
        .serving(NEVER, None, |g| async move {
            g.served_at(port).await;
            assert_issued(&document(port, "SELL", "sale-1").await);
            assert_eq!(g.audited(FN, NOT_SERVING_EVENT).await, 0);
        })
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn without_a_port_the_next_free_one_is_taken_past_a_busy_one_and_its_socket_kept() {
    let base = free_ports_from();
    let stand = Stand::new(&[(OTHER_FN, base)]);
    let _busy = occupy(base + 1);
    stand
        .serving(NEVER, None, |g| async move {
            let page = g.sign_in().await;
            let added = page.add_register("").await;
            assert_eq!(added.status, 200, "{}", added.body);
            let rows = stored(&g.app).await;
            let [(fiscal_number, port)] = rows.as_slice() else {
                panic!("one listener: {rows:?}")
            };
            assert_eq!(fiscal_number, FN);
            assert_eq!(
                *port,
                base + 2,
                "after the highest port in use ({base}) and past the busy one"
            );
            assert!(
                added.body.contains(&format!("http://127.0.0.1:{port}")),
                "{}",
                added.body
            );
            // No watch loop here: only the reserved socket itself can answer.
            let answer = status(*port, FN).await.expect("the listener accepts");
            assert!(answer.body.contains(FN_NOT_PROVISIONED), "{}", answer.body);
        })
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn when_no_port_is_free_the_register_is_added_and_the_page_says_why_it_has_no_listener() {
    let base = free_ports_from();
    let stand = Stand::new(&[(OTHER_FN, base)]);
    let busy: Vec<_> = (base + 1..base + WALK).map(occupy).collect();
    let later = free_port();
    let dir = stand.dir.path();
    stand
        .serving(OFTEN, None, |g| async move {
            let page = g.sign_in().await;
            let added = page.add_register("").await;
            assert_eq!(added.status, 200, "{}", added.body);
            for part in [
                "Касу додано",
                "слухача для неї не створено",
                "Address already in use",
            ] {
                assert!(added.body.contains(part), "{part}: {}", added.body);
            }
            assert!(fn_repo::get(g.app.db(), FN).await.unwrap().is_some());
            assert_eq!(stored(&g.app).await, vec![]);

            // The way out the page names: a port of the person's choice, on the register's page.
            g.cashier(dir).await;
            until("the register is up", || async {
                g.live.current().get(FN).is_some()
            })
            .await;
            let set = page.set_port(later).await;
            assert_eq!(set.status, 200, "{}", set.body);
            assert_eq!(status(later, FN).await.expect("served").status, 200);
        })
        .await;
    drop(busy);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_typed_port_that_is_busy_is_refused_and_nothing_is_saved() {
    let stand = Stand::new(&[]);
    let port = free_port();
    let _busy = occupy(port);
    stand
        .serving(OFTEN, None, |g| async move {
            let page = g.sign_in().await;
            let refused = page.add_register(&port.to_string()).await;
            assert_eq!(refused.status, 400, "{}", refused.body);
            for part in [&format!("Порт {port}"), "Address already in use"] {
                assert!(refused.body.contains(part), "{part}: {}", refused.body);
            }
            assert!(fn_repo::get(g.app.db(), FN).await.unwrap().is_none());
            assert_eq!(stored(&g.app).await, vec![]);
            assert_eq!(g.audited(FN, "ADMIN_FN_REGISTERED").await, 0);

            // The same port on a register already added: refused, its listener stays.
            let first = free_port();
            assert_eq!(page.add_register(&first.to_string()).await.status, 200);
            let refused = page.set_port(port).await;
            assert_eq!(refused.status, 400, "{}", refused.body);
            assert_eq!(stored(&g.app).await, vec![(FN.to_string(), first)]);
            assert!(accepts(first).await);
        })
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_saved_port_busy_at_the_start_leaves_the_register_up_and_another_port_works() {
    let stand = Stand::new(&[]);
    let (port, other) = (free_port(), free_port());
    installed_with(&stand, port).await;
    // Freed by the stop.
    let _busy = occupy(port);
    stand
        .serving(OFTEN, None, |g| async move {
            let page = g.sign_in().await;
            assert!(g.live.current().get(FN).is_some(), "the register is up");
            for path in [format!("/kasa/{FN}"), format!("/kasa/{FN}/nalashtuvannia")] {
                let shown = page.get(&path).await.body;
                for part in ["Слухач каси не приймає запитів", "Address already in use"]
                {
                    assert!(shown.contains(part), "{path} {part}: {shown}");
                }
            }
            // Many looks: written about once, and the port is not changed by itself.
            tokio::time::sleep(Duration::from_millis(500)).await;
            assert_eq!(g.audited(FN, NOT_SERVING_EVENT).await, 1);
            assert_eq!(stored(&g.app).await, vec![(FN.to_string(), port)]);

            let set = page.set_port(other).await;
            assert_eq!(set.status, 200, "{}", set.body);
            assert!(!set.body.contains("не приймає запитів"), "{}", set.body);
            assert_eq!(status(other, FN).await.expect("served").status, 200);
            assert_eq!(g.audited(FN, RECOVERED_EVENT).await, 1);
        })
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_saved_port_is_served_again_by_itself_once_it_is_free() {
    let stand = Stand::new(&[]);
    let port = free_port();
    installed_with(&stand, port).await;
    // Freed by the stop.
    let busy = occupy(port);
    stand
        .serving(OFTEN, None, |g| async move {
            until("said", || async {
                g.audited(FN, NOT_SERVING_EVENT).await == 1
            })
            .await;
            drop(busy);
            g.served_at(port).await;
            until("the recovery is written down", || async {
                g.audited(FN, RECOVERED_EVENT).await == 1
            })
            .await;
            assert_eq!(stored(&g.app).await, vec![(FN.to_string(), port)]);
        })
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_changed_port_answers_first_and_the_old_ones_request_finishes() {
    let stand = Stand::new(&[]);
    let (old, new) = (free_port(), free_port());
    installed_with(&stand, old).await;
    let dps = Arc::clone(&stand.dps);
    stand
        .serving(NEVER, None, |g| async move {
            let page = g.sign_in().await;
            g.served_at(old).await;
            // A document being issued through the old port, held at the tax service — and the
            // shift it opens is no obstacle to the change.
            dps.open.send_replace(false);
            let held = tokio::spawn(document(old, "SHIFT_OPEN", "open-1"));
            until("the document is at the tax service", || async {
                dps.held.load(Ordering::SeqCst) > 0
            })
            .await;

            let set = page.set_port(new).await;
            assert_eq!(set.status, 200, "{}", set.body);
            // The new port serves the register from its first request on.
            assert_eq!(status(new, FN).await.expect("served").status, 200);
            until("the old port takes no new connection", || async {
                !accepts(old).await
            })
            .await;
            assert!(!held.is_finished(), "still being issued");

            dps.open.send_replace(true);
            assert_issued(&held.await.unwrap());
            assert_issued(&document(new, "SELL", "sale-1").await);
        })
        .await;
}

/// `port` accepts the two source names of the test's configuration and no third one. The body is no
/// JSON, so an accepted name is refused for that.
async fn accepts_the_listed_sources(port: u16, when: &str) {
    for (source, status, code) in [
        ("webcheck", 400, "MALFORMED_JSON"),
        ("pos-b", 400, "MALFORMED_JSON"),
        ("pos-c", 404, "UNKNOWN_SOURCE"),
    ] {
        let head = format!("POST /v1/ingress/{source} HTTP/1.1\r\nContent-Type: application/json");
        let answer = exchange(at(port), &head, "{not json").await.unwrap();
        let body: serde_json::Value = serde_json::from_str(&answer.body).expect("json");
        assert_eq!(
            (answer.status, body["error_code"].as_str()),
            (status, Some(code)),
            "{when}, {source}"
        );
    }
}

/// The source names are the gateway's (`[ingress] sources`), not a listener's: a page-made one
/// accepts what the configuration lists and nothing else — added beside the running service,
/// moved to another port, and after a restart.
#[tokio::test(flavor = "multi_thread")]
async fn a_page_made_listener_accepts_the_configured_sources() {
    let mut stand = Stand::new(&[]);
    let mut text = std::fs::read_to_string(stand.cfg_path()).unwrap();
    text.push_str("\n[ingress]\nsources = [\"webcheck\", \"pos-b\"]\n");
    std::fs::write(stand.cfg_path(), &text).unwrap();
    stand.cfg = AppConfig::from_toml(&text).unwrap();

    let (port, moved) = (free_port(), free_port());
    let dir = stand.dir.path();
    stand
        .serving(OFTEN, None, |g| async move {
            let page = g.sign_in().await;
            let added = page.add_register(&port.to_string()).await;
            assert_eq!(added.status, 200, "{}", added.body);
            g.cashier(dir).await;
            g.served_at(port).await;
            accepts_the_listed_sources(port, "added").await;

            let set = page.set_port(moved).await;
            assert_eq!(set.status, 200, "{}", set.body);
            accepts_the_listed_sources(moved, "moved").await;
        })
        .await;
    stand
        .serving(NEVER, None, |g| async move {
            g.served_at(moved).await;
            accepts_the_listed_sources(moved, "restarted").await;
        })
        .await;
}

/// The new port cannot be bound (the table says so, another program holds it): the old one is
/// not closed for it, and the page says both.
#[tokio::test(flavor = "multi_thread")]
async fn a_new_port_that_cannot_be_bound_leaves_the_old_one_serving() {
    let stand = Stand::new(&[]);
    let (old, new) = (free_port(), free_port());
    installed_with(&stand, old).await;
    let busy = occupy(new);
    stand
        .serving(OFTEN, None, |g| async move {
            g.served_at(old).await;
            sqlx::query("UPDATE register_listeners SET port = ?")
                .bind(new)
                .execute(g.app.db())
                .await
                .unwrap();
            until("said", || async {
                g.audited(FN, NOT_SERVING_EVENT).await == 1
            })
            .await;
            assert_eq!(status(old, FN).await.expect("still served").status, 200);
            let page = g.sign_in().await;
            let shown = page.get(&format!("/kasa/{FN}/nalashtuvannia")).await.body;
            assert!(shown.contains(&format!("127.0.0.1:{old}")), "{shown}");

            drop(busy);
            g.served_at(new).await;
            until("the old one is closed", || async { !accepts(old).await }).await;
        })
        .await;
}

fn row(fiscal_number: &str, listen_addr: &str, port: u16) -> RegisterListener {
    RegisterListener {
        fiscal_number: fiscal_number.into(),
        kind: register_listeners::KIND_REST_HTTP.into(),
        listen_addr: listen_addr.into(),
        port,
    }
}

/// Rows no settings function writes, as a hand-edited database or a changed config file leaves
/// them: the gateway starts, the config file's listener serves, and none of them is bound.
#[tokio::test(flavor = "multi_thread")]
async fn the_config_file_wins_and_no_row_stops_the_start_or_is_bound_beyond_this_computer() {
    let (of_file, shadowed, exposed) = (free_port(), free_port(), free_port());
    let stand = Stand::new(&[(FN, of_file)]);
    let registers = [FN, OTHER_FN, "4000000003"];
    let dir = stand.dir.path();
    stand
        .at_rest(|app| async move {
            for fiscal_number in registers {
                sqlx::query(
                    "INSERT INTO fiscal_number_config(fiscal_number, tax_number, fiscal_mode) \
                     VALUES (?, '12345678', 'test')",
                )
                .bind(fiscal_number)
                .execute(app.db())
                .await
                .unwrap();
                prro::runtime::bootstrap::bootstrap_fn_defaults(app.db_secure(), fiscal_number)
                    .await
                    .unwrap();
            }
            let rows = [
                // The file serves this register already.
                row(FN, "127.0.0.1", shadowed),
                // The file's port.
                row(OTHER_FN, "127.0.0.1", of_file),
                // Beyond this computer.
                row("4000000003", "0.0.0.0", exposed),
            ];
            prro::db::tx::with_immediate(app.db(), move |tx| {
                Box::pin(async move {
                    for r in &rows {
                        register_listeners::upsert(tx, r, "2026-12-23T00:00:00Z").await?;
                    }
                    Ok::<(), anyhow::Error>(())
                })
            })
            .await
            .unwrap();
        })
        .await;
    stand
        .serving(OFTEN, None, |g| async move {
            g.cashier(dir).await;
            g.served_at(of_file).await;
            for fiscal_number in registers {
                until("the skipped row is said", || async {
                    g.audited(fiscal_number, NOT_SERVING_EVENT).await == 1
                })
                .await;
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert!(!accepts(shadowed).await, "the config file wins");
            assert!(!accepts(exposed).await, "never beyond this computer");
            let severities: Vec<String> =
                sqlx::query_scalar("SELECT severity FROM audit_log WHERE event_type = ?")
                    .bind(NOT_SERVING_EVENT)
                    .fetch_all(g.app.db())
                    .await
                    .unwrap();
            assert_eq!(severities, vec!["ERROR"; 3], "once each");
            // The page says where the register's listener comes from, and offers no port field.
            let page = g.sign_in().await;
            let shown = page.get(&format!("/kasa/{FN}/nalashtuvannia")).await.body;
            assert!(shown.contains("prro.toml"), "{shown}");
            assert!(!shown.contains("name=\"listener_port\""), "{shown}");
        })
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_command_line_beside_the_service_makes_and_moves_a_listener() {
    let stand = Stand::new(&[]);
    let (first, second) = (free_port(), free_port());
    let (dir, cfg_path) = (stand.dir.path(), stand.cfg_path());
    stand
        .serving(OFTEN, None, |g| async move {
            until("the gateway runs", || accepts(g.admin)).await;
            let args = AddFnArgs {
                fiscal_number: FN.into(),
                tax_number: "12345678".into(),
                fiscal_mode: "test".into(),
                vat_payer_inn: None,
                org_name: Some("ТОВ Тест".into()),
                point_name: Some("Магазин 1".into()),
                org_address: Some("м. Київ".into()),
                no_offline: false,
                national_check: false,
                tsp: false,
                min_offline_codes: 0,
                max_offline_codes: 0,
            };
            run_add_fn_on_port(&cfg_path, args, Some(first))
                .await
                .expect("add-fn --port");
            g.cashier(dir).await;
            g.served_at(first).await;

            let addr = run_set_listener(&cfg_path, FN.into(), Some(second))
                .await
                .expect("set-listener --port");
            assert_eq!(addr, at(second));
            g.served_at(second).await;
            until("the first port is closed", || async {
                !accepts(first).await
            })
            .await;
            assert_eq!(stored(&g.app).await, vec![(FN.to_string(), second)]);
        })
        .await;
}

/// The audit row of a moved listener names the address the register had — its own, with another
/// register's listener in the table beside it — and the row of the first one says there was none.
#[tokio::test(flavor = "multi_thread")]
async fn a_moved_listeners_audit_row_names_the_registers_own_earlier_address() {
    let stand = Stand::new(&[]);
    let (first, others, second) = (free_port(), free_port(), free_port());
    let cfg = &stand.cfg;
    let rows: Vec<String> = stand
        .at_rest(|app| async move {
            for fiscal_number in [FN, OTHER_FN] {
                sqlx::query(
                    "INSERT INTO fiscal_number_config(fiscal_number, tax_number, fiscal_mode) \
                     VALUES (?, '12345678', 'test')",
                )
                .bind(fiscal_number)
                .execute(app.db())
                .await
                .unwrap();
                prro::runtime::bootstrap::bootstrap_fn_defaults(app.db_secure(), fiscal_number)
                    .await
                    .unwrap();
            }
            for (fiscal_number, port) in [(FN, first), (OTHER_FN, others), (FN, second)] {
                let (main, secure) = (app.db(), app.db_secure());
                let port = Some(port);
                let addr = set_listener_by(cfg, main, secure, fiscal_number, port, None, None)
                    .await
                    .expect("the listener is saved");
                assert_eq!(Some(addr.port()), port);
            }
            sqlx::query_scalar(
                "SELECT event_payload_json FROM audit_log WHERE entity_type = 'operator' \
                 AND entity_id = ? AND event_type = ? ORDER BY audit_id",
            )
            .bind(FN)
            .bind(LISTENER_AUDIT_EVENT)
            .fetch_all(app.db())
            .await
            .unwrap()
        })
        .await;
    let rows: Vec<serde_json::Value> = rows
        .iter()
        .map(|payload| serde_json::from_str(payload).unwrap())
        .collect();
    assert_eq!(rows.len(), 2, "one row a save: {rows:?}");
    assert_eq!(rows[0]["address"], at(first).to_string());
    assert_eq!(
        rows[0].get("previous"),
        Some(&serde_json::Value::Null),
        "there was no listener before the first one"
    );
    assert_eq!(rows[1]["address"], at(second).to_string());
    assert_eq!(
        rows[1]["previous"],
        at(first).to_string(),
        "the register's own earlier address"
    );
}

/// The serving process keeps its fronts while the core starts, stops and starts again (a
/// self-update that changed nothing): a page-made listener answers the refusal in force until
/// the core serves, and again after it.
#[tokio::test(flavor = "multi_thread")]
async fn a_page_made_listener_answers_while_the_core_is_away() {
    const STARTING: FixedRefusal = FixedRefusal {
        code: "GATEWAY_STARTING",
        retry_after_secs: 5,
        message: "Програма запускається.",
    };
    let stand = Stand::new(&[]);
    let port = free_port();
    installed_with(&stand, port).await;

    let fronts = Arc::new(
        ListenerFronts::bind(&stand.cfg.listeners, Some(STARTING), None)
            .await
            .unwrap(),
    );
    fronts.open();
    let refused = || async {
        let answer = status(port, FN).await.expect("the listener accepts");
        assert_eq!(answer.status, 503, "{}", answer.body);
        assert!(answer.body.contains("GATEWAY_STARTING"), "{}", answer.body);
    };
    stand
        .at_rest(|app| {
            let fronts = Arc::clone(&fronts);
            async move { bind_before_the_core(&app, &fronts).await }
        })
        .await;
    refused().await;
    for _round in 0..2 {
        let fronts = &fronts;
        stand
            .serving(NEVER, Some(fronts), |g| async move {
                g.served_at(port).await;
                // As the serving process does: the refusal first, then the core's stop.
                fronts.refuse(STARTING);
            })
            .await;
        refused().await;
    }
}
