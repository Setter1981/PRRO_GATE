//! What the tests of "who may call a register's listener" share: a raw HTTP client that says what it
//! is told to and nothing more, a second register, and a look at whether anything was minted.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use prro::app::App;
use prro::db::models::enums::Protocol;
use prro::db::models::ids::DriverId;
use prro::runtime::ingress::server::IngressState;
use serde_json::Value;
use sqlx::SqlitePool;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::console_stand::{Stand, DRIVER};

pub const OTHER_FN: &str = "4000000056";
pub const JSON: (&str, &str) = ("Content-Type", "application/json");

pub struct Answer {
    pub status: u16,
    pub head: String,
    /// `Null` — no JSON.
    pub body: Value,
}

impl Answer {
    pub fn code(&self) -> &str {
        self.body["error_code"].as_str().unwrap_or("")
    }

    /// The values of the header `name`, in the order they came.
    pub fn headers(&self, name: &str) -> Vec<&str> {
        self.head
            .lines()
            .filter_map(|l| l.split_once(": "))
            .filter(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v)
            .collect()
    }

    /// Refused: the status, the code, the usual error body.
    #[track_caller]
    pub fn refused(&self, status: u16, code: &str) {
        assert_eq!((self.status, self.code()), (status, code), "{}", self.body);
        assert_eq!(self.body["ok"], false);
        assert_eq!(self.body["schema_version"], "1.0");
        assert_eq!(
            prro::runtime::ingress::handler::http_status_for_error_code(code),
            status,
            "{code}: the table of statuses says the same"
        );
    }
}

/// One request over its own connection. `Host` is `addr`, unless `headers` say another one.
pub async fn ask(
    addr: SocketAddr,
    line: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> std::io::Result<Answer> {
    ask_over(
        tokio::net::TcpStream::connect(addr).await?,
        line,
        headers,
        body,
    )
    .await
}

pub async fn ask_over(
    s: tokio::net::TcpStream,
    line: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> std::io::Result<Answer> {
    let host = s.peer_addr()?.to_string();
    ask_on(s, &host, line, headers, body).await
}

/// One request over any open channel; `host` — the `Host`, unless `headers` say another one.
pub async fn ask_on(
    mut s: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    host: &str,
    line: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> std::io::Result<Answer> {
    let mut request = format!("{line} HTTP/1.1\r\n");
    if !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("host")) {
        request.push_str(&format!("Host: {host}\r\n"));
    }
    for (name, value) in headers {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    request.push_str(&format!(
        "Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    ));
    s.write_all(request.as_bytes()).await?;
    let mut out = Vec::new();
    s.read_to_end(&mut out).await?;
    Ok(read(&out))
}

pub fn read(out: &[u8]) -> Answer {
    let text = String::from_utf8_lossy(out);
    let (head, body) = text.split_once("\r\n\r\n").expect("an HTTP answer");
    Answer {
        status: head.split(' ').nth(1).unwrap().parse().unwrap(),
        head: head.to_string(),
        body: serde_json::from_str(body).unwrap_or(Value::Null),
    }
}

/// A complete request of `fiscal_number` for its cashier.
pub fn shift_open(fiscal_number: &str, key: &str, cashier: &str) -> String {
    format!(
        r#"{{"schema_version":"1.0","fiscal_number":"{fiscal_number}","command_type":"SHIFT_OPEN",
            "idempotency_key":"{key}","cashier_id":"{cashier}",
            "payload":{{"direction":"SALE","totals":{{"sale_kopecks":0,"return_kopecks":0}}}}}}"#
    )
}

/// The state a listener of `fiscal_number` serves with.
pub fn state(s: &Stand, fiscal_number: &str) -> IngressState {
    IngressState {
        main_pool: s.app.db().clone(),
        secure_pool: s.app.db_secure().clone(),
        listener_fn: fiscal_number.to_string(),
        driver_id: DriverId::new(DRIVER).unwrap(),
        protocol: Protocol::Rest,
        write_path: Arc::clone(&s.write_path),
        key_valid_to: None,
        registry: None,
    }
}

/// One more register in the ledger.
pub async fn add_register(app: &App, fiscal_number: &str) {
    sqlx::query(
        "INSERT INTO fiscal_number_config(fiscal_number, tax_number, fiscal_mode) \
         VALUES (?, '12345678', 'test')",
    )
    .bind(fiscal_number)
    .execute(app.db())
    .await
    .unwrap();
}

/// Everything a request may mint, over all registers: requests, documents, the numbers given.
pub async fn minted(main: &SqlitePool) -> (i64, i64, i64) {
    sqlx::query_as(
        "SELECT (SELECT COUNT(*) FROM ingress_inbox), (SELECT COUNT(*) FROM fiscal_documents), \
         (SELECT COALESCE(SUM(next_lnd), 0) FROM node_state)",
    )
    .fetch_one(main)
    .await
    .unwrap()
}

/// The payloads of a register's audit rows of one kind, in order.
pub async fn audited(main: &SqlitePool, fiscal_number: &str, event: &str) -> Vec<Value> {
    let rows: Vec<String> = sqlx::query_scalar(
        "SELECT event_payload_json FROM audit_log WHERE entity_id = ? AND event_type = ? \
         ORDER BY audit_id",
    )
    .bind(fiscal_number)
    .bind(event)
    .fetch_all(main)
    .await
    .unwrap();
    rows.iter()
        .map(|p| serde_json::from_str(p).expect("a JSON payload"))
        .collect()
}

/// An address of this computer that is not 127.0.0.1. The one of its network, when it has one (the
/// system names it for a destination; nothing is sent); else 127.0.0.2, which a listener bound to
/// 127.0.0.1 does not answer at either.
pub fn another_address() -> IpAddr {
    let of_the_network = || -> std::io::Result<IpAddr> {
        let socket = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
        socket.connect((Ipv4Addr::new(192, 0, 2, 1), 9))?;
        Ok(socket.local_addr()?.ip())
    };
    let address = of_the_network()
        .ok()
        .filter(|ip| !ip.is_loopback() && !ip.is_unspecified())
        .unwrap_or(Ipv4Addr::new(127, 0, 0, 2).into());
    eprintln!("another address of this computer: {address}");
    address
}

pub async fn until<F: FnMut() -> Fut, Fut: std::future::Future<Output = bool>>(
    what: &str,
    mut check: F,
) {
    let seen = async {
        while !check().await {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    if tokio::time::timeout(Duration::from_secs(30), seen)
        .await
        .is_err()
    {
        panic!("not within 30 s: {what}");
    }
}
