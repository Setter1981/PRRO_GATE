//! Who may call a register's listener (`runtime::ingress::callers`), over real sockets: every
//! refusal by its code and status, with nothing minted; the caller's key; `Host`; the web pages and
//! their preflight; the types of a form; the audit row of a refused caller; the limits of a
//! connection (`runtime::ingress::accept`). What a program of this computer is answered with nothing
//! set up is `ingress_local_caller_as_before.rs`; the listener's address — `network_listener.rs`.

mod admin_ui_common;
#[allow(dead_code)]
mod caller_stand;
mod common;
mod console_stand;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::routing::get;
use axum::Router;
use caller_stand::*;
use console_stand::{stand_with, Stand, FN, OPENER};
use prro::admin_w4_z0::{
    add_caller_key_by, revoke_caller_key_by, set_caller_key_required_by, set_origins_by,
    CfgAdminError,
};
use prro::config::IngressCfg;
use prro::db::repositories::ingress_callers::MAX_LIVE_KEYS;
use prro::runtime::ingress::accept::{self, Limits};
use prro::runtime::ingress::callers::REFUSED_EVENT;
use prro::runtime::ingress::server::{router_accepting, serve};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const STATUS: &str = "GET /v1/status/4000000055";
const POST: &str = "POST /v1/ingress/webcheck";
/// Every route of a register's listener, and an address that is none.
const ROUTES: [&str; 5] = [
    POST,
    STATUS,
    "GET /v1/print/4000000055?doc=x",
    "GET /v1/request/4000000055?key=x",
    "GET /v1/nothing",
];
const SHOP: &str = "https://shop.example";

/// The register's listener on `bind`, for the life of the test.
async fn listening_on(s: &Stand, bind: &str) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind(bind).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let state = state(s, FN);
    tokio::spawn(async move {
        let _stop = stop;
        serve(listener, state, stopped).await.unwrap();
    });
    SocketAddr::from(([127, 0, 0, 1], port))
}

async fn listening(s: &Stand) -> SocketAddr {
    listening_on(s, "127.0.0.1:0").await
}

async fn key_of(s: &Stand, fiscal_number: &str, label: &str) -> (String, String) {
    let made = add_caller_key_by(s.db(), fiscal_number, label, None)
        .await
        .expect("a key");
    (made.key_id, format!("Bearer {}", made.key))
}

async fn keys_required(s: &Stand) {
    set_caller_key_required_by(s.db(), FN, true, None)
        .await
        .unwrap();
}

/// `ask` with a valid shift open as the body of a POST.
async fn call(addr: SocketAddr, line: &str, headers: &[(&str, &str)]) -> Answer {
    let post = line.starts_with("POST");
    let mut headers = headers.to_vec();
    if post
        && !headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("content-type"))
    {
        headers.push(JSON);
    }
    let body = if post {
        shift_open(FN, "till1-000001", OPENER)
    } else {
        String::new()
    };
    ask(addr, line, &headers, &body).await.expect("an answer")
}

// ─── the caller's key ───────────────────────────────────────────────────────

