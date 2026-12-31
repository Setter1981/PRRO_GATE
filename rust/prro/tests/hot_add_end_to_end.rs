//! Hot add, end to end: a register added beside a running service is served by its
//! listener without a restart.
//!
//! The service runs (`supervisor::run_with_reload`, a short watch interval, its mark held as
//! `prro serve` holds it) with a listener for a register that does not exist yet. The real
//! `prro admin add-fn` (`admin_w4_z0::run_add_fn`) runs beside it, then what `prro admin
//! add-operator` writes, through the same `admin::open_for_settings`. What is pinned: the
//! empty listener answers `503 FN_NOT_PROVISIONED` and writes nothing; the watch loop brings
//! the register up, publishes it and only THEN makes its listener serve it; a register known
//! at start is not touched; a register with no listener is reported once; a register whose
//! payment slots arrive late is retried by itself; `add-fn` beside a service of another
//! schema is refused.
//!
//! `run_add_operator` itself is not driven: it reads the key's password from the process's
//! own stdin (no seam) and opens the key with the production JKS loader, which needs a real
//! key and its password. The test runs what it runs after that — `open_for_settings` +
//! `admin::add_operator`, the rows it writes — and the service loads keys with a stub.

mod common;

use std::future::Future;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use prro::admin::{add_operator, open_for_settings, AddOperatorInput};
use prro::admin_w4_z0::{run_add_fn, AddFnArgs};
use prro::config::AppConfig;
use prro::crypto::session::SigningSession;
use prro::db::models::enums::{FiscalMode, NodeMode, ShiftState};
use prro::db::repositories::fiscal_number_config::{self as fn_repo, NewFnConfig};
use prro::db::repositories::{node_state, operators as ops_repo};
use prro::runtime::bindings::{
    registry_channel, BindingsRegistry, KeyLoadFailure, OperatorKeyLoader, RegistryHandle,
    RegistryPublisher,
};
use prro::runtime::coding::Coding;
use prro::runtime::ingress::server::FN_NOT_PROVISIONED;
use prro::runtime::registry_reload::{fingerprint, Reloader};
use prro::runtime::singleton::{acquire, acquire_for_settings, acquire_serving, SettingsLock};
use prro::services::write_path::stage_sign::SigningContext;
use prro::transports::dps::channel::DpsChannel;
use prro::transports::dps::error::DpsError;
use prro::App;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use common::StubDpsChannel;

/// Known at start, with a listener.
const FN: &str = "4000000001";
/// Added while the service runs, with a listener.
const LATE_FN: &str = "4000000003";
/// Added while the service runs, with NO listener.
const UNHEARD_FN: &str = "4000000005";
const PRIMARY: &str = "3000000001";
const LATE_OP: &str = "3000000003";

/// A loopback address: a test one — the main address of a TEST gateway.
const TEST_GATEWAY: &str = "http://127.0.0.1:1";

/// A real DER certificate: the register's identity for the tax service is signed over it,
/// and the status route reports its date.
const FIXTURE_CERT_DER: &[u8] = include_bytes!("fixtures/SELF_SIGNED_ENC_6929.cer");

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
        ctx.session = SigningSession::new_for_test_valid_until(
            operator_id.to_string(),
            [7u8; 32],
            FIXTURE_CERT_DER.to_vec(),
            chrono::Utc::now() + chrono::Duration::days(365),
        );
        Ok(ctx)
    }
}

fn slashes(p: &Path) -> String {
    p.display().to_string().replace('\\', "/")
}

/// A loopback port for one of the service's listeners, RESERVED for the rest of this test
/// process (nextest runs each test in its own process).
///
/// The service binds the port itself, from the config, well after this returns. Picking a port
/// with a listener and dropping it left a window in which another process on the machine could
/// take it; the service's bind then failed (a start failure by design, `supervisor.rs` RS-2
/// ingress bind) and every request was refused — a load flake. The reservation is a socket
/// bound with `SO_REUSEADDR` and never listening: the kernel hands the port to no other bind,
/// while the service's own bind (also `SO_REUSEADDR`) and `listen` still succeed on it.
async fn free_port() -> u16 {
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.set_reuseaddr(true).unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let port = socket.local_addr().unwrap().port();
    // Held, not listening, until the test process exits.
    std::mem::forget(socket);
    port
}

