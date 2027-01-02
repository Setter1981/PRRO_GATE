//! The serving process (`update::serve::serve_gateway`, the supervisor on) always answers the
//! cash-register program on its listeners — never a refused connection once they are bound:
//!
//! * from the bind (right after the start-up side of the self-update, before the core starts)
//!   until the core serves: `503 GATEWAY_STARTING` on every route of every listener; once it
//!   serves, the real router — and a register that is not provisioned still says
//!   `FN_NOT_PROVISIONED`;
//! * while an install runs (here: a pre-flight that hangs until its timeout): `503
//!   GATEWAY_UPDATING` on every route, nothing recorded; the install abandoned before the swap,
//!   the same process serves again on the same listeners.
//!
//! Unix only (a shell-script package).

#![cfg(unix)]

use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};

use prro::db::models::enums::FiscalMode;
use prro::db::repositories::fiscal_number_config as fn_cfg;
use prro::update::controller::UpdateRequest;
use prro::update::manifest::{TrustRoot, Urgency, Version};
use prro::update::serve::{AfterServe, ServeOptions};

const FN: &str = "4000000001";
const FN_UNKNOWN: &str = "4000000002";

fn v(s: &str) -> Version {
    s.parse().unwrap()
}

/// A loopback port reserved for this test process (`pilot_boot_without_fn`).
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

fn write_exe(path: &Path, bytes: &[u8]) {
    std::fs::write(path, bytes).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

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

const SELL: &str = r#"{"schema_version":"1.0","fiscal_number":"4000000001","command_type":"SELL",
    "idempotency_key":"away-1","cashier_id":"nobody","department":null,"return_check_number":null,
    "payload":{"direction":"SALE",
        "goods":[{"name":"Bread","quantity_milli":1000,"price_kopecks":10000,
                  "tax_group_1":1,"tax_group_2":0,"article_code":42}],
        "payments":[{"type":"CASH","amount_kopecks":10000}],
        "totals":{"sale_kopecks":10000,"return_kopecks":0}}}"#;

/// `503`, `code`, `Retry-After: retry` on every route of `addr`.
async fn assert_refuses_every_route(addr: SocketAddr, code: &str, retry: &str) {
    for (method, path, body) in [
        ("POST", "/v1/ingress/webcheck".to_string(), SELL),
        ("GET", format!("/v1/status/{FN}"), ""),
        ("GET", format!("/v1/print/{FN}?last=1"), ""),
        ("GET", "/".to_string(), ""),
    ] {
        let a = http(addr, method, &path, body)
            .await
            .unwrap_or_else(|| panic!("{method} {path}: nothing answered"));
        assert_eq!(a.status, 503, "{method} {path}: {a:?}");
        assert_eq!(a.body["error_code"], code, "{method} {path}: {a:?}");
        assert!(
            a.body["error_message"]
                .as_str()
                .is_some_and(|m| !m.is_empty()),
            "{method} {path}: {a:?}"
        );
        assert_eq!(
            a.retry_after.as_deref(),
            Some(retry),
            "{method} {path}: {a:?}"
        );
    }
}

struct Stand {
    dir: tempfile::TempDir,
    config: PathBuf,
    db: PathBuf,
    exe: PathBuf,
    port: u16,
    port_unknown: u16,
}