/// Asked for by the listener's setting, on every route, whoever calls: a key that is absent, wrong,
/// revoked or another register's lets nobody in, and nothing is minted. The live key does.
#[tokio::test]
async fn only_a_live_key_of_this_register_passes_and_a_refusal_mints_nothing() {
    let s = stand_with(false).await;
    add_register(&s.app, OTHER_FN).await;
    let addr = listening(&s).await;
    let (_, live) = key_of(&s, FN, "till").await;
    let (revoked_id, revoked) = key_of(&s, FN, "old till").await;
    revoke_caller_key_by(s.db(), FN, &revoked_id, None)
        .await
        .unwrap();
    let (_, of_another) = key_of(&s, OTHER_FN, "another shop").await;
    keys_required(&s).await;
    let before = minted(s.db()).await;

    let bare = live.strip_prefix("Bearer ").unwrap().to_string();
    let (cut, longer) = (live[..live.len() - 1].to_string(), format!("{live}0"));
    let basic = format!("Basic {bare}");
    let absent = [None, Some(bare.as_str()), Some(&basic), Some("Bearer ")];
    let wrong = [&revoked, &of_another, &cut, &longer];
    for line in ROUTES {
        for sent in absent {
            let headers: Vec<_> = sent.map(|v| ("Authorization", v)).into_iter().collect();
            let answer = call(addr, line, &headers).await;
            answer.refused(401, "CALLER_KEY_REQUIRED");
            assert_eq!(answer.headers("www-authenticate"), ["Bearer"], "{line}");
        }
        for sent in wrong {
            let answer = call(addr, line, &[("Authorization", sent)]).await;
            answer.refused(401, "CALLER_KEY_INVALID");
            assert_eq!(answer.headers("www-authenticate"), ["Bearer"], "{line}");
        }
    }
    // Two keys at once are no key, a good one among them or not.
    let two = [
        ("Authorization", live.as_str()),
        ("Authorization", &revoked),
    ];
    call(addr, POST, &two)
        .await
        .refused(401, "CALLER_KEY_INVALID");
    // The body is not looked at: what it says changes nothing.
    ask(addr, POST, &[JSON], "{not json")
        .await
        .unwrap()
        .refused(401, "CALLER_KEY_REQUIRED");
    assert_eq!(minted(s.db()).await, before, "nothing was minted");
    assert_eq!(s.dps.sent(), 0);

    let issued = call(addr, POST, &[("Authorization", &live)]).await;
    assert_eq!(issued.status, 200, "{}", issued.body);
    assert_eq!(s.dps.sent(), 1);
    // The scheme's name is written as anybody likes.
    let lower = live.replacen("Bearer", "bearer", 1);
    let status = call(addr, STATUS, &[("Authorization", &lower)]).await;
    assert_eq!(status.status, 200, "{}", status.body);
}

/// Several keys at a time, one per program: a new one works at once, a revoked one ends at the next
/// request, and the others do not notice.
#[tokio::test]
async fn keys_are_added_and_revoked_between_two_requests() {
    let s = stand_with(false).await;
    let addr = listening(&s).await;
    keys_required(&s).await;
    call(addr, STATUS, &[])
        .await
        .refused(401, "CALLER_KEY_REQUIRED");
    let mut keys = Vec::new();
    for n in 0..MAX_LIVE_KEYS {
        keys.push(key_of(&s, FN, &format!("till {n}")).await);
    }
    for (id, key) in &keys {
        let answer = call(addr, STATUS, &[("Authorization", key)]).await;
        assert_eq!(answer.status, 200, "{id}: {}", answer.body);
    }
    // The ninth is refused, and no key is lost by it.
    let ninth = add_caller_key_by(s.db(), FN, "one more", None).await;
    assert!(matches!(ninth, Err(CfgAdminError::TooManyCallerKeys(_, n)) if n == MAX_LIVE_KEYS));

    let (id, key) = keys.remove(2);
    revoke_caller_key_by(s.db(), FN, &id, None).await.unwrap();
    call(addr, STATUS, &[("Authorization", &key)])
        .await
        .refused(401, "CALLER_KEY_INVALID");
    // There is room again.
    keys.push(key_of(&s, FN, "one more").await);
    for (id, key) in &keys {
        let answer = call(addr, STATUS, &[("Authorization", key)]).await;
        assert_eq!(answer.status, 200, "{id}: {}", answer.body);
    }
}

/// A socket that answers on the network asks for a key whatever the settings say at this moment (the
/// network was turned off and the socket is not replaced yet) — a caller of this computer too: it is
/// the listener that asks, never the caller's address that answers.
#[tokio::test]
async fn a_socket_on_the_network_asks_everybody_for_a_key() {
    let s = stand_with(false).await;
    let addr = listening_on(&s, "0.0.0.0:0").await;
    call(addr, POST, &[])
        .await
        .refused(401, "CALLER_KEY_REQUIRED");
    let (_, key) = key_of(&s, FN, "till").await;
    let answer = call(addr, STATUS, &[("Authorization", &key)]).await;
    assert_eq!(answer.status, 200, "{}", answer.body);
}