fn config_text(dir: &Path, known_port: u16, late_port: u16) -> String {
    format!(
        r#"
app_name = "prro"
version = "0.1.0"

[database]
db_path = "{db}"
secure_db_path = "{secure}"

[admin_ui]
enabled = false
listen = "127.0.0.1:8081"

[[listeners]]
type = "rest_http"
port = {known_port}
driver_id = "drv-known"
fn = "{FN}"
listen_addr = "127.0.0.1"

[[listeners]]
type = "rest_http"
port = {late_port}
driver_id = "drv-late"
fn = "{LATE_FN}"
listen_addr = "127.0.0.1"
"#,
        db = slashes(&dir.join("main.db")),
        secure = slashes(&dir.join("secure.db")),
    )
}

fn config_row(fiscal_number: &str) -> NewFnConfig {
    NewFnConfig {
        fiscal_number: fiscal_number.into(),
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
    }
}

fn add_fn_args(fiscal_number: &str) -> AddFnArgs {
    AddFnArgs {
        fiscal_number: fiscal_number.into(),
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
    }
}

/// A cashier row, the way the service's own tests write one (the stub loader opens any key).
async fn operator_in(app: &App, key_dir: &Path, fiscal_number: &str, operator_id: &str) {
    let key_path = key_dir.join(format!("{fiscal_number}-{operator_id}.dat"));
    std::fs::write(&key_path, b"key").unwrap();
    ops_repo::insert(
        app.db_secure(),
        &ops_repo::NewOperator {
            operator_id: operator_id.into(),
            fiscal_number: fiscal_number.into(),
            name: operator_id.into(),
            key_path: key_path.display().to_string(),
            key_pass_enc: Coding::encode(b"secret1").expect("encode"),
        },
    )
    .await
    .unwrap();
}

/// A register as `add-fn` + `add-operator` leave it, written straight to the databases.
async fn register_with_cashier(app: &App, key_dir: &Path, fiscal_number: &str) {
    fn_repo::insert(app.db(), &config_row(fiscal_number))
        .await
        .unwrap();
    prro::runtime::bootstrap::bootstrap_fn_defaults(app.db_secure(), fiscal_number)
        .await
        .unwrap();
    operator_in(app, key_dir, fiscal_number, LATE_OP).await;
}

struct Stand {
    dir: tempfile::TempDir,
    cfg_path: PathBuf,
    app: App,
    live: RegistryHandle,
    publisher: RegistryPublisher,
    reloader: Reloader,
    known: SocketAddr,
    late: SocketAddr,
}

/// A service "at start": `FN` with its primary cashier and a closed shift; listeners for
/// `FN` and for `LATE_FN`, which does not exist yet.
async fn stand() -> Stand {
    stand_configured("").await
}

