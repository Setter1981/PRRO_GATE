//! A client that closes its connection in the middle of its `POST`, over a REAL socket served as
//! production serves its listeners (`axum::serve` with graceful shutdown): the handler's future
//! is dropped wherever it stands — also inside the transaction that records the request — and the
//! gateway must go on writing, for every register (bd `PRRO_GATE-lkqx`).

mod admin_ui_common;
mod common;
mod console_stand;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;
use console_stand::*;
use prro::db::models::enums::{FiscalMode, Protocol};
use prro::db::models::ids::DriverId;
use prro::db::repositories::{fiscal_number_config as fn_cfg, operators as ops_repo};
use prro::db::tx::with_immediate;
use prro::runtime::bindings::BindingsRegistry;
use prro::runtime::coding::Coding;
use prro::runtime::ingress::inline_binding::production_write_path;
use prro::runtime::ingress::seam::WritePathEntry;
use prro::runtime::ingress::server::{router, serve_front, IngressState};
use prro::transports::dps::channel::DpsChannel;
use serde_json::{json, Value};
use sqlx::sqlite::SqliteConnectOptions;
use sqlx::{ConnectOptions, SqliteConnection};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::watch;

/// Another register of the same gateway, and its cashier.
const OTHER_FN: &str = "4000000056";
const OTHER_CASHIER: &str = "4444444444";

fn ingress(s: &Stand, fiscal_number: &str, write_path: &Arc<dyn WritePathEntry>) -> Router {
    router(IngressState {
        main_pool: s.app.db().clone(),
        secure_pool: s.app.db_secure().clone(),
        listener_fn: fiscal_number.to_string(),
        driver_id: DriverId::new(DRIVER).unwrap(),
        protocol: Protocol::Rest,
        write_path: write_path.clone(),
        key_valid_to: None,
        registry: None,
    })
}

fn command(command_type: &str, key: &str, payload: Value) -> Value {
    json!({
        "schema_version": "1.0", "fiscal_number": FN, "command_type": command_type,
        "idempotency_key": key, "cashier_id": OPENER, "department": null,
        "return_check_number": null, "payload": payload,
    })
}

fn shift_open() -> Value {
    let totals = json!({"sale_kopecks": 0, "return_kopecks": 0});
    command(
        "SHIFT_OPEN",
        "open",
        json!({"direction": "SALE", "totals": totals}),
    )
}

fn sale(key: &str) -> Value {
    command(
        "SELL",
        key,
        json!({
            "direction": "SALE",
            "goods": [{"name": "Яблука", "quantity_milli": 1500, "price_kopecks": 4000,
                       "tax_group_1": 1, "tax_group_2": 0, "article_code": 303}],
            "payments": [{"type": "CASH", "amount_kopecks": 6000}],
            "totals": {"sale_kopecks": 6000, "return_kopecks": 0},
        }),
    )
}

/// `cmd` given to the other register by its cashier.
fn on_other(mut cmd: Value) -> Value {
    cmd["fiscal_number"] = json!(OTHER_FN);
    cmd["cashier_id"] = json!(OTHER_CASHIER);
    cmd
}

/// The complete bytes of a `POST` of `cmd`.
fn post_bytes(cmd: &Value) -> Vec<u8> {
    let body = cmd.to_string();
    format!(
        "POST /v1/ingress/webcheck HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

/// Send `cmd` and read the whole answer.
async fn exchange(addr: SocketAddr, cmd: &Value) -> String {
    let mut c = tokio::net::TcpStream::connect(addr).await.unwrap();
    c.write_all(&post_bytes(cmd)).await.unwrap();
    let mut answer = Vec::new();
    c.read_to_end(&mut answer).await.unwrap();
    String::from_utf8(answer).unwrap()
}

async fn serve(r: Router) -> (SocketAddr, watch::Sender<bool>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (stop, stopped) = watch::channel(false);
    tokio::spawn(serve_front(listener, r, stopped));
    (addr, stop)
}

/// The register `FN` served, its shift open.
async fn selling(s: &Stand) -> (SocketAddr, watch::Sender<bool>) {
    let (addr, stop) = serve(ingress(s, FN, &s.write_path)).await;
    let opened = exchange(addr, &shift_open()).await;
    assert!(opened.starts_with("HTTP/1.1 200"), "{opened}");
    (addr, stop)
}

async fn recorded(s: &Stand, key: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM ingress_inbox WHERE fiscal_number = ? AND idempotency_key = ?",
    )
    .bind(FN)
    .bind(key)
    .fetch_one(s.db())
    .await
    .unwrap()
}

/// Another program's connection to the main database.
async fn another_program(s: &Stand) -> SqliteConnection {
    SqliteConnectOptions::new()
        .filename(s.dir.path().join("main.db"))
        .connect()
        .await
        .unwrap()
}

/// A client sends a complete sale and leaves while the transaction that records it waits for
/// `other`, who holds the write lock meanwhile and lets it go afterwards.
async fn leave_during_the_insert(addr: SocketAddr, other: &mut SqliteConnection) {
    sqlx::query("BEGIN IMMEDIATE")
        .execute(&mut *other)
        .await
        .unwrap();
    let mut c = tokio::net::TcpStream::connect(addr).await.unwrap();
    c.write_all(&post_bytes(&sale("left"))).await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    drop(c);
    tokio::time::sleep(Duration::from_millis(300)).await;
    sqlx::query("COMMIT").execute(&mut *other).await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
}

/// The client leaves while the gateway is recording the request (its transaction waits for
/// another writer): afterwards the gateway still writes, and so does another program.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn probe_a_client_that_leaves_during_the_insert_does_not_stop_the_writers() {
    let s = stand_with(false).await;
    let (addr, _stop) = selling(&s).await;
    let mut other = another_program(&s).await;
    leave_during_the_insert(addr, &mut other).await;

    assert_eq!(recorded(&s, "left").await, 0, "cancelled before its insert");
    let mut log = Vec::new();
    let mut failed = 0;
    for i in 0..4 {
        let at = Instant::now();
        let answer = exchange(addr, &sale(&format!("next-{i}"))).await;
        failed += usize::from(!answer.starts_with("HTTP/1.1 200"));
        log.push(format!("next-{i} after {:?}: {answer}", at.elapsed()));
    }
    let outside = sqlx::query("BEGIN IMMEDIATE").execute(&mut other).await;
    log.push(format!(
        "another connection's BEGIN IMMEDIATE: {outside:?}"
    ));
    assert_eq!(failed, 0, "{log:#?}");
    assert!(outside.is_ok(), "{log:#?}");
}