/// The settings that say who may call cannot be read: nobody is served, and it is said to be the
/// gateway's trouble.
#[tokio::test]
async fn settings_that_cannot_be_read_let_nobody_in() {
    let s = stand_with(false).await;
    let addr = listening(&s).await;
    sqlx::query("DROP TABLE ingress_caller_settings")
        .execute(s.db())
        .await
        .unwrap();
    let before = minted(s.db()).await;
    call(addr, POST, &[]).await.refused(500, "INTERNAL");
    assert_eq!(minted(s.db()).await, before);
}

// ─── Host ───────────────────────────────────────────────────────────────────

/// A page whose own name leads to this computer is stopped by `Host`; where a key is asked for,
/// `Host` is not judged.
#[tokio::test]
async fn without_a_key_a_listener_is_called_by_this_computers_names_only() {
    let s = stand_with(false).await;
    let addr = listening(&s).await;
    let port = addr.port();
    let before = minted(s.db()).await;
    let foreign = [
        "shop.example".to_string(),
        format!("shop.example:{port}"),
        format!("192.0.2.7:{port}"),
        format!("0.0.0.0:{port}"),
        "127.0.0.1.shop.example".to_string(),
        "localhost.shop.example".to_string(),
    ];
    for host in &foreign {
        for line in ROUTES {
            call(addr, line, &[("Host", host)])
                .await
                .refused(403, "HOST_NOT_ALLOWED");
        }
    }
    assert_eq!(minted(s.db()).await, before, "nothing was minted");
    for host in [
        "127.0.0.1".to_string(),
        format!("127.0.0.1:{port}"),
        format!("LocalHost:{port}"),
        format!("[::1]:{port}"),
    ] {
        let answer = call(addr, STATUS, &[("Host", &host)]).await;
        assert_eq!(answer.status, 200, "{host}: {}", answer.body);
    }

    let (_, key) = key_of(&s, FN, "a layer in front").await;
    keys_required(&s).await;
    for host in &foreign {
        let answer = call(addr, STATUS, &[("Host", host), ("Authorization", &key)]).await;
        assert_eq!(answer.status, 200, "{host}: {}", answer.body);
        call(addr, STATUS, &[("Host", host)])
            .await
            .refused(401, "CALLER_KEY_REQUIRED");
    }
}

// ─── web pages ──────────────────────────────────────────────────────────────

fn no_cors(answer: &Answer) {
    let head = answer.head.to_ascii_lowercase();
    assert!(!head.contains("access-control-"), "{head}");
}

