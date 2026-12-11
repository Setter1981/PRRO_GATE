//! Pilot stand — the gateway must BOOT when DPS is unreachable.
//!
//! Found by running the real binary (2026-12-05): with `[supervisor] enabled = true`,
//! `prro serve` dialled DPS eagerly and exited on a connect failure. A register rebooted
//! during a network outage therefore never came up — not even to sell offline, which is the
//! one mode that needs no DPS at all.
//!
//! The contract pinned here:
//!   * an UNREACHABLE endpoint does not stop the boot — the supervisor runs until shutdown,
//!     over a channel that dials on demand, and leaves a durable audit row;
//!   * a MALFORMED endpoint still fails the boot (a config error is not an outage);
//!   * the on-demand channel reports `DpsError::Transport` while the peer is down and DOES
//!     dial once a peer is listening — no restart needed.

use std::net::SocketAddr;
use std::path::Path;
use std::time::Duration;

use prro::config::AppConfig;
use prro::runtime::supervisor;
use prro::transports::dps::channel::DpsChannel;
use prro::transports::dps::dto::CheckSignBlob;
use prro::transports::dps::error::DpsError;
use prro::transports::dps::grpc::GrpcDpsChannel;
use prro::App;
use sqlx::Row;

const UNREACHABLE_AT_BOOT: &str = "SUPERVISOR_DPS_UNREACHABLE_AT_BOOT";

/// A loopback address where nothing listens, for the rest of this test process.
///
/// The former helper bound a listener and dropped it, leaving the port free: under load another
/// process could take it and start listening, so the "unreachable" tax service answered and the
/// boot did not record the outage (a CI flake, 2026-12-10). The port is now held by a socket that
/// is bound (no `SO_REUSEADDR`, so no one else can bind it) and never listens: a connect to it is
/// refused for the whole test.
async fn closed_loopback_port() -> SocketAddr {
    let socket = tokio::net::TcpSocket::new_v4().expect("socket");
    socket
        .bind("127.0.0.1:0".parse().expect("addr"))
        .expect("bind ephemeral port");
    let addr = socket.local_addr().expect("local_addr");
    // Held, never listening, until the test process exits.
    std::mem::forget(socket);
    addr
}

fn slashes(p: &Path) -> String {
    // TOML basic strings treat `\` as an escape — normalise for the windows-msvc leg.
    p.display().to_string().replace('\\', "/")
}

fn cfg_toml(dir: &Path, endpoint: &str) -> String {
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

[supervisor]
enabled = true

[supervisor.dps]
endpoint = "{endpoint}"
request_timeout_seconds = 2
"#,
        db = slashes(&dir.join("main.db")),
        secure = slashes(&dir.join("secure.db")),
    )
}

async fn audit_rows(db: &Path, event_type: &str) -> i64 {
    let pool = prro::db::open_pool(db).await.expect("reopen main db");
    let n: i64 = sqlx::query("SELECT COUNT(*) AS n FROM audit_log WHERE event_type = ?")
        .bind(event_type)
        .fetch_one(&pool)
        .await
        .expect("count audit rows")
        .get("n");
    pool.close().await;
    n
}

/// The supervisor comes up with DPS down, runs until the shutdown future resolves, returns
/// `Ok`, and records the outage durably.
#[tokio::test]
async fn supervisor_boots_and_runs_when_dps_is_unreachable() {
    let dir = tempfile::tempdir().expect("tempdir");
    let dead = closed_loopback_port().await;
    let cfg =
        AppConfig::from_toml(&cfg_toml(dir.path(), &format!("http://{dead}"))).expect("parse cfg");
    let app = App::boot(cfg).await.expect("boot");

    let started = std::time::Instant::now();
    let shutdown = async {
        tokio::time::sleep(Duration::from_millis(400)).await;
    };
    let res = tokio::time::timeout(Duration::from_secs(20), supervisor::run(app, shutdown))
        .await
        .expect("supervisor must not hang");

    assert!(
        res.is_ok(),
        "an unreachable DPS must not stop the boot: {res:?}"
    );
    assert!(
        started.elapsed() >= Duration::from_millis(400),
        "the supervisor must RUN until shutdown, not return early: {:?}",
        started.elapsed()
    );
    assert_eq!(
        audit_rows(&dir.path().join("main.db"), UNREACHABLE_AT_BOOT).await,
        1,
        "exactly one durable audit row records that the boot proceeded without DPS"
    );
}

/// A reachable DPS at boot leaves NO outage audit row (the row is not written on the
/// ordinary path).
#[tokio::test]
async fn supervisor_writes_no_outage_row_when_dps_accepts_the_connection() {
    let dir = tempfile::tempdir().expect("tempdir");
    // A bare TCP listener is enough for tonic's eager connect over plaintext `http`: the
    // connect resolves on the TCP handshake.
    let peer = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind peer");
    let addr = peer.local_addr().expect("local_addr");
    let accept = tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((s, _)) = peer.accept().await {
            held.push(s);
        }
    });
    let cfg =
        AppConfig::from_toml(&cfg_toml(dir.path(), &format!("http://{addr}"))).expect("parse cfg");
    let app = App::boot(cfg).await.expect("boot");
    let shutdown = async {
        tokio::time::sleep(Duration::from_millis(300)).await;
    };
    let res = tokio::time::timeout(Duration::from_secs(20), supervisor::run(app, shutdown))
        .await
        .expect("supervisor must not hang");
    accept.abort();

    assert!(res.is_ok(), "boot with a reachable peer: {res:?}");
    assert_eq!(
        audit_rows(&dir.path().join("main.db"), UNREACHABLE_AT_BOOT).await,
        0,
        "no outage row when the eager connect succeeded"
    );
}

