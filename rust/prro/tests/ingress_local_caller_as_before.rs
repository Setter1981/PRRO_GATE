//! A calling program of this computer, on a register nobody set anything up for, is answered byte
//! for byte as it was before the gateway began to ask who calls (migration 061): the answers of all
//! four routes over a real socket, head and body, are those of `fixtures/ingress_local_caller.txt`.
//! That file was written by this very test on the gateway before the change (commit `daba08077`).
//!
//! Written there as `*`: the date, and in the bodies the ids, the times and what follows from them.

mod admin_ui_common;
mod common;
mod console_stand;

use std::net::SocketAddr;
use std::sync::Arc;

use console_stand::*;
use prro::db::models::enums::Protocol;
use prro::db::models::ids::DriverId;
use prro::runtime::ingress::server::{serve, IngressState};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const SHIFT_OPEN: &str = r#"{"schema_version":"1.0","fiscal_number":"4000000055","command_type":"SHIFT_OPEN","idempotency_key":"till1-000001","cashier_id":"1111111111","payload":{"direction":"SALE","totals":{"sale_kopecks":0,"return_kopecks":0}}}"#;

/// `(request line, headers, body)`; every request goes over its own connection.
const REQUESTS: [(&str, &str, &str); 14] = [
    ("GET /v1/status/4000000055", "Host: 127.0.0.1:18080\r\n", ""),
    ("GET /v1/status/4000000056", "Host: localhost:18080\r\n", ""),
    ("GET /v1/status/4000000055", "", ""),
    (
        "POST /v1/ingress/webcheck",
        "Host: 127.0.0.1:18080\r\nContent-Type: application/json\r\n",
        SHIFT_OPEN,
    ),
    // The same request again, by programs that send no type, another one, and a key nobody asks for.
    (
        "POST /v1/ingress/webcheck",
        "Host: 127.0.0.1:18080\r\n",
        SHIFT_OPEN,
    ),
    (
        "POST /v1/ingress/webcheck",
        "Host: 127.0.0.1:18080\r\nContent-Type: text/json; charset=utf-8\r\n\
         Authorization: Bearer nobody-asks\r\n",
        SHIFT_OPEN,
    ),
    (
        "GET /v1/request/4000000055?key=till1-000001",
        "Host: 127.0.0.1:18080\r\n",
        "",
    ),
    (
        "GET /v1/request/4000000055?key=till1-000002",
        "Host: 127.0.0.1:18080\r\n",
        "",
    ),
    (
        "GET /v1/print/4000000055",
        "Host: 127.0.0.1:18080\r\n",
        "",
    ),
    (
        "POST /v1/ingress/another",
        "Host: 127.0.0.1:18080\r\nContent-Type: application/json\r\n",
        SHIFT_OPEN,
    ),
    (
        "POST /v1/ingress/webcheck",
        "Host: 127.0.0.1:18080\r\nContent-Type: application/json\r\n",
        "{not json",
    ),
    (
        "GET /v1/ingress/webcheck",
        "Host: 127.0.0.1:18080\r\n",
        "",
    ),
    (
        "OPTIONS /v1/ingress/webcheck",
        "Host: 127.0.0.1:18080\r\n",
        "",
    ),
    ("GET /v1/another", "Host: 127.0.0.1:18080\r\n", ""),
];

/// The body's fields that differ from run to run.
const VOLATILE: [&str; 9] = [
    "request_id",
    "document_id",
    "current_shift_id",
    "shift_id",
    "fiscal_ts",
    "issued_at",
    "opened_at",
    "server_time",
    "doc_hash",
];

/// `text` with the value of every text field `name` written as `*`.
fn masked(mut text: String, name: &str) -> String {
    let field = format!("\"{name}\":\"");
    let mut from = 0;
    while let Some(at) = text[from..].find(&field) {
        let value = from + at + field.len();
        let end = value + text[value..].find('"').expect("a closed text");
        text.replace_range(value..end, "*");
        from = value;
    }
    text
}

async fn answer(addr: SocketAddr, line: &str, headers: &str, body: &str) -> String {
    let mut s = tokio::net::TcpStream::connect(addr).await.expect("served");
    let length = match body {
        "" => String::new(),
        body => format!("Content-Length: {}\r\n", body.len()),
    };
    let request = format!("{line} HTTP/1.1\r\n{headers}{length}Connection: close\r\n\r\n{body}");
    s.write_all(request.as_bytes()).await.unwrap();
    let mut out = Vec::new();
    s.read_to_end(&mut out).await.expect("an answer");
    let text = String::from_utf8(out).expect("UTF-8");
    let (head, body) = text.split_once("\r\n\r\n").expect("an HTTP answer");
    let head: Vec<&str> = head
        .split("\r\n")
        .map(|l| {
            if l.to_ascii_lowercase().starts_with("date: ") {
                "date: *"
            } else {
                l
            }
        })
        .collect();
    let body = VOLATILE.iter().fold(body.to_string(), |b, f| masked(b, f));
    format!("{}\n\n{body}\n", head.join("\n"))
}

#[tokio::test]
async fn a_program_of_this_computer_is_answered_byte_for_byte_as_before() {
    let s = stand_with(false).await;
    let state = IngressState {
        main_pool: s.app.db().clone(),
        secure_pool: s.app.db_secure().clone(),
        listener_fn: FN.to_string(),
        driver_id: DriverId::new(DRIVER).unwrap(),
        protocol: Protocol::Rest,
        write_path: Arc::clone(&s.write_path),
        key_valid_to: None,
        registry: None,
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let server = tokio::spawn(serve(listener, state, stopped));

    let mut real = String::new();
    for (line, headers, body) in REQUESTS {
        real.push_str(&format!("== {line}\n"));
        real.push_str(&answer(addr, line, headers, body).await);
    }
    stop.send(true).unwrap();
    server.await.unwrap().expect("a clean stop");
    assert_eq!(s.dps.sent(), 1, "one shift opened, once");

    let recorded = include_str!("fixtures/ingress_local_caller.txt");
    if real != recorded {
        let now = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("ingress_local_caller.txt");
        std::fs::write(&now, &real).unwrap();
        panic!("the answers are not the recorded ones; now: {}", now.display());
    }
}
