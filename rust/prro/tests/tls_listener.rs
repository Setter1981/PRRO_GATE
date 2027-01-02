//! A register's listener that speaks HTTPS (`ingress_caller_settings.tls`, off by default), called by a
//! program that checks the certificate as real ones do (`tls_stand`): who is served and who refuses,
//! turned on and off while the gateway runs, never plain HTTP in place of HTTPS, the caller's key as
//! before, the limit of a handshake, and the end of a certificate told in time.

mod admin_ui_common;
#[allow(dead_code)]
mod caller_stand;
mod common;
mod console_stand;
mod listener_stand;
mod tls_stand;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::routing::get;
use axum::Router;
use caller_stand::*;
use chrono::Utc;
use console_stand::{Stand, FN, OPENER};
use listener_stand::*;
use prro::admin_tls::{export_cert, renew_by, tls_off_by, tls_on_by};
use prro::admin_w4_z0::set_network_by;
use prro::runtime::bindings::registry_channel;
use prro::runtime::ingress::accept::{self, Limits, Speaks};
use prro::runtime::ingress::tls::{make, names, Files};
use prro::runtime::page_listeners::{
    PageListeners, CERTIFICATE_EXPIRES_EVENT, NOT_SERVING_EVENT, RECOVERED_EVENT,
};
use prro::services::time_budget::FixedClock;
use rustls::CertificateError;
use tls_stand::Program;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// A program told to trust the certificate the gateway exports, and nothing else.
async fn trusting(s: &Stand) -> Program {
    let out = s.dir.path().join("exported.pem");
    export_cert(s.db(), FN, &out).await.unwrap();
    let text = std::fs::read_to_string(&out).unwrap();
    std::fs::remove_file(out).unwrap();
    Program::trusting(&text)
}

/// HTTPS turned on in the running gateway, and a program that trusts it.
async fn turned_on(s: &Stand, listeners: &PageListeners) -> Program {
    tls_on_by(s.db(), FN, &[], None, Some(listeners))
        .await
        .unwrap();
    assert_eq!(listeners.why_not_serving(FN), None);
    trusting(s).await
}

fn files(s: &Stand) -> Files {
    Files::of(s.db(), FN)
}