/// The registers share one main database: a client of one that hung up inside the insert does
/// not stop the sales of another.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_client_that_leaves_during_the_insert_does_not_stop_another_register() {
    let s = stand_with(false).await;
    fn_cfg::insert(
        s.db(),
        &fn_cfg::NewFnConfig {
            fiscal_number: OTHER_FN.into(),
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
    prro::runtime::bootstrap::bootstrap_fn_defaults(s.app.db_secure(), OTHER_FN)
        .await
        .unwrap();
    ops_repo::insert(
        s.app.db_secure(),
        &ops_repo::NewOperator {
            operator_id: OTHER_CASHIER.into(),
            fiscal_number: OTHER_FN.into(),
            name: "Інша Каса".into(),
            key_path: "/keys/other.jks".into(),
            key_pass_enc: Coding::encode(b"secret").unwrap(),
        },
    )
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO node_state (fiscal_number, mode, shift_state, current_shift_id, next_lnd, \
         backend_profile_id, transport_profile_id) VALUES (?, 'ONLINE', 'CLOSED', NULL, 1, 'b', 't')",
    )
    .bind(OTHER_FN)
    .execute(s.db())
    .await
    .unwrap();
    let registry = BindingsRegistry::build_from_db(
        s.app.db_secure(),
        s.db(),
        s.dps.clone() as Arc<dyn DpsChannel>,
        &FixtureLoader,
    )
    .await
    .unwrap();
    let both = production_write_path(s.app.clone(), Arc::new(registry));

    let (addr, _stop) = selling(&s).await;
    let (other_addr, _other_stop) = serve(ingress(&s, OTHER_FN, &both)).await;
    let opened = exchange(other_addr, &on_other(shift_open())).await;
    assert!(opened.starts_with("HTTP/1.1 200"), "{opened}");

    let mut other = another_program(&s).await;
    leave_during_the_insert(addr, &mut other).await;

    for i in 0..2 {
        let at = Instant::now();
        let answer = exchange(other_addr, &on_other(sale(&format!("other-{i}")))).await;
        assert!(
            answer.starts_with("HTTP/1.1 200"),
            "other-{i} after {:?}: {answer}",
            at.elapsed()
        );
    }
}

/// The same without the server: a write transaction whose future is dropped.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn probe_a_dropped_write_transaction_is_rolled_back() {
    let s = stand_with(false).await;
    let pool = s.db().clone();
    let dropped = tokio::time::timeout(
        Duration::from_millis(200),
        with_immediate(&pool, |_tx| {
            Box::pin(async move {
                std::future::pending::<()>().await;
                Ok(())
            })
        }),
    )
    .await;
    assert!(dropped.is_err());
    let mut log = Vec::new();
    let mut failed = 0;
    for _ in 0..3 {
        let at = Instant::now();
        let next = with_immediate(&pool, |_tx| Box::pin(async move { Ok(()) })).await;
        failed += usize::from(next.is_err());
        log.push(format!("after {:?}: {next:?}", at.elapsed()));
    }
    assert_eq!(failed, 0, "{log:#?}");
}

/// No contention at all: clients that leave at every moment of the first milliseconds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn probe_clients_that_leave_at_any_moment_do_not_stop_the_writers() {
    let s = stand_with(false).await;
    let (addr, _stop) = selling(&s).await;
    let mut kept = 0;
    for i in 0..300u64 {
        let key = format!("left-{i}");
        let mut c = tokio::net::TcpStream::connect(addr).await.unwrap();
        c.write_all(&post_bytes(&sale(&key))).await.unwrap();
        let until = Instant::now() + Duration::from_micros(i * 20);
        while Instant::now() < until {
            std::hint::spin_loop();
        }
        drop(c);
        tokio::time::sleep(Duration::from_millis(30)).await;
        kept += recorded(&s, &key).await;
        let at = Instant::now();
        let live = exchange(addr, &sale(&format!("live-{i}"))).await;
        assert!(
            live.starts_with("HTTP/1.1 200"),
            "after a client that left {} us after its last byte ({kept} of {} recorded): \
             the next sale took {:?}: {live}",
            i * 20,
            i + 1,
            at.elapsed()
        );
    }
    assert!((1..300).contains(&kept), "{kept} of 300 were recorded");
}