/// A page the register does not list is refused — with a key or without, on a POST and on a GET; a
/// listed one is served and may read the answer.
#[tokio::test]
async fn only_a_listed_page_may_call_and_read_the_answer() {
    let s = stand_with(false).await;
    let addr = listening(&s).await;
    let before = minted(s.db()).await;
    let cross_site = ("Sec-Fetch-Site", "cross-site");
    let foreign: [&[(&str, &str)]; 5] = [
        &[("Origin", SHOP)],
        &[("Origin", "null")],
        &[("Origin", "")],
        &[cross_site],
        &[("Origin", "http://127.0.0.1:18080")],
    ];
    for line in ROUTES {
        for headers in foreign {
            let answer = call(addr, line, headers).await;
            answer.refused(403, "ORIGIN_NOT_ALLOWED");
            no_cors(&answer);
        }
    }
    assert_eq!(minted(s.db()).await, before, "nothing was minted");
    // A browser's own request that comes from no other site.
    let typed = call(addr, STATUS, &[("Sec-Fetch-Site", "none")]).await;
    assert_eq!(typed.status, 200, "{}", typed.body);
    no_cors(&typed);

    let listed = [
        "HTTPS://Shop.Example:443".into(),
        "http://192.0.2.7:8080".into(),
    ];
    set_origins_by(s.db(), FN, &listed, None).await.unwrap();
    for origin in [SHOP, "http://192.0.2.7:8080"] {
        let answer = call(addr, STATUS, &[("Origin", origin), cross_site]).await;
        assert_eq!(answer.status, 200, "{}", answer.body);
        assert_eq!(answer.headers("access-control-allow-origin"), [origin]);
        assert_eq!(answer.headers("vary"), ["Origin"]);
        assert!(answer
            .headers("access-control-allow-credentials")
            .is_empty());
    }
    let issued = call(addr, POST, &[("Origin", SHOP), cross_site]).await;
    assert_eq!(issued.status, 200, "{}", issued.body);
    assert_eq!(issued.headers("access-control-allow-origin"), [SHOP]);
    // Not the listed ones: another scheme, port or name; and two origins at once are none.
    let others: [&[(&str, &str)]; 5] = [
        &[("Origin", "http://shop.example")],
        &[("Origin", "https://shop.example:8443")],
        &[("Origin", "https://till.shop.example")],
        &[("Origin", "http://192.0.2.7")],
        &[("Origin", SHOP), ("Origin", "https://other.example")],
    ];
    for headers in others {
        let answer = call(addr, STATUS, headers).await;
        answer.refused(403, "ORIGIN_NOT_ALLOWED");
        no_cors(&answer);
    }

    // Where a key is asked for a listed page needs it too, and reads why it was refused; a page that
    // is not listed is not helped by a key.
    let (_, key) = key_of(&s, FN, "the page").await;
    keys_required(&s).await;
    let refused = call(addr, STATUS, &[("Origin", SHOP)]).await;
    refused.refused(401, "CALLER_KEY_REQUIRED");
    assert_eq!(refused.headers("access-control-allow-origin"), [SHOP]);
    let with_key = [("Origin", SHOP), ("Authorization", key.as_str())];
    assert_eq!(call(addr, STATUS, &with_key).await.status, 200);
    let foreign = [
        ("Origin", "https://other.example"),
        ("Authorization", key.as_str()),
    ];
    call(addr, STATUS, &foreign)
        .await
        .refused(403, "ORIGIN_NOT_ALLOWED");
}

/// A browser asks before it sends JSON or a key: a listed page is told what it may send, without a
/// key; any other one is refused.
#[tokio::test]
async fn a_browsers_question_before_the_request_is_answered_for_a_listed_page() {
    let s = stand_with(false).await;
    let addr = listening(&s).await;
    set_origins_by(s.db(), FN, &[SHOP.to_string()], None)
        .await
        .unwrap();
    keys_required(&s).await;
    for (path, method) in [
        ("/v1/ingress/webcheck", "POST"),
        ("/v1/status/4000000055", "GET"),
        ("/v1/print/4000000055", "GET"),
        ("/v1/request/4000000055", "GET"),
    ] {
        let line = format!("OPTIONS {path}");
        let asked = |origin| {
            [
                ("Origin", origin),
                ("Access-Control-Request-Method", method),
                (
                    "Access-Control-Request-Headers",
                    "authorization,content-type",
                ),
            ]
        };
        let answer = call(addr, &line, &asked(SHOP)).await;
        assert_eq!(answer.status, 204, "{path}: {}", answer.head);
        for (name, value) in [
            ("access-control-allow-origin", SHOP),
            ("access-control-allow-methods", method),
            (
                "access-control-allow-headers",
                "authorization, content-type",
            ),
            ("vary", "Origin"),
        ] {
            assert_eq!(answer.headers(name), [value], "{path}");
        }
        assert!(answer
            .headers("access-control-allow-credentials")
            .is_empty());

        let foreign = call(addr, &line, &asked("https://other.example")).await;
        foreign.refused(403, "ORIGIN_NOT_ALLOWED");
        no_cors(&foreign);
    }
    // Not such a question: an OPTIONS of a program is a request like any other.
    call(addr, "OPTIONS /v1/ingress/webcheck", &[("Origin", SHOP)])
        .await
        .refused(401, "CALLER_KEY_REQUIRED");
}