/// Turned on: a program that trusts the exported certificate is served by every name of this computer
/// and issues a document; one that trusts nothing, or calls another name, refuses by itself. Turned
/// off: plain HTTP as before, and no HTTPS.
async fn on_and_off(page_made: bool) {
    let port = free_port();
    let s = stand_on(port, page_made).await;
    let (_fronts, listeners) = served(&s).await;
    assert!(!files(&s).folder.exists(), "off: no certificate is made");
    assert_eq!(ask(here(port), STATUS, &[], "").await.unwrap().status, 200);

    let program = turned_on(&s, &listeners).await;
    let mut called: Vec<String> = ["127.0.0.1", "localhost", "::1"].map(String::from).to_vec();
    called.extend(prro::telemetry::sysinfo::host_name());
    let other = another_address();
    if !other.is_loopback() {
        called.push(other.to_string());
    }
    for name in called {
        let answer = program
            .calling(&name)
            .ask(here(port), STATUS, &[], "")
            .await;
        assert_eq!(answer.expect("trusted").status, 200, "{name}");
    }
    let body = shift_open(FN, "till1-000001", OPENER);
    let issued = program.ask(here(port), POST, &[JSON], &body).await.unwrap();
    assert_eq!(issued.status, 200, "{}", issued.body);
    assert_eq!(s.dps.sent(), 1);

    let stranger = Program::trusting("");
    assert_eq!(
        stranger.refuses(here(port)).await,
        CertificateError::UnknownIssuer
    );
    let why = program.calling("shop.example").refuses(here(port)).await;
    assert!(
        matches!(
            why,
            CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. }
        ),
        "{why:?}"
    );

    tls_off_by(s.db(), FN, None, Some(&listeners))
        .await
        .unwrap();
    assert_eq!(ask(here(port), STATUS, &[], "").await.unwrap().status, 200);
    let still = program.shake(here(port)).await;
    assert!(still.is_err(), "no HTTPS any more");
    assert!(audited(s.db(), FN, NOT_SERVING_EVENT).await.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_listener_of_the_config_file_speaks_https_and_plain_http_again() {
    on_and_off(false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_page_made_listener_speaks_https_and_plain_http_again() {
    on_and_off(true).await;
}

/// TLS 1.2 and 1.3, and HTTP/1.1 also for a program that would rather speak HTTP/2.
#[tokio::test(flavor = "multi_thread")]
async fn both_versions_and_http_1_1_only() {
    let port = free_port();
    let s = stand_on(port, false).await;
    let (_fronts, listeners) = served(&s).await;
    let program = turned_on(&s, &listeners).await;
    static OLD: [&rustls::SupportedProtocolVersion; 1] = [&rustls::version::TLS12];
    static NEW: [&rustls::SupportedProtocolVersion; 1] = [&rustls::version::TLS13];
    for (versions, spoken) in [
        (&OLD, rustls::ProtocolVersion::TLSv1_2),
        (&NEW, rustls::ProtocolVersion::TLSv1_3),
    ] {
        let program = Program {
            versions,
            ..program.clone()
        };
        let open = program.shake(here(port)).await.unwrap();
        let (_, tls) = open.get_ref();
        assert_eq!(tls.protocol_version(), Some(spoken));
        assert_eq!(tls.alpn_protocol(), Some(&b"http/1.1"[..]));
        let answer = ask_on(open, "localhost", STATUS, &[], "").await.unwrap();
        assert_eq!(answer.status, 200, "{spoken:?}");
    }
}

/// HTTPS never stands in for the caller's key: on the network it is asked for as before.
#[tokio::test(flavor = "multi_thread")]
async fn a_key_is_asked_for_over_https_too() {
    let port = free_port();
    let other = SocketAddr::new(another_address(), port);
    let s = stand_on(port, false).await;
    let (_fronts, listeners) = served(&s).await;
    let program = turned_on(&s, &listeners).await;
    set_network_by(&s.cfg, s.db(), FN, true, None, Some(&listeners))
        .await
        .unwrap();
    let before = minted(s.db()).await;
    let body = shift_open(FN, "till2-000001", OPENER);
    for addr in [other, here(port)] {
        for (headers, code) in [
            (vec![JSON], "CALLER_KEY_REQUIRED"),
            (
                vec![JSON, ("Authorization", "Bearer x")],
                "CALLER_KEY_INVALID",
            ),
        ] {
            let answer = program.ask(addr, POST, &headers, &body).await;
            answer.unwrap().refused(401, code);
        }
    }
    assert_eq!(minted(s.db()).await, before, "nothing was minted");
    let key = key(&s).await;
    let issued = program
        .ask(other, POST, &[JSON, ("Authorization", &key)], &body)
        .await
        .unwrap();
    assert_eq!(issued.status, 200, "{}", issued.body);
}

/// A program that was told `http://`: one plain answer that says what to change, whole also when the
/// request is long or comes a letter at a time, and nothing is minted.
#[tokio::test(flavor = "multi_thread")]
async fn plain_http_is_told_to_use_https_and_nothing_is_minted() {
    let port = free_port();
    let s = stand_on(port, false).await;
    let (_fronts, listeners) = served(&s).await;
    turned_on(&s, &listeners).await;
    let before = minted(s.db()).await;
    let body = shift_open(FN, "till1-000001", OPENER);
    let long = format!("{body}{}", " ".repeat(900_000));
    for (line, headers, body) in [
        (STATUS, vec![], ""),
        (POST, vec![JSON], &*body),
        (POST, vec![JSON], &*long),
    ] {
        let answer = ask(here(port), line, &headers, body).await.unwrap();
        answer.refused(400, "HTTPS_REQUIRED");
        assert_eq!(answer.headers("content-type"), ["application/json"]);
        assert_eq!(answer.headers("connection"), ["close"]);
    }
    let mut slow = tokio::net::TcpStream::connect(here(port)).await.unwrap();
    slow.set_nodelay(true).unwrap();
    slow.write_all(b"P").await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    let rest = format!("OST /v1/ingress/webcheck HTTP/1.1\r\nHost: localhost\r\n\r\n{body}");
    slow.write_all(rest.as_bytes()).await.unwrap();
    slow.shutdown().await.unwrap();
    let mut out = Vec::new();
    slow.read_to_end(&mut out).await.unwrap();
    read(&out).refused(400, "HTTPS_REQUIRED");
    assert_eq!(minted(s.db()).await, before, "nothing was minted");
    assert_eq!(s.dps.sent(), 0);
}

/// Without a certificate and its key the listener is not served — not in plain HTTP either, not for a
/// moment — and it comes back by itself when the files are right. The files are read again after 5 s,
/// 30 s, then every 5 minutes.
#[tokio::test(flavor = "multi_thread")]
async fn without_its_files_the_listener_is_not_served_and_never_in_plain_http() {
    for page_made in [false, true] {
        let port = free_port();
        let s = stand_on(port, page_made).await;
        let (_fronts, listeners) = served(&s).await;
        let program = turned_on(&s, &listeners).await;
        let files = files(&s);
        let (cert, key) = (
            std::fs::read(&files.cert).unwrap(),
            std::fs::read(&files.key).unwrap(),
        );
        let strange = make("4000000099", &names(&[]), Utc::now()).unwrap();
        let start = Instant::now();
        let look = |at: u64| {
            let listeners = &listeners;
            async move {
                let now = start + Duration::from_secs(at);
                listeners.sync_at(&known(), now, Utc::now()).await;
                listeners.why_not_serving(FN).unwrap_or_default()
            }
        };
        let mut at = 0;
        for (broken, said) in [
            (None, ".key is missing"),
            (Some(&b"-----BEGIN PRIVATE KEY-----"[..]), "no private key"),
        ] {
            match broken {
                None => std::fs::remove_file(&files.key).unwrap(),
                Some(text) => std::fs::write(&files.key, text).unwrap(),
            }
            let why = look(at).await;
            assert!(why.contains(said) && why.contains("in 5 s"), "{why}");
            unreachable(here(port)).await;
            // Right again, and not read before its time.
            std::fs::write(&files.key, &key).unwrap();
            assert_eq!(look(at + 4).await, why);
            unreachable(here(port)).await;
            assert_eq!(look(at + 5).await, "");
            let answer = program.ask(here(port), STATUS, &[], "").await;
            assert_eq!(answer.unwrap().status, 200);
            at += 1_000;
        }
        // The certificate of another key, for as long as nobody mends it.
        std::fs::write(&files.cert, &strange.cert_pem).unwrap();
        for (after, next_try) in [(0, "in 5 s"), (5, "in 30 s"), (35, "in 300 s")] {
            let why = look(at + after).await;
            assert!(why.contains("do not belong together"), "{why}");
            assert!(why.contains(next_try), "{after}: {why}");
            unreachable(here(port)).await;
        }
        std::fs::write(&files.cert, &cert).unwrap();
        assert_eq!(look(at + 335).await, "");
        let answer = program.ask(here(port), STATUS, &[], "").await;
        assert_eq!(answer.unwrap().status, 200);
        assert_eq!(audited(s.db(), FN, NOT_SERVING_EVENT).await.len(), 5);
        assert_eq!(audited(s.db(), FN, RECOVERED_EVENT).await.len(), 3);
        // Told of the files, never of what is in them.
        let rows = audited(s.db(), FN, NOT_SERVING_EVENT).await;
        assert!(!format!("{rows:?}").contains("BEGIN"));
    }
}

/// What a request in plain HTTP is answered; `None` — nothing.
async fn plain(addr: SocketAddr) -> Option<Answer> {
    let mut s = tokio::net::TcpStream::connect(addr).await.ok()?;
    let request = format!("{STATUS} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
    s.write_all(request.as_bytes()).await.ok()?;
    let mut out = Vec::new();
    s.read_to_end(&mut out).await.ok()?;
    (!out.is_empty()).then(|| read(&out))
}

/// The real start of the service with HTTPS on: whole files — HTTPS from the first answer on; no key —
/// it starts, and its register is not served. A caller with plain HTTP is never answered by a register.
#[tokio::test(flavor = "multi_thread")]
async fn a_start_with_https_on_never_answers_in_plain_http() {
    for (page_made, whole) in [(false, true), (true, true), (false, false), (true, false)] {
        let port = free_port();
        let s = stand_on(port, page_made).await;
        tls_on_by(s.db(), FN, &[], None, None).await.unwrap();
        let program = trusting(&s).await;
        if !whole {
            std::fs::remove_file(files(&s).key).unwrap();
        }
        let (_, live) = registry_channel(Arc::clone(&s.registry));
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let service = tokio::spawn(prro::runtime::supervisor::run_with_registry_handle(
            s.app.clone(),
            live,
            async move {
                let _ = stopped.await;
            },
        ));
        until("the start is over", || async {
            assert!(!service.is_finished(), "the service must not stop");
            if let Some(answer) = plain(here(port)).await {
                answer.refused(400, "HTTPS_REQUIRED");
            }
            if whole {
                let answer = program.ask(here(port), STATUS, &[], "").await;
                answer.is_ok_and(|a| a.status == 200)
            } else {
                !audited(s.db(), FN, NOT_SERVING_EVENT).await.is_empty()
            }
        })
        .await;
        if !whole {
            unreachable(here(port)).await;
        }
        stop.send(()).unwrap();
        service.await.unwrap().expect("a clean stop");
    }
}

/// Turned on and off with requests on their way: they are answered over what they came by; a
/// connection with nothing asked is closed, so that no program goes on in plain HTTP.
#[tokio::test(flavor = "multi_thread")]
async fn a_request_in_flight_survives_the_change_and_an_idle_connection_is_closed() {
    async fn begun(mut s: impl AsyncWriteExt + Unpin, sent: &str, whole: usize) {
        let head = format!(
            "{POST} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\n\
             Content-Length: {whole}\r\nConnection: close\r\n\r\n{sent}"
        );
        s.write_all(head.as_bytes()).await.unwrap();
        s.flush().await.unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    async fn finished(mut s: impl AsyncReadExt + AsyncWriteExt + Unpin, kept: &str) -> Answer {
        s.write_all(kept.as_bytes()).await.unwrap();
        s.flush().await.unwrap();
        let mut out = Vec::new();
        s.read_to_end(&mut out).await.unwrap();
        read(&out)
    }
    async fn closed(mut idle: impl AsyncReadExt + Unpin) {
        let mut out = Vec::new();
        let end = idle.read_to_end(&mut out);
        let _ = tokio::time::timeout(Duration::from_secs(20), end)
            .await
            .expect("an idle connection is closed");
        assert!(out.is_empty());
    }

    let port = free_port();
    let s = stand_on(port, false).await;
    let (_fronts, listeners) = served(&s).await;
    let body = shift_open(FN, "till1-000001", OPENER);
    let (sent, kept) = body.split_at(20);
    let mut plain = tokio::net::TcpStream::connect(here(port)).await.unwrap();
    begun(&mut plain, sent, body.len()).await;
    let idle = tokio::net::TcpStream::connect(here(port)).await.unwrap();
    let program = turned_on(&s, &listeners).await;
    closed(idle).await;
    let answer = finished(plain, kept).await;
    assert_eq!(answer.status, 200, "{}", answer.body);

    // The same request again: the answer it had.
    let mut over_https = program.shake(here(port)).await.unwrap();
    begun(&mut over_https, sent, body.len()).await;
    let idle = program.shake(here(port)).await.unwrap();
    tls_off_by(s.db(), FN, None, Some(&listeners))
        .await
        .unwrap();
    closed(idle).await;
    let again = finished(over_https, kept).await;
    assert_eq!(again.status, 200, "{}", again.body);
    assert_eq!(again.body["document_id"], answer.body["document_id"]);
    assert_eq!(s.dps.sent(), 1);
}

/// A new certificate is served from the next connection on; the program that trusts the old one says so
/// by itself.
#[tokio::test(flavor = "multi_thread")]
async fn a_renewed_certificate_is_served_without_a_restart() {
    let port = free_port();
    let s = stand_on(port, false).await;
    let (_fronts, listeners) = served(&s).await;
    let before = turned_on(&s, &listeners).await;
    // From the command line: the running service takes it up at its next look.
    renew_by(s.db(), FN, &[], None, None).await.unwrap();
    assert!(before.shake(here(port)).await.is_ok(), "not looked yet");
    listeners.sync(&known()).await;
    // The same names and the same subject, another key.
    assert!(matches!(
        before.refuses(here(port)).await,
        CertificateError::BadSignature | CertificateError::UnknownIssuer
    ));
    let after = trusting(&s).await;
    let answer = after.ask(here(port), STATUS, &[], "").await.unwrap();
    assert_eq!(answer.status, 200);
}

/// A handshake that does not end in time ends the connection, whether the caller is silent or slow;
/// until then it holds its place like any connection.
#[tokio::test]
async fn a_handshake_has_a_limit_and_holds_a_place() {
    let s = stand_on(free_port(), false).await;
    tls_on_by(s.db(), FN, &[], None, None).await.unwrap();
    let program = trusting(&s).await;
    let identity = Arc::new(files(&s).load().unwrap());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let limits = Limits {
        handshake: Duration::from_secs(1),
        connections: 1,
        ..Limits::DEFAULT
    };
    let router = Router::new().route("/", get(|| async { axum::Json(true) }));
    tokio::spawn(accept::serve_as(
        listener,
        Speaks::Https(identity),
        router,
        limits,
        std::future::pending(),
    ));
    for slow in [false, true] {
        let mut held = tokio::net::TcpStream::connect(addr).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        let next = tokio::spawn({
            let program = program.clone();
            async move { program.ask(addr, "GET /", &[], "").await }
        });
        if slow {
            // The beginning of a handshake record of 512 bytes, then a byte at a time.
            held.write_all(&[0x16, 0x03, 0x01, 0x02, 0x00])
                .await
                .unwrap();
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!next.is_finished(), "the place is taken");
        let drip = async {
            for _ in 0..400 {
                if slow && held.write_all(&[1]).await.is_err() {
                    break;
                }
                let mut one = [0];
                let read = tokio::time::timeout(Duration::from_millis(50), held.read(&mut one));
                if let Ok(end) = read.await {
                    assert!(matches!(end, Ok(0) | Err(_)), "nothing is answered");
                    break;
                }
            }
        };
        drip.await;
        let answer = tokio::time::timeout(Duration::from_secs(10), next)
            .await
            .expect("the place was given back")
            .unwrap()
            .unwrap();
        assert_eq!(answer.status, 200, "slow: {slow}");
    }
}

/// A certificate past its end is still served: the program decides. A person is told from 60 days
/// before it — one row a day, a start or not — and the register's status says it.
#[tokio::test(flavor = "multi_thread")]
async fn the_end_of_a_certificate_is_told_in_time_and_does_not_stop_the_listener() {
    let port = free_port();
    let s = stand_on(port, false).await;
    let (fronts, listeners) = served(&s).await;
    turned_on(&s, &listeners).await;
    let about = files(&s).about().unwrap();
    let day = |n: i64| about.valid_until + chrono::Duration::days(n);
    let attention = |n: i64| {
        let (main, clock) = (s.db().clone(), FixedClock::new(day(n)));
        async move {
            let status =
                prro::runtime::ingress::server::build_status_at(&main, FN, None, &clock).await;
            status
                .unwrap()
                .attention
                .contains(&CERTIFICATE_EXPIRES_EVENT.to_string())
        }
    };
    // It knows nothing of what was said before.
    let after_a_start = PageListeners::new(
        s.app.clone(),
        Arc::clone(&fronts),
        Arc::clone(&s.write_path),
        registry_channel(Arc::clone(&s.registry)).1,
        known(),
    );
    for (n, rows) in [(-61, 0), (-60, 1), (-60, 1), (-59, 2), (0, 3), (1, 4)] {
        listeners.sync_at(&known(), Instant::now(), day(n)).await;
        after_a_start
            .sync_at(&known(), Instant::now(), day(n))
            .await;
        let said = audited(s.db(), FN, CERTIFICATE_EXPIRES_EVENT).await;
        assert_eq!(said.len(), rows, "{n}");
        assert_eq!(attention(n).await, n >= -60, "{n}");
    }
    let said = audited(s.db(), FN, CERTIFICATE_EXPIRES_EVENT).await;
    let text = |n: usize| said[n]["detail"].as_str().unwrap().to_string();
    assert!(text(0).contains(" ends on ") && text(0).contains("prro admin tls renew"));
    assert!(text(3).contains(" ended on "), "{}", text(3));
    assert_eq!(said[3]["fingerprint"], about.fingerprint.as_str());
    let severity: Vec<String> =
        sqlx::query_scalar("SELECT DISTINCT severity FROM audit_log WHERE event_type = ?")
            .bind(CERTIFICATE_EXPIRES_EVENT)
            .fetch_all(s.db())
            .await
            .unwrap();
    assert_eq!(severity, ["WARNING"]);

    // One that has really ended: served, and refused by a program whose clock is right.
    let ended = make(
        FN,
        &names(&[]),
        Utc::now() - chrono::Duration::days(366 * 11),
    );
    files(&s).put(&ended.unwrap()).unwrap();
    listeners.sync(&known()).await;
    assert_eq!(listeners.why_not_serving(FN), None);
    let now = trusting(&s).await;
    let why = now.refuses(here(port)).await;
    assert!(
        matches!(
            why,
            CertificateError::Expired | CertificateError::ExpiredContext { .. }
        ),
        "{why:?}"
    );
    let in_its_time = Program {
        today: Utc::now() - chrono::Duration::days(366 * 5),
        ..now
    };
    let answer = in_its_time.ask(here(port), STATUS, &[], "").await.unwrap();
    assert_eq!(answer.status, 200);
    let reasons = &answer.body["attention"];
    let reasons = reasons.as_array().unwrap();
    assert!(reasons.contains(&CERTIFICATE_EXPIRES_EVENT.into()));

    // Off: it is nobody's matter.
    tls_off_by(s.db(), FN, None, Some(&listeners))
        .await
        .unwrap();
    assert!(!attention(1).await);
    let rows = audited(s.db(), FN, CERTIFICATE_EXPIRES_EVENT).await.len();
    listeners.sync_at(&known(), Instant::now(), day(2)).await;
    let later = audited(s.db(), FN, CERTIFICATE_EXPIRES_EVENT).await.len();
    assert_eq!(later, rows);
}

/// Off, files that lie there are not read: a certificate nobody could use keeps nothing from working.
#[tokio::test(flavor = "multi_thread")]
async fn with_https_off_the_files_are_not_looked_at() {
    let port = free_port();
    let s = stand_on(port, false).await;
    let files = files(&s);
    std::fs::create_dir_all(&files.folder).unwrap();
    for file in [&files.cert, &files.key] {
        std::fs::write(file, "nothing").unwrap();
    }
    let (_fronts, listeners) = served(&s).await;
    let answer = ask(here(port), STATUS, &[], "").await.unwrap();
    assert_eq!(answer.status, 200);
    assert_eq!(listeners.why_not_serving(FN), None);
    assert_eq!(std::fs::read(&files.key).unwrap(), b"nothing");
}