/// [`stand`], its configuration ending in `sections`.
async fn stand_configured(sections: &str) -> Stand {
    let dir = tempfile::tempdir().unwrap();
    let (known_port, late_port) = (free_port().await, free_port().await);
    let text = config_text(dir.path(), known_port, late_port) + sections;
    let cfg_path = dir.path().join("prro.toml");
    std::fs::write(&cfg_path, &text).unwrap();
    let app = App::boot(AppConfig::from_toml(&text).unwrap())
        .await
        .unwrap();
    let key_dir = dir.path().join("keys");
    std::fs::create_dir_all(&key_dir).unwrap();
    fn_repo::insert(app.db(), &config_row(FN)).await.unwrap();
    prro::runtime::bootstrap::bootstrap_fn_defaults(app.db_secure(), FN)
        .await
        .unwrap();
    node_state::upsert_initial(app.db(), FN, NodeMode::Online, ShiftState::Closed, 1)
        .await
        .unwrap();
    operator_in(&app, &key_dir, FN, PRIMARY).await;

    let main: Arc<dyn DpsChannel> = Arc::new(StubDpsChannel::new(Err(DpsError::Transport(
        "not used".into(),
    ))));
    let built_from = fingerprint(&app).await.unwrap();
    let first =
        BindingsRegistry::build_from_db(app.db_secure(), app.db(), Arc::clone(&main), &Keys)
            .await
            .unwrap()
            .with_main_endpoint(TEST_GATEWAY);
    let (publisher, live) = registry_channel(Arc::new(first));
    let reloader = Reloader {
        endpoint: TEST_GATEWAY.into(),
        dps: main,
        test_route: None,
        loader: Arc::new(Keys),
        known_at_start: [FN.to_string()].into_iter().collect(),
        every: Duration::from_millis(40),
        built_from: Some(built_from),
    };
    let at = |port: u16| format!("127.0.0.1:{port}").parse().unwrap();
    Stand {
        dir,
        cfg_path,
        app,
        live,
        publisher,
        reloader,
        known: at(known_port),
        late: at(late_port),
    }
}

/// Run the service, with its mark held as `prro serve` holds it, while `client` runs; then
/// stop it. The service must shut down cleanly.
async fn while_serving<T>(
    app: App,
    live: RegistryHandle,
    publisher: RegistryPublisher,
    reloader: Reloader,
    client: impl Future<Output = T>,
) -> T {
    let db = app.config().database.db_path.clone();
    let _serving = acquire_serving(&db).expect("the service's mark");
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let service =
        prro::runtime::supervisor::run_with_reload(app, live, publisher, reloader, async {
            let _ = stopped.await;
        });
    let client = async {
        let out = client.await;
        stop.send(()).unwrap();
        out
    };
    // The service only ends after the client has sent `stop`. If it ends first (it could not
    // start, e.g. a listener's bind failed), report ITS error — not the client's refused
    // connections that follow from it.
    let (served, out) = tokio::time::timeout(Duration::from_secs(90), async {
        tokio::pin!(service);
        tokio::pin!(client);
        tokio::select! {
            biased;
            served = &mut service => {
                panic!("the service stopped before the client was done: {served:?}")
            }
            out = &mut client => (service.await, out),
        }
    })
    .await
    .expect("the service must not hang");
    served.expect("the service runs and shuts down cleanly");
    out
}

/// One raw HTTP/1.1 exchange: the status code and the body.
async fn http(addr: SocketAddr, method: &str, path: &str, body: &str) -> (u16, String) {
    // The listener comes up once the service has started; wait for it on the condition. A
    // service that stopped is reported by `while_serving` with its own error; this deadline only
    // catches a running service whose listener never accepts.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    let mut s = loop {
        match tokio::net::TcpStream::connect(addr).await {
            Ok(s) => break s,
            Err(e) if tokio::time::Instant::now() >= deadline => {
                panic!("{addr}: the running service's listener accepted no connection in 20 s: {e}")
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
        }
    };
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    s.write_all(req.as_bytes()).await.unwrap();
    let mut out = Vec::new();
    s.read_to_end(&mut out).await.unwrap();
    let text = String::from_utf8_lossy(&out).into_owned();
    let code = text
        .get(9..12)
        .and_then(|c| c.parse().ok())
        .unwrap_or_else(|| panic!("an HTTP response: {text}"));
    let body = text
        .split_once("\r\n\r\n")
        .map(|(_, b)| b.to_string())
        .unwrap_or_default();
    (code, body)
}

async fn status(addr: SocketAddr, fiscal_number: &str) -> (u16, String) {
    http(addr, "GET", &format!("/v1/status/{fiscal_number}"), "").await
}

async fn count(app: &App, sql: &str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(app.db()).await.unwrap()
}