/// What a form on any page can send without asking first is refused by its type, with a key and
/// without; every other type passes (`ingress_local_caller_as_before.rs`: none, `text/json`).
#[tokio::test]
async fn the_types_of_a_form_are_refused_on_a_post() {
    let s = stand_with(false).await;
    let addr = listening(&s).await;
    let before = minted(s.db()).await;
    let types = [
        "text/plain",
        "text/plain;charset=UTF-8",
        "Text/Plain ; charset=utf-8",
        "application/x-www-form-urlencoded",
        "multipart/form-data; boundary=x",
    ];
    for kind in types {
        call(addr, POST, &[("Content-Type", kind)])
            .await
            .refused(415, "CONTENT_TYPE_NOT_ALLOWED");
    }
    let (_, key) = key_of(&s, FN, "till").await;
    keys_required(&s).await;
    for kind in types {
        let headers = [("Content-Type", kind), ("Authorization", key.as_str())];
        call(addr, POST, &headers)
            .await
            .refused(415, "CONTENT_TYPE_NOT_ALLOWED");
    }
    assert_eq!(minted(s.db()).await, before, "nothing was minted");
    // A GET has no body: its type says nothing.
    let headers = [
        ("Content-Type", "text/plain"),
        ("Authorization", key.as_str()),
    ];
    assert_eq!(call(addr, STATUS, &headers).await.status, 200);
}

/// The order of the three: `Host`, the page and the type, the key.
#[tokio::test]
async fn host_comes_first_then_the_page_then_the_key() {
    let s = stand_with(false).await;
    let addr = listening(&s).await;
    let form = ("Content-Type", "text/plain");
    let page = ("Origin", SHOP);
    call(addr, POST, &[("Host", "shop.example"), page, form])
        .await
        .refused(403, "HOST_NOT_ALLOWED");
    call(addr, POST, &[page, form])
        .await
        .refused(403, "ORIGIN_NOT_ALLOWED");
    keys_required(&s).await;
    call(addr, POST, &[page])
        .await
        .refused(403, "ORIGIN_NOT_ALLOWED");
    call(addr, POST, &[form])
        .await
        .refused(415, "CONTENT_TYPE_NOT_ALLOWED");
}

// ─── what a refused caller leaves ───────────────────────────────────────────

/// One row per reason and caller's address in ten minutes, and the key a caller sent is not in it.
#[tokio::test]
async fn a_refused_caller_is_written_down_once_per_reason_and_address() {
    let s = stand_with(false).await;
    let addr = listening(&s).await;
    keys_required(&s).await;
    let sent = "Bearer prro_0123456789abcdef";
    for _ in 0..5 {
        for line in ROUTES {
            call(addr, line, &[]).await;
        }
        call(addr, STATUS, &[("Authorization", sent)]).await;
        call(addr, STATUS, &[("Origin", SHOP), ("Host", "gateway")]).await;
    }
    // The same reason, another caller: another address of this computer.
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.2:0".parse().unwrap()).unwrap();
    let from_another = socket.connect(addr).await.unwrap();
    ask_over(from_another, STATUS, &[], "")
        .await
        .unwrap()
        .refused(401, "CALLER_KEY_REQUIRED");

    let rows = audited(s.db(), FN, REFUSED_EVENT).await;
    let said: Vec<_> = rows
        .iter()
        .map(|r| {
            let text = |name: &str| r[name].as_str().unwrap_or("-").to_string();
            (text("code"), text("peer"), text("host"), text("origin"))
        })
        .collect();
    let here = addr.to_string();
    let row = |code: &str, peer: &str, host: &str, origin: &str| {
        (code.into(), peer.into(), host.into(), origin.into())
    };
    assert_eq!(
        said,
        [
            row("CALLER_KEY_REQUIRED", "127.0.0.1", &here, "-"),
            row("CALLER_KEY_INVALID", "127.0.0.1", &here, "-"),
            row("ORIGIN_NOT_ALLOWED", "127.0.0.1", "gateway", SHOP),
            row("CALLER_KEY_REQUIRED", "127.0.0.2", &here, "-"),
        ]
    );
    assert_eq!(rows[0]["path"], "/v1/ingress/webcheck");
    assert!(rows
        .iter()
        .all(|r| !r.to_string().contains("0123456789abcdef")));
    let levels: Vec<(String, String)> =
        sqlx::query_as("SELECT DISTINCT severity, entity_type FROM audit_log WHERE event_type = ?")
            .bind(REFUSED_EVENT)
            .fetch_all(s.db())
            .await
            .unwrap();
    assert_eq!(levels, [("WARNING".into(), "ingress_caller".into())]);
}