impl Stand {
    /// A provisioned register (no cashier needed: the status route answers from its node state)
    /// and a listener for a register that is not; `updates` — the `[updates]` section.
    async fn new(updates: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("var");
        std::fs::create_dir_all(&data).unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let exe = bin.join("prro");
        write_exe(&exe, b"#!/bin/sh\nexit 0\n");
        let db = data.join("main.db");
        let port = free_loopback_port();
        let port_unknown = free_loopback_port();
        let config = dir.path().join("prro.toml");
        std::fs::write(
            &config,
            format!(
                "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"{}\"\n\
                 secure_db_path = \"{}\"\n\n[admin_ui]\nenabled = false\nlisten = \"127.0.0.1:0\"\n\n\
                 [supervisor]\nenabled = true\n\n[supervisor.dps]\nendpoint = \"http://127.0.0.1:9\"\n\n\
                 [[listeners]]\ntype = \"rest_http\"\nport = {port}\ndriver_id = \"drv-away\"\n\
                 fn = \"{FN}\"\nlisten_addr = \"127.0.0.1\"\n\n\
                 [[listeners]]\ntype = \"rest_http\"\nport = {port_unknown}\ndriver_id = \"drv-away-2\"\n\
                 fn = \"{FN_UNKNOWN}\"\nlisten_addr = \"127.0.0.1\"\n\n{updates}",
                db.display(),
                data.join("secure.db").display(),
            ),
        )
        .unwrap();
        let cfg =
            prro::config::AppConfig::from_toml(&std::fs::read_to_string(&config).unwrap()).unwrap();
        let app = prro::App::boot(cfg).await.expect("boot");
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
            dir,
            config,
            db,
            exe,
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

    async fn inbox_rows(&self) -> i64 {
        let pool = prro::db::open_pool_no_migrate(&self.db).await.unwrap();
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM ingress_inbox")
            .fetch_one(&pool)
            .await
            .unwrap();
        pool.close().await;
        n
    }
}

/// The first answer on `addr` (connections are refused until the listener is bound).
async fn first_answer(addr: SocketAddr) -> Answer {
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(a) = http(addr, "GET", &format!("/v1/status/{FN}"), "").await {
            return a;
        }
        assert!(std::time::Instant::now() < deadline, "never bound");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Poll the status route until it answers `status`; every answer before must be a `503`
/// with one of `allowed` codes, and once anything answered, a connection is never refused.
async fn answers_until(addr: SocketAddr, status: u16, allowed: &[&str]) -> Answer {
    let deadline = std::time::Instant::now() + Duration::from_secs(90);
    let mut answered = false;
    loop {
        match http(addr, "GET", &format!("/v1/status/{FN}"), "").await {
            Some(a) if a.status == status => return a,
            Some(a) => {
                answered = true;
                assert_eq!(a.status, 503, "{a:?}");
                let code = a.body["error_code"].as_str().unwrap_or("-");
                assert!(allowed.contains(&code), "{a:?}");
            }
            None => assert!(
                !answered,
                "a connection was refused after the listener answered"
            ),
        }
        assert!(
            std::time::Instant::now() < deadline,
            "never answered {status}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// From the bind to the moment the core serves, every route of both listeners answers
/// `GATEWAY_STARTING` (the start is held, deterministically, by the service's serving mark —
/// which the supervisor waits for up to two seconds); then the real router, and the register
/// that is not provisioned says so.
#[tokio::test(flavor = "multi_thread")]
async fn a_start_answers_starting_until_the_core_serves() {
    let stand = Stand::new("").await;
    let mark = prro::runtime::singleton::acquire_serving(&stand.db).expect("the serving mark");
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let options = ServeOptions {
        exe: stand.exe.clone(),
        trust: prro::update::Trust::production(),
        start_lock_wait: Duration::from_secs(5),
    };
    let config = stand.config.clone();
    let serving = tokio::spawn(async move {
        prro::update::serve::serve_gateway(
            &config,
            async {
                let _ = stop_rx.await;
            },
            options,
        )
        .await
    });
    let first = first_answer(stand.addr()).await;
    assert_eq!(first.status, 503, "{first:?}");
    assert_eq!(first.body["error_code"], "GATEWAY_STARTING", "{first:?}");
    assert_refuses_every_route(stand.addr(), "GATEWAY_STARTING", "5").await;
    assert_refuses_every_route(stand.addr_unknown(), "GATEWAY_STARTING", "5").await;
    drop(mark);
    let served = answers_until(stand.addr(), 200, &["GATEWAY_STARTING"]).await;
    assert_eq!(served.body["fiscal_number"], FN, "{served:?}");
    assert!(served.body["pending_restart"].is_null(), "{served:?}");
    let unknown = http(stand.addr_unknown(), "GET", "/v1/status/4000000002", "")
        .await
        .unwrap();
    assert_eq!(unknown.status, 503, "{unknown:?}");
    assert_eq!(
        unknown.body["error_code"], "FN_NOT_PROVISIONED",
        "{unknown:?}"
    );
    assert_eq!(stand.inbox_rows().await, 0, "nothing refused was recorded");
    stop_tx.send(()).unwrap();
    let ended = tokio::time::timeout(Duration::from_secs(60), serving)
        .await
        .expect("the stop is not held by the fronts")
        .unwrap();
    assert_eq!(ended, Ok(AfterServe::Stopped));
    // Its listeners are gone with it.
    assert!(http(stand.addr(), "GET", "/", "").await.is_none());
}

/// An install whose pre-flight hangs until its timeout: from the moment it is asked, every route
/// answers `GATEWAY_UPDATING` and nothing is recorded; the install abandoned (nothing swapped),
/// the same process serves again on the same listeners — `GATEWAY_STARTING` in between at most.
#[tokio::test(flavor = "multi_thread")]
async fn an_install_refuses_every_route_and_an_abandoned_one_serves_again() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    let stand = Stand::new(&format!(
        "[updates]\nenabled = true\nmanifest_url = \"{}/rel/manifest.json\"\nrestart = \"exit\"\n\
         preflight_timeout_secs = 3\n",
        server.uri()
    ))
    .await;
    // The package: a program that only sleeps (its pre-flight never answers).
    let package = stand.dir.path().join("sleeper");
    write_exe(&package, b"#!/bin/sh\nexec sleep 30\n");
    let package_bytes = std::fs::read(&package).unwrap();
    let (pkcs8, public) = prro::update::manifest::generate_key_pair().unwrap();
    let manifest = prro::update::manifest::manifest_for_package(
        &package,
        &prro::update::manifest::ReleaseFacts {
            version: v("0.9.0"),
            urgency: Urgency::Urgent,
            package_url: "pkg".into(),
            target: prro::update::BUILD_TARGET.into(),
            min_from_version: None,
            notes: String::new(),
            issued_at: chrono::Utc::now().to_rfc3339(),
        },
    )
    .unwrap();
    let manifest_bytes = serde_json::to_vec_pretty(&manifest).unwrap();
    let signature = prro::update::manifest::sign_manifest(&pkcs8, &manifest_bytes).unwrap();
    let (second, second_public) = prro::update::manifest::generate_key_pair().unwrap();
    let countersigned = prro::update::manifest::sign_manifest(&second, &manifest_bytes).unwrap();
    for (p, body) in [
        ("/rel/manifest.json", manifest_bytes.clone()),
        ("/rel/manifest.json.sig", signature.into_bytes()),
        ("/rel/manifest.json.sig2", countersigned.into_bytes()),
        ("/rel/pkg", package_bytes),
    ] {
        Mock::given(method("GET"))
            .and(path(p))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(body))
            .mount(&server)
            .await;
    }
    let options = ServeOptions {
        exe: stand.exe.clone(),
        trust: prro::update::Trust::for_test(vec![public], v("0.0.1"), prro::update::BUILD_TARGET)
            .with_root(TrustRoot::rehearsal(vec![public, second_public])),
        start_lock_wait: Duration::from_secs(5),
    };
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let config = stand.config.clone();
    let serving = tokio::spawn(async move {
        prro::update::serve::serve_gateway(
            &config,
            async {
                let _ = stop_rx.await;
            },
            options,
        )
        .await
    });
    answers_until(stand.addr(), 200, &["GATEWAY_STARTING"]).await;
    // The control channel is up once its key is published.
    let key_file = prro::runtime::control::key_file_path(&stand.db);
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while !key_file.exists() {
        assert!(std::time::Instant::now() < deadline, "no control channel");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let checked = prro::runtime::control::call_update(&stand.db, UpdateRequest::Check)
        .await
        .unwrap();
    assert_eq!(checked.exit_code, 0, "{checked:?}");
    let rows = stand.inbox_rows().await;
    let installing = prro::runtime::control::call_update(&stand.db, UpdateRequest::Install)
        .await
        .unwrap();
    assert_eq!(installing.exit_code, 0, "{installing:?}");
    // From the request on: the real answer until the front switches, then the refusal — never
    // a refused connection, never a half-closed core.
    // The switch comes at once — BEFORE the core's stop, not after it: a refusal put in force
    // only once the core has stopped would leave the real router answering for the whole
    // shutdown grace (the core's stop waits for a refusal or the listeners' end).
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let refused = loop {
        let a = http(stand.addr(), "GET", &format!("/v1/status/{FN}"), "")
            .await
            .expect("the listener stays bound");
        if a.status != 200 {
            break a;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the front did not switch to the refusal at once"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    assert_eq!(refused.status, 503, "{refused:?}");
    assert_eq!(
        refused.body["error_code"], "GATEWAY_UPDATING",
        "{refused:?}"
    );
    assert_refuses_every_route(stand.addr(), "GATEWAY_UPDATING", "30").await;
    assert_refuses_every_route(stand.addr_unknown(), "GATEWAY_UPDATING", "30").await;
    assert_eq!(
        stand.inbox_rows().await,
        rows,
        "nothing refused was recorded"
    );
    // The pre-flight is killed at its timeout; nothing was swapped; the same process serves.
    let again = answers_until(stand.addr(), 200, &["GATEWAY_UPDATING", "GATEWAY_STARTING"]).await;
    assert_eq!(again.body["fiscal_number"], FN, "{again:?}");
    let state = prro::update::state::load(&prro::update::state::state_file_for(&stand.exe))
        .unwrap()
        .unwrap();
    assert_eq!(state.phase, prro::update::state::Phase::NotInstalled);
    assert_eq!(std::fs::read(&stand.exe).unwrap(), b"#!/bin/sh\nexit 0\n");
    assert!(!serving.is_finished(), "the same process serves again");
    stop_tx.send(()).unwrap();
    let ended = tokio::time::timeout(Duration::from_secs(60), serving)
        .await
        .expect("stops")
        .unwrap();
    assert_eq!(ended, Ok(AfterServe::Stopped));
}