/// How many registry audit rows of `event` there are about `fiscal_number`.
async fn rows(app: &App, fiscal_number: &str, event: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM audit_log WHERE entity_type = 'registry' AND entity_id = ? \
         AND event_type = ?",
    )
    .bind(fiscal_number)
    .bind(event)
    .fetch_one(app.db())
    .await
    .unwrap()
}

/// The registry audit events about `fiscal_number`, in order.
async fn events(app: &App, fiscal_number: &str) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT event_type FROM audit_log WHERE entity_type = 'registry' AND entity_id = ? \
         ORDER BY audit_id",
    )
    .bind(fiscal_number)
    .fetch_all(app.db())
    .await
    .unwrap()
}

async fn until<F, Fut>(what: &str, mut check: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    for _ in 0..1000 {
        if check().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("not within 20 s: {what}");
}

// ── a register added beside the running service ────────────────────────────

/// What a client and the databases saw while a register was added beside the service.
struct Seen {
    late_status_before: (u16, String),
    late_post_before: (u16, String),
    inbox_rows_before: i64,
    add_fn: Result<(), String>,
    add_operator: Result<(), String>,
    /// Every answer the late listener gave after the commands, up to its first 200; with,
    /// for each, whether the registry in force had the register's binding right after it.
    late_answers: Vec<((u16, String), bool)>,
    late_post_after: (u16, String),
    late_events: Vec<String>,
    /// Every status code of the register known at start: before, during, after.
    known_codes: Vec<u16>,
    known_binding_kept: bool,
}

async fn a_register_added_beside_the_service() -> Seen {
    let Stand {
        dir,
        cfg_path,
        app,
        live,
        publisher,
        reloader,
        known,
        late,
    } = stand().await;
    let (service_app, service_live) = (app.clone(), live.clone());
    let cfg = AppConfig::from_toml(&std::fs::read_to_string(&cfg_path).unwrap()).unwrap();
    let key_path = dir.path().join("keys").join("late.dat");
    std::fs::write(&key_path, b"key").unwrap();
    let client = async {
        let (app, live) = (&app, &live);
        let mut known_codes = vec![status(known, FN).await.0];
        let at_start = live.current();
        assert!(at_start.get(FN).is_some(), "the known register is served");

        let late_status_before = status(late, LATE_FN).await;
        let late_post_before = http(
            late,
            "POST",
            "/v1/ingress/webcheck",
            r#"{"fiscal_number":"4000000003","command":"SELL"}"#,
        )
        .await;
        let inbox_rows_before = count(app, "SELECT COUNT(*) FROM ingress_inbox").await;

        // `prro admin add-fn`, the real one, beside the service.
        let add_fn = run_add_fn(&cfg_path, add_fn_args(LATE_FN))
            .await
            .map_err(|e| e.to_string());
        known_codes.push(status(known, FN).await.0);
        // What `prro admin add-operator` does once the key has been opened.
        let add_operator = async {
            let pools = open_for_settings(&cfg).await.map_err(|e| e.to_string())?;
            assert!(pools.beside_service, "the command runs beside the service");
            let done = add_operator(
                &pools.main,
                &pools.secure,
                AddOperatorInput {
                    operator_id: LATE_OP.into(),
                    name: "Late Cashier".into(),
                    key_path: key_path.display().to_string(),
                    fiscal_number: LATE_FN.into(),
                    password: zeroize::Zeroizing::new(b"secret1".to_vec()),
                },
            )
            .await
            .map_err(|e| e.to_string());
            pools.secure.close().await;
            pools.main.close().await;
            done
        }
        .await;

        let mut late_answers = Vec::new();
        if add_fn.is_ok() && add_operator.is_ok() {
            for _ in 0..1000 {
                let answer = status(late, LATE_FN).await;
                let bound = live.current().get(LATE_FN).is_some();
                let served = answer.0 == 200;
                late_answers.push((answer, bound));
                known_codes.push(status(known, FN).await.0);
                if served {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
        let late_post_after = http(late, "POST", "/v1/ingress/no-such-source", "{}").await;
        if late_answers.last().is_some_and(|(a, _)| a.0 == 200) {
            until("the activation is written down", move || async move {
                rows(app, LATE_FN, "LISTENER_ACTIVATED").await > 0
            })
            .await;
        }
        let late_events = events(app, LATE_FN).await;
        known_codes.push(status(known, FN).await.0);
        let now = live.current();
        let known_binding_kept = std::ptr::eq(at_start.get(FN).unwrap(), now.get(FN).unwrap());
        Seen {
            late_status_before,
            late_post_before,
            inbox_rows_before,
            add_fn,
            add_operator,
            late_answers,
            late_post_after,
            late_events,
            known_codes,
            known_binding_kept,
        }
    };
    while_serving(service_app, service_live, publisher, reloader, client).await
}

#[tokio::test]
async fn a_register_added_beside_a_running_service_starts_answering() {
    let seen = a_register_added_beside_the_service().await;

    // Before: the empty listener refuses, typed, and writes nothing.
    assert_eq!(
        seen.late_status_before.0, 503,
        "{:?}",
        seen.late_status_before
    );
    assert!(seen.late_status_before.1.contains(FN_NOT_PROVISIONED));
    assert_eq!(seen.late_post_before.0, 503, "{:?}", seen.late_post_before);
    assert!(seen.late_post_before.1.contains(FN_NOT_PROVISIONED));
    assert_eq!(seen.inbox_rows_before, 0, "nothing reached the inbox");

    // The commands ran beside the service.
    seen.add_fn.as_ref().expect("add-fn beside the service");
    seen.add_operator
        .as_ref()
        .expect("add-operator beside the service");

    // Then the listener serves the register.
    let ((code, body), _) = seen.late_answers.last().expect("asked").clone();
    assert_eq!(code, 200, "the listener serves the register: {body}");
    let json: serde_json::Value = serde_json::from_str(&body).expect("status json");
    assert_eq!(json["fiscal_number"], LATE_FN, "{json}");
    assert_eq!(json["node_mode"], "ONLINE", "{json}");
    // The ingress handler's own answer, no longer the empty front's.
    assert_ne!(seen.late_post_after.0, 503, "{:?}", seen.late_post_after);
    assert!(
        seen.late_post_after.1.contains("UNKNOWN_SOURCE"),
        "{:?}",
        seen.late_post_after
    );
    // Brought up, then its listener made to serve it.
    let brought_up = seen
        .late_events
        .iter()
        .position(|e| e == "REGISTRY_REGISTER_BROUGHT_UP");
    let activated = seen
        .late_events
        .iter()
        .position(|e| e == "LISTENER_ACTIVATED");
    assert!(
        brought_up.is_some() && activated.is_some() && brought_up < activated,
        "{:?}",
        seen.late_events
    );
    assert_eq!(
        seen.late_events
            .iter()
            .filter(|e| *e == "LISTENER_ACTIVATED")
            .count(),
        1,
        "activated once: {:?}",
        seen.late_events
    );
}

#[tokio::test]
async fn a_register_known_at_start_is_unaffected() {
    let seen = a_register_added_beside_the_service().await;

    assert!(seen.late_answers.last().is_some_and(|(a, _)| a.0 == 200));
    assert!(seen.known_codes.len() >= 4, "{:?}", seen.known_codes);
    assert!(
        seen.known_codes.iter().all(|c| *c == 200),
        "the register known at start answered 200 before, during and after: {:?}",
        seen.known_codes
    );
    assert!(
        seen.known_binding_kept,
        "the register known at start keeps the very binding it had"
    );
}

/// The running service's listeners accept the sources its configuration lists (`[ingress]
/// sources`), and only those.
#[tokio::test]
async fn the_running_service_accepts_the_configured_sources() {
    let Stand {
        dir: _dir,
        app,
        live,
        publisher,
        reloader,
        known,
        ..
    } = stand_configured("\n[ingress]\nsources = [\"webcheck\", \"pos-b\"]\n").await;
    let client = async {
        let mut answers = Vec::new();
        for source in ["webcheck", "pos-b", "pos-c"] {
            answers.push(http(known, "POST", &format!("/v1/ingress/{source}"), "{not json").await);
        }
        answers
    };
    let answers = while_serving(app, live, publisher, reloader, client).await;
    let seen: Vec<(u16, bool, bool)> = answers
        .iter()
        .map(|(code, body)| {
            (
                *code,
                body.contains("MALFORMED_JSON"),
                body.contains("UNKNOWN_SOURCE"),
            )
        })
        .collect();
    assert_eq!(
        seen,
        [(400, true, false), (400, true, false), (404, false, true)],
        "{answers:?}"
    );
}

#[tokio::test]
async fn the_front_is_activated_after_the_registry_is_published() {
    let seen = a_register_added_beside_the_service().await;

    let first_served = seen
        .late_answers
        .iter()
        .position(|((code, _), _)| *code == 200)
        .expect("the listener came to serve the register");
    let ((_, body), bound_after) = &seen.late_answers[first_served];
    // The request itself read the registry in force: the key's date comes from the
    // register's binding there.
    let json: serde_json::Value = serde_json::from_str(body).expect("status json");
    assert!(
        json["key_valid_to"].is_string(),
        "the first answer already found the register's binding: {json}"
    );
    assert!(bound_after, "and the registry in force has it");
    // Every answer before it was the empty front's.
    for ((code, body), _) in &seen.late_answers[..first_served] {
        assert_eq!(*code, 503, "{body}");
        assert!(body.contains(FN_NOT_PROVISIONED), "{body}");
    }
}

// ── a register added after the start set was read ──────────────────────────

/// `prro serve` reads the registers it starts with ONCE (`Reloader::known_at_start`). A
/// register a settings command adds after that read — here: in the table before the
/// supervisor runs, but not in its start set — is not served at once: its listener is
/// parked, the boot reconciliation leaves it alone, and the watch loop brings it up and
/// then makes the listener serve it.
#[tokio::test]
async fn a_register_added_after_the_start_set_was_read_is_parked_then_brought_up() {
    let Stand {
        dir,
        app,
        live,
        publisher,
        reloader,
        late,
        ..
    } = stand().await;
    // After the start set (`known_at_start` = FN), the registry and its fingerprint.
    register_with_cashier(&app, &dir.path().join("keys"), LATE_FN).await;
    let (service_app, service_live) = (app.clone(), live.clone());
    let client = async {
        let app = &app;
        until("the listener serves the register", move || async move {
            status(late, LATE_FN).await.0 == 200
                && rows(app, LATE_FN, "LISTENER_ACTIVATED").await == 1
        })
        .await;
        let parked_at_bind: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM audit_log WHERE entity_type = 'ingress_listener' \
             AND entity_id = ? AND event_type = 'INGRESS_LISTENER_FN_NOT_PROVISIONED'",
        )
        .bind(LATE_FN)
        .fetch_one(app.db())
        .await
        .unwrap();
        (parked_at_bind, events(app, LATE_FN).await)
    };
    let (parked_at_bind, late_events) =
        while_serving(service_app, service_live, publisher, reloader, client).await;

    assert_eq!(parked_at_bind, 1, "bound as not provisioned, not as Ready");
    // Fresh when the loop looked (the boot reconciliation left it alone), brought up, then
    // its listener made to serve it.
    let brought_up = late_events
        .iter()
        .position(|e| e == "REGISTRY_REGISTER_BROUGHT_UP");
    let activated = late_events.iter().position(|e| e == "LISTENER_ACTIVATED");
    assert!(
        brought_up.is_some() && brought_up < activated,
        "{late_events:?}"
    );
}

/// The registry the service starts with holds the registers of the start set and no other:
/// one whose rows were written after that set was read is not bound at start (it would be
/// served around its boot work), and the registers of the set are all still there.
#[tokio::test]
async fn the_start_registry_holds_only_the_registers_of_the_start_set() {
    let Stand { dir, app, .. } = stand().await;
    register_with_cashier(&app, &dir.path().join("keys"), LATE_FN).await;
    let main: Arc<dyn DpsChannel> = Arc::new(StubDpsChannel::new(Err(DpsError::Transport(
        "not used".into(),
    ))));
    let build = || async {
        BindingsRegistry::build_from_db(app.db_secure(), app.db(), Arc::clone(&main), &Keys)
            .await
            .unwrap()
    };
    let everything = build().await;
    assert!(
        everything.get(FN).is_some() && everything.get(LATE_FN).is_some(),
        "the tables hold both registers"
    );

    let start_set: std::collections::HashSet<String> = [FN.to_string()].into_iter().collect();
    let at_start = build().await.only(&start_set);
    assert!(at_start.get(FN).is_some(), "a register of the start set");
    assert!(at_start.get(LATE_FN).is_none(), "one added after the read");
    assert_eq!(at_start.len(), 1);
}

// ── a register with no listener ────────────────────────────────────────────

#[tokio::test]
async fn a_register_without_a_listener_is_reported_once() {
    let Stand {
        dir,
        app,
        live,
        publisher,
        reloader,
        known,
        ..
    } = stand().await;
    let (service_app, service_live) = (app.clone(), live.clone());
    let key_dir = dir.path().join("keys");
    let client = async {
        let (app, live, key_dir) = (&app, &live, &key_dir);
        // The service is serving (its listeners are bound) before anything is added.
        assert_eq!(status(known, FN).await.0, 200);
        register_with_cashier(app, key_dir, UNHEARD_FN).await;
        until("brought up and reported", move || async move {
            let bound = live.current().get(UNHEARD_FN).is_some();
            bound && rows(app, UNHEARD_FN, "REGISTER_HAS_NO_LISTENER").await > 0
        })
        .await;
        // Further reloads: a cashier added to the register known at start, twice.
        for cashier in ["3000000007", "3000000009"] {
            operator_in(app, key_dir, FN, cashier).await;
            until("the cashier can sign", move || async move {
                live.current()
                    .get(FN)
                    .is_some_and(|b| b.signer_for(Some(cashier)).is_ok())
            })
            .await;
        }
        // A reload publishes the new registry first and records itself after: the cashier
        // can sign a moment before the reload's row is there. Wait for both rows, then give
        // an unwanted third reload (or a second report) time to show itself.
        until("both reloads are recorded", move || async move {
            rows(app, FN, "REGISTRY_RELOADED").await >= 2
        })
        .await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        (
            rows(app, UNHEARD_FN, "REGISTER_HAS_NO_LISTENER").await,
            rows(app, UNHEARD_FN, "LISTENER_ACTIVATED").await,
            rows(app, FN, "REGISTRY_RELOADED").await,
        )
    };
    let (reported, activated, reloads) =
        while_serving(service_app, service_live, publisher, reloader, client).await;

    assert_eq!(reloads, 2, "two further reloads took place");
    assert_eq!(reported, 1, "reported once, also after further reloads");
    assert_eq!(activated, 0, "there is nothing to activate");
}

// ── a register that was not ready ──────────────────────────────────────────

#[tokio::test]
async fn a_register_whose_slots_arrive_late_is_brought_up_without_another_settings_change() {
    let Stand {
        dir,
        app,
        live,
        publisher,
        reloader,
        late,
        ..
    } = stand().await;
    let (service_app, service_live) = (app.clone(), live.clone());
    let key_dir = dir.path().join("keys");
    let client = async {
        let (app, live, key_dir) = (&app, &live, &key_dir);
        // The service is serving (its listeners are bound) before anything is added.
        assert_eq!(status(late, LATE_FN).await.0, 503);
        // The register and its cashier, but no payment slots yet.
        fn_repo::insert(app.db(), &config_row(LATE_FN))
            .await
            .unwrap();
        operator_in(app, key_dir, LATE_FN, LATE_OP).await;
        until("the preflight failed", move || async move {
            rows(app, LATE_FN, "HOT_ADD_PREFLIGHT_FAILED").await > 0
        })
        .await;
        // Many ticks (every 40 ms) go by: retried, and not written about again.
        tokio::time::sleep(Duration::from_millis(800)).await;
        let failed_while_waiting = rows(app, LATE_FN, "HOT_ADD_PREFLIGHT_FAILED").await;
        let left_out = live.current().get(LATE_FN).is_none();
        let still_empty = status(late, LATE_FN).await.0;

        // The slots arrive; nothing the fingerprint covers changes.
        let settings_before = fingerprint(app).await.unwrap();
        prro::runtime::bootstrap::bootstrap_fn_defaults(app.db_secure(), LATE_FN)
            .await
            .unwrap();
        let settings_after = fingerprint(app).await.unwrap();

        until("the listener serves the register", move || async move {
            status(late, LATE_FN).await.0 == 200
                && rows(app, LATE_FN, "LISTENER_ACTIVATED").await == 1
        })
        .await;
        (
            failed_while_waiting,
            left_out,
            still_empty,
            settings_before == settings_after,
            rows(app, LATE_FN, "HOT_ADD_PREFLIGHT_FAILED").await,
            events(app, LATE_FN).await,
        )
    };
    let (failed_while_waiting, left_out, still_empty, unchanged, failed, late_events) =
        while_serving(service_app, service_live, publisher, reloader, client).await;

    assert_eq!(failed_while_waiting, 1, "written once over many retries");
    assert!(left_out, "not brought up while its slots are missing");
    assert_eq!(still_empty, 503);
    assert!(unchanged, "the slots are not part of the fingerprint");
    assert_eq!(failed, 1, "{late_events:?}");
    assert!(
        late_events.contains(&"REGISTRY_REGISTER_BROUGHT_UP".to_string()),
        "{late_events:?}"
    );
}

// ── `add-fn` beside a service of another schema ────────────────────────────

#[tokio::test]
async fn add_fn_beside_a_service_of_another_schema_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let text = config_text(dir.path(), free_port().await, free_port().await);
    let cfg_path = dir.path().join("prro.toml");
    std::fs::write(&cfg_path, &text).unwrap();
    let cfg = AppConfig::from_toml(&text).unwrap();
    // Both databases exist and are migrated.
    prro::db::open_pool(&cfg.database.db_path)
        .await
        .unwrap()
        .close()
        .await;
    prro::db::open_secure_pool(&cfg.database.secure_db_path)
        .await
        .unwrap()
        .close()
        .await;
    // The gateway that serves is NEWER than this program: its database carries a migration
    // this program does not know.
    let pool = prro::db::open_pool_no_migrate(&cfg.database.db_path)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time) \
         VALUES ((SELECT MAX(version) + 1 FROM _sqlx_migrations), 'from the future', 1, x'00', 0)",
    )
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;
    let main = acquire(&cfg.database.db_path).expect("the service's main lock");
    let serving = acquire_serving(&cfg.database.db_path).expect("the service's mark");

    let refused = run_add_fn(&cfg_path, add_fn_args(LATE_FN))
        .await
        .expect_err("refused");

    let text = refused.to_string();
    assert!(text.contains("SAME version"), "{text}");
    assert!(text.contains("main schema"), "{text}");
    // The settings lock was given back.
    assert!(matches!(
        acquire_for_settings(&cfg.database.db_path),
        Ok(SettingsLock::BesideService(_))
    ));
    drop(serving);
    drop(main);
    // Nothing was written.
    let pool = prro::db::open_pool_no_migrate(&cfg.database.db_path)
        .await
        .unwrap();
    let registers: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM fiscal_number_config")
        .fetch_one(&pool)
        .await
        .unwrap();
    pool.close().await;
    assert_eq!(registers, 0);
}
