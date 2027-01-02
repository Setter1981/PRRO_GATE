//! Pilot stand — the gateway boots when a listener's fiscal number is not registered yet.
//!
//! Operator ruling 2026-12-05: the service starts first, the register is added afterwards
//! (`prro admin add-fn`, `prro admin add-operator`). Before it, a `[[listeners]]` entry for
//! an FN absent from `fiscal_number_config` failed the whole boot.
//!
//! What must stay true — the property the old "refuse to boot" rule protected: nothing a
//! client sends to an unregistered FN reaches the inbox or the ledger. The not-provisioned
//! listener holds no pools and no write path, and answers `503 FN_NOT_PROVISIONED`.

use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::body::{to_bytes, Body};
use axum::http::{Request, StatusCode};
use prro::config::AppConfig;
use prro::db::repositories::payment_methods;
use prro::runtime::bindings::BindingsRegistry;
use prro::runtime::ingress::server::{unprovisioned_router, FN_NOT_PROVISIONED};
use prro::runtime::key_loader::JksOperatorKeyLoader;
use prro::runtime::supervisor;
use prro::transports::dps::channel::DpsChannel;
use prro::transports::dps::grpc::GrpcDpsChannel;
use prro::App;
use sqlx::Row;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tower::ServiceExt;

const FN: &str = "4000000001";

fn slashes(p: &Path) -> String {
    p.display().to_string().replace('\\', "/")
}

fn cfg_toml(dir: &Path, port: u16) -> String {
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
port = {port}
driver_id = "drv-rest"
fn = "{FN}"
listen_addr = "127.0.0.1"
"#,
        db = slashes(&dir.join("main.db")),
        secure = slashes(&dir.join("secure.db")),
    )
}

/// A loopback port reserved for the rest of this test process.
///
/// The supervisor binds the ingress port itself, from the config, after this returns. Picking a
/// port with a listener and dropping it left a window in which another test could take it (the
/// boot then fails `RS-2 ingress bind …: Address already in use`). The reservation is a socket
/// bound with `SO_REUSEADDR` and never listening: the kernel hands the port to no other port-0
/// bind, while the supervisor's own bind (also `SO_REUSEADDR`) and `listen` still succeed on it.
async fn free_loopback_port() -> u16 {
    let socket = tokio::net::TcpSocket::new_v4().expect("socket");
    socket.set_reuseaddr(true).expect("SO_REUSEADDR");
    socket
        .bind("127.0.0.1:0".parse().expect("addr"))
        .expect("bind ephemeral port");
    let port = socket.local_addr().expect("local_addr").port();
    // Held, not listening, until the test process exits.
    std::mem::forget(socket);
    port
}

async fn count(db: &Path, sql: &str) -> i64 {
    let pool = prro::db::open_pool(db).await.expect("reopen main db");
    let n = sqlx::query(sql)
        .fetch_one(&pool)
        .await
        .expect("count")
        .get::<i64, _>(0);
    pool.close().await;
    n
}

/// One raw HTTP/1.1 exchange; returns the whole response text.
async fn http(addr: SocketAddr, method: &str, path: &str, body: &str) -> String {
    let mut s = None;
    for _ in 0..100 {
        match tokio::net::TcpStream::connect(addr).await {
            Ok(c) => {
                s = Some(c);
                break;
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
        }
    }
    let mut s = s.expect("the listener must accept connections");
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    s.write_all(req.as_bytes()).await.expect("write request");
    let mut out = Vec::new();
    s.read_to_end(&mut out).await.expect("read response");
    String::from_utf8_lossy(&out).into_owned()
}

/// Every route and method of the not-provisioned router is the same typed 503, and the
/// message tells the operator what to run.
#[tokio::test]
async fn unprovisioned_router_answers_503_on_every_route() {
    for (method, path) in [
        ("POST", "/v1/ingress/webcheck"),
        ("GET", "/v1/status/4000000001"),
        ("GET", "/"),
        ("DELETE", "/anything/else"),
    ] {
        let res = unprovisioned_router(FN.to_string())
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .body(Body::from("{}"))
                    .expect("request"),
            )
            .await
            .expect("router is infallible");
        assert_eq!(
            res.status(),
            StatusCode::SERVICE_UNAVAILABLE,
            "{method} {path}"
        );
        let body = to_bytes(res.into_body(), 64 * 1024).await.expect("body");
        let json: serde_json::Value = serde_json::from_slice(&body).expect("canonical error json");
        assert_eq!(json["ok"], false, "{method} {path}");
        assert_eq!(json["error_code"], FN_NOT_PROVISIONED, "{method} {path}");
        let msg = json["error_message"].as_str().expect("message");
        assert_eq!(
            msg,
            "fiscal number 4000000001 is not registered on this gateway — run `prro admin \
             add-fn` and `prro admin add-operator`: the running service then picks it up by \
             itself; if it does not, restart the service",
            "the message names the FN and the commands to run, verbatim"
        );
    }
}