/// A malformed endpoint is a CONFIG error and still fails the boot — the outage fallback
/// must not swallow it.
#[tokio::test]
async fn supervisor_still_fails_boot_on_a_malformed_endpoint() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cfg = AppConfig::from_toml(&cfg_toml(dir.path(), "not a uri")).expect("parse cfg");
    let app = App::boot(cfg).await.expect("boot");
    let shutdown = async {
        tokio::time::sleep(Duration::from_millis(300)).await;
    };
    let res = tokio::time::timeout(Duration::from_secs(20), supervisor::run(app, shutdown))
        .await
        .expect("supervisor must not hang");

    let err = res.expect_err("a malformed endpoint must fail the boot");
    assert!(
        format!("{err:#}").contains("invalid endpoint URI"),
        "the failure names the config error: {err:#}"
    );
    assert_eq!(
        audit_rows(&dir.path().join("main.db"), UNREACHABLE_AT_BOOT).await,
        0,
        "a config error is not recorded as an outage"
    );
}

/// The on-demand channel: construction succeeds with nothing listening, a call reports a
/// typed transport failure, and once a peer listens the SAME channel dials it.
#[tokio::test]
async fn lazy_channel_fails_typed_while_down_and_dials_once_a_peer_listens() {
    // This test listens on the port itself later. A port released at once could be taken by
    // another test in between (the "down" call would then reach it, or the bind below fail), so
    // it is reserved: a socket bound with `SO_REUSEADDR`, never listening, held until the test
    // process exits — the kernel hands the port to no other port-0 bind, while the peer's own
    // `SO_REUSEADDR` bind and `listen` below still succeed on it.
    let addr = {
        let socket = tokio::net::TcpSocket::new_v4().expect("socket");
        socket.set_reuseaddr(true).expect("SO_REUSEADDR");
        socket
            .bind("127.0.0.1:0".parse().expect("addr"))
            .expect("bind ephemeral port");
        let addr = socket.local_addr().expect("local_addr");
        std::mem::forget(socket);
        addr
    };
    let channel = GrpcDpsChannel::connect_lazy(&format!("http://{addr}"), Duration::from_secs(2))
        .expect("a lazy channel needs no reachable peer");

    let down = channel.last_chk(&CheckSignBlob(b"fn-sign".to_vec())).await;
    assert!(
        matches!(down, Err(DpsError::Transport(_))),
        "an unreachable peer is a typed transport failure: {down:?}"
    );

    let peer = {
        let socket = tokio::net::TcpSocket::new_v4().expect("socket");
        socket.set_reuseaddr(true).expect("SO_REUSEADDR");
        socket.bind(addr).expect("bind the reserved port");
        socket.listen(64).expect("listen")
    };
    let accepted = tokio::spawn(async move { peer.accept().await.map(|_| ()) });
    // The reply is irrelevant (the peer speaks no HTTP/2); what matters is that the channel
    // DIALLED — without a restart and without being rebuilt.
    let _ = channel.last_chk(&CheckSignBlob(b"fn-sign".to_vec())).await;
    let dialled = tokio::time::timeout(Duration::from_secs(5), accepted)
        .await
        .expect("the channel must dial the peer on the next call")
        .expect("accept task");
    assert!(dialled.is_ok(), "peer accept failed: {dialled:?}");
}

/// The lazy constructor validates the endpoint exactly like the eager one.
#[tokio::test]
async fn lazy_channel_rejects_a_malformed_endpoint() {
    let err = GrpcDpsChannel::connect_lazy("not a uri", Duration::from_secs(2))
        .expect_err("a malformed endpoint is refused at construction");
    assert!(
        matches!(&err, DpsError::Transport(m) if m.contains("invalid endpoint URI")),
        "typed, and names the cause: {err:#?}"
    );
}

/// The committed example config (`rust/prro/etc/prro.example.toml`) parses against the live
/// schema and describes a gateway that actually serves: supervisor on, a DPS endpoint, one
/// loopback REST listener. Before, the sample held only the M1 minimum — a binary that idles.
#[test]
fn committed_example_config_parses_and_describes_a_serving_gateway() {
    let cfg = AppConfig::from_toml(include_str!("../etc/prro.example.toml"))
        .expect("etc/prro.example.toml must parse");
    assert!(cfg.supervisor.enabled, "the example enables the supervisor");
    assert_eq!(
        cfg.supervisor
            .require_dps_endpoint()
            .expect("endpoint present"),
        Some("https://dps.example.invalid:9443".to_string())
    );
    assert_eq!(cfg.listeners.len(), 1);
    assert_eq!(cfg.listeners[0].fiscal_number, "4000000001");
    assert_eq!(cfg.listeners[0].listen_addr, "127.0.0.1");
    prro::config::validate_rs2_loopback_binds(&cfg.listeners).expect("loopback bind");
}