// ─── the limits of a connection ─────────────────────────────────────────────

/// `router` on a loopback socket with `limits`, for the life of the test.
async fn limited(router: Router, limits: Limits) -> SocketAddr {
    limited_on("127.0.0.1:0", router, limits).await
}

async fn limited_on(bind: &str, router: Router, limits: Limits) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind(bind).await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(accept::serve(
        listener,
        router,
        limits,
        std::future::pending(),
    ));
    addr
}

const SHORT: Duration = Duration::from_millis(300);

/// What comes back on `s` until the other side closes it; a test's patience ends at 20 s.
async fn until_closed(mut s: tokio::net::TcpStream) -> Vec<u8> {
    let mut out = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(20), s.read_to_end(&mut out))
        .await
        .expect("the gateway closes the connection by itself");
    out
}

#[tokio::test]
async fn headers_that_do_not_come_in_time_end_the_connection() {
    let router = Router::new().route("/", get(|| async { "served" }));
    let limits = Limits {
        headers: SHORT,
        ..Limits::DEFAULT
    };
    let addr = limited(router, limits).await;
    // Nothing at all, and half a request.
    for begun in ["", "GET / HTTP/1.1\r\nHost: localhost\r\n"] {
        let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
        s.write_all(begun.as_bytes()).await.unwrap();
        let out = until_closed(s).await;
        assert!(!String::from_utf8_lossy(&out).contains("served"));
    }
}

#[tokio::test]
async fn a_body_that_does_not_come_in_time_is_answered_408_and_nothing_is_minted() {
    let s = stand_with(false).await;
    let sources = Arc::new(IngressCfg {
        sources: vec!["webcheck".into()],
    });
    let limits = Limits {
        body: SHORT,
        ..Limits::DEFAULT
    };
    let addr = limited(router_accepting(state(&s, FN), sources), limits).await;
    let before = minted(s.db()).await;
    let body = shift_open(FN, "till1-000001", OPENER);
    let (sent, kept) = body.split_at(body.len() / 2);
    let mut slow = tokio::net::TcpStream::connect(addr).await.unwrap();
    let head = format!(
        "{POST} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{sent}",
        body.len()
    );
    slow.write_all(head.as_bytes()).await.unwrap();
    let answer = read(&until_closed(slow).await);
    answer.refused(408, "REQUEST_BODY_TIMEOUT");
    assert!(!kept.is_empty());
    assert_eq!(minted(s.db()).await, before);
    // The key is free: the same request, whole, is issued.
    let whole = call(addr, POST, &[]).await;
    assert_eq!(whole.status, 200, "{}", whole.body);
}

/// An answer may take as long as it takes: none of the limits cuts it.
#[tokio::test]
async fn a_long_answer_is_not_cut_by_the_limits() {
    let router = Router::new().route(
        "/",
        get(|| async {
            tokio::time::sleep(SHORT * 5).await;
            axum::Json(serde_json::json!({"ok": true}))
        }),
    );
    let limits = Limits {
        headers: SHORT,
        body: SHORT,
        connections: 1,
        ..Limits::DEFAULT
    };
    let addr = limited(router, limits).await;
    let answer = ask(addr, "GET /", &[], "").await.unwrap();
    assert_eq!((answer.status, &answer.body["ok"]), (200, &true.into()));
}