/// The retired `rs1_supervisor_boot::rest_listener_unknown_fn_fails_boot`, same setup: the
/// secure DB HAS a valid cash slot for the FN, the main `fiscal_number_config` does NOT
/// have the FN. The supervisor now boots; the listener answers 503; and a POST — the thing
/// the old rule existed to stop — writes nothing.
#[tokio::test]
async fn unregistered_fn_listener_boots_not_provisioned_and_reaches_no_ledger() {
    let dir = tempfile::tempdir().expect("tempdir");
    let port = free_loopback_port().await;
    let cfg = AppConfig::from_toml(&cfg_toml(dir.path(), port)).expect("parse cfg");
    let app = App::boot(cfg).await.expect("boot");
    payment_methods::insert(
        app.db_secure(),
        &payment_methods::NewPaymentMethod {
            fn_id: FN.to_string(),
            pay_index: 1,
            name: "Готівка".to_string(),
            iscash: true,
        },
    )
    .await
    .expect("seed a stray D1 cash slot for the unregistered FN");

    let dps: Arc<dyn DpsChannel> = Arc::new(
        GrpcDpsChannel::connect_lazy("http://127.0.0.1:1", Duration::from_secs(2))
            .expect("lazy channel"),
    );
    let registry = Arc::new(
        BindingsRegistry::build_from_db(app.db_secure(), app.db(), dps, &JksOperatorKeyLoader)
            .await
            .expect("registry"),
    );

    // The supervisor future is not `Send`, so it runs beside the client on this task.
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let server = supervisor::run_with_registry(app, registry, async {
        let _ = stop_rx.await;
    });
    let addr: SocketAddr = format!("127.0.0.1:{port}").parse().expect("addr");
    let client = async {
        let post = http(
            addr,
            "POST",
            "/v1/ingress/webcheck",
            r#"{"fiscal_number":"4000000001","command":"SELL"}"#,
        )
        .await;
        let status = http(addr, "GET", "/v1/status/4000000001", "").await;
        stop_tx.send(()).expect("signal shutdown");
        (post, status)
    };
    let (res, (post, status)) = tokio::time::timeout(Duration::from_secs(30), async {
        tokio::join!(server, client)
    })
    .await
    .expect("supervisor must not hang");

    assert!(
        post.starts_with("HTTP/1.1 503"),
        "a POST to an unregistered FN is refused: {post}"
    );
    assert!(post.contains(FN_NOT_PROVISIONED), "typed refusal: {post}");
    assert!(
        status.starts_with("HTTP/1.1 503") && status.contains(FN_NOT_PROVISIONED),
        "the status route says the same: {status}"
    );
    assert!(res.is_ok(), "boots, serves and shuts down cleanly: {res:?}");

    let db = dir.path().join("main.db");
    assert_eq!(
        count(&db, "SELECT COUNT(*) FROM ingress_inbox").await,
        0,
        "nothing reached the inbox"
    );
    assert_eq!(
        count(&db, "SELECT COUNT(*) FROM fiscal_documents").await,
        0,
        "nothing reached the ledger"
    );
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM audit_log \
             WHERE event_type = 'INGRESS_LISTENER_FN_NOT_PROVISIONED' AND entity_id = '4000000001'"
        )
        .await,
        1,
        "the boot recorded the not-provisioned listener exactly once"
    );
}