/// Over the cap a connection waits for a place; it is not refused and nothing of it is lost.
#[tokio::test]
async fn a_connection_over_the_cap_is_served_once_there_is_a_place() {
    let router = Router::new().route("/", get(|| async { axum::Json(true) }));
    let limits = Limits {
        connections: 2,
        ..Limits::DEFAULT
    };
    let addr = limited(router, limits).await;
    let mut held = Vec::new();
    for _ in 0..2 {
        held.push(tokio::net::TcpStream::connect(addr).await.unwrap());
        // Taken in the order they came.
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let third = tokio::spawn(async move { ask(addr, "GET /", &[], "").await });
    tokio::time::sleep(SHORT).await;
    assert!(!third.is_finished(), "both places are taken");
    held.pop();
    let answer = tokio::time::timeout(Duration::from_secs(20), third)
        .await
        .expect("a place was given back")
        .unwrap()
        .unwrap();
    assert_eq!((answer.status, answer.body), (200, true.into()));
}

/// One listener on every address of this computer: how another computer calls it, and how a program
/// of this one does. A call made at this computer's network address comes from that address.
async fn on_the_network(limits: Limits) -> (SocketAddr, SocketAddr) {
    let router = Router::new().route("/", get(|| async { axum::Json(true) }));
    let port = limited_on("0.0.0.0:0", router, limits).await.port();
    let other = another_address();
    assert!(
        !other.is_loopback(),
        "this test needs a computer with a network address"
    );
    (
        SocketAddr::new(other, port),
        SocketAddr::from(([127, 0, 0, 1], port)),
    )
}

/// Whether a request to `addr` is served now: not closed without an answer, and no waiting.
async fn is_served(addr: SocketAddr) -> bool {
    let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
    let request = b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n";
    let mut out = Vec::new();
    let _ = s.write_all(request).await;
    let _ = tokio::time::timeout(Duration::from_secs(5), s.read_to_end(&mut out)).await;
    out.starts_with(b"HTTP/1.1 200")
}

/// `n` connections to `addr` with nothing asked, all of them in their places.
async fn held(addr: SocketAddr, n: usize) -> Vec<tokio::net::TcpStream> {
    let mut held = Vec::new();
    for _ in 0..n {
        let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
        s.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        let mut first = [0u8; 12];
        s.read_exact(&mut first).await.expect("an answer");
        assert_eq!(&first, b"HTTP/1.1 200");
        held.push(s);
    }
    held
}

/// Other computers fill their share: their next connection is closed at once, and a program of this
/// computer is served as if they were not there. A connection that ends gives its place back.
#[tokio::test]
async fn other_computers_never_take_the_places_kept_for_this_one() {
    let (other, here) = on_the_network(Limits {
        connections: 7,
        kept_for_this_computer: 4,
        ..Limits::DEFAULT
    })
    .await;
    let mut theirs = held(other, 3).await;
    for _ in 0..7 {
        let next = tokio::net::TcpStream::connect(other).await.unwrap();
        assert!(until_closed(next).await.is_empty(), "closed, not answered");
    }
    let ours = held(here, 3).await;
    assert!(is_served(here).await, "all four kept places are ours");

    theirs.pop();
    until("the place of the ended connection is given again", || {
        is_served(other)
    })
    .await;
    drop(ours);
}

/// One address of another computer holds no more than its share, long before the others' places are
/// gone.
#[tokio::test]
async fn one_address_holds_no_more_than_its_share() {
    let (other, here) = on_the_network(Limits::DEFAULT).await;
    let mut theirs = held(other, 32).await;
    let next = tokio::net::TcpStream::connect(other).await.unwrap();
    assert!(until_closed(next).await.is_empty(), "the 33rd is closed");
    // Another address, though this computer's: as many as it likes.
    let _ours = held(here, 40).await;

    theirs.pop();
    until("the place of the ended connection is given again", || {
        is_served(other)
    })
    .await;
}

/// The numbers themselves: longer than a calling program keeps a connection of its own (100 s in
/// .NET), and one minute for a receipt of a few KB.
#[test]
fn the_limits_in_force() {
    let Limits {
        handshake,
        headers,
        body,
        connections,
        kept_for_this_computer,
        from_one_address,
    } = Limits::DEFAULT;
    assert_eq!((headers.as_secs(), body.as_secs()), (120, 60));
    assert_eq!(handshake.as_secs(), 10);
    assert_eq!(
        (connections, kept_for_this_computer, from_one_address),
        (128, 16, 32)
    );
}
