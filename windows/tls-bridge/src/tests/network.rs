//! The bridge end to end on loopback: the stub plays the TLS 1.3-only test server, the tests
//! play the old client (TLS 1.2) and the gateway (TLS 1.3).

use rustls::AlertDescription;

use super::*;

/// A field of a connection's log line (`c2s=123` → `"123"`).
fn field<'a>(line: &'a str, name: &str) -> &'a str {
    let key = format!("{name}=");
    line.split(' ')
        .find_map(|word| word.strip_prefix(key.as_str()))
        .unwrap_or_else(|| panic!("no {name}= in {line}"))
}

fn count(line: &str, name: &str) -> u64 {
    field(line, name).parse().unwrap()
}

/// Both sides ended their streams cleanly. In `pass` which end the bridge sees first is a race:
/// it forwards the client's close_notify as plain bytes, the server answers with its own close
/// and FIN, and that FIN can reach the bridge before the client's (sent a moment after its
/// close_notify). In `bridge` the order is fixed: the client's close is forwarded only after
/// the bridge has read it as the end.
fn assert_clean_close(line: &str) {
    assert!(
        line.ends_with(" end=client-closed") || line.ends_with(" end=server-closed"),
        "not a clean close: {line}"
    );
}

/// The premise: the old client, straight at a TLS 1.3-only server, is turned away with a
/// protocol-version alert (what the real client hit).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn premise_a_tls12_client_straight_at_the_tls13_only_server_fails() {
    let ca = TestCa::new("test CA");
    let mut stub = Stub::start(&ca, UPSTREAM_NAME).await;
    let config = client(TLS12_ONLY, ca.roots(), &[b"h2"]);
    let error = handshake(tcp(stub.addr).await, config, UPSTREAM_NAME)
        .await
        .expect_err("a TLS 1.2 client got through to the TLS 1.3-only stub");
    assert_eq!(
        tls_error(&error),
        Some(&rustls::Error::AlertReceived(
            AlertDescription::ProtocolVersion
        )),
        "{error}"
    );
    assert!(stub.sessions.try_recv().is_err());
}

/// The old client through the bridge: TLS 1.2 + h2 to the bridge, the bridge's certificate,
/// TLS 1.3 + h2 to the stub, bytes both ways, a clean close, the log line.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_tls12_h2_client_is_bridged_to_the_tls13_only_server() {
    let ca = TestCa::new("test CA");
    let mut stub = Stub::start(&ca, UPSTREAM_NAME).await;
    let mut bridge = Running::start(stub.addr, ca.roots()).await;

    let config = client(TLS12_ONLY, bridge.bridge_ca(), &[b"h2"]);
    let tls = handshake(tcp(bridge.addr).await, config, UPSTREAM_NAME)
        .await
        .expect("TLS 1.2 handshake through the bridge");
    let connection = tls.get_ref().1;
    assert_eq!(
        connection.protocol_version(),
        Some(ProtocolVersion::TLSv1_2)
    );
    assert_eq!(connection.alpn_protocol(), Some(&b"h2"[..]));
    let seen = connection.peer_certificates().unwrap();
    assert_eq!(
        seen,
        [bridge.bridge_cert()],
        "the client saw another certificate"
    );
    assert_ne!(seen[0], stub.cert);

    let upstream = stub.next_session().await;
    assert_eq!(upstream.version, Some(ProtocolVersion::TLSv1_3));
    assert_eq!(upstream.alpn.as_deref(), Some(&b"h2"[..]));

    let data = payload(64 * 1024, 1);
    let tls = echo_through(tls, &data).await;
    close(tls).await;

    let line = bridge.line_with("conn 1 ").await;
    assert!(
        line.contains(" conn 1 bridge listener=9443 peer=127.0.0.1:"),
        "{line}"
    );
    assert_eq!(field(&line, "offered"), "TLS1.2", "{line}");
    assert_eq!(field(&line, "sni"), UPSTREAM_NAME, "{line}");
    assert_eq!(field(&line, "alpn_offered"), "h2", "{line}");
    assert_eq!(field(&line, "alpn"), "h2", "{line}");
    assert_eq!(count(&line, "c2s"), 64 * 1024, "{line}");
    assert_eq!(count(&line, "s2c"), 64 * 1024, "{line}");
    assert!(line.ends_with(" end=client-closed"), "{line}");
    assert_eq!(stub.accepted(), 1);
}

/// What the real gRPC client offers — `grpc-exp` and `h2` — ends as `h2` on both legs, the
/// protocol the server chose.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_client_offering_grpc_exp_and_h2_gets_what_the_server_chose() {
    let ca = TestCa::new("test CA");
    let mut stub = Stub::start(&ca, UPSTREAM_NAME).await;
    let mut bridge = Running::start(stub.addr, ca.roots()).await;
    let config = client(TLS12_ONLY, bridge.bridge_ca(), &[b"grpc-exp", b"h2"]);
    let tls = handshake(tcp(bridge.addr).await, config, UPSTREAM_NAME)
        .await
        .expect("TLS 1.2 handshake through the bridge");
    assert_eq!(tls.get_ref().1.alpn_protocol(), Some(&b"h2"[..]));
    assert_eq!(stub.next_session().await.alpn.as_deref(), Some(&b"h2"[..]));
    close(echo_through(tls, b"PING").await).await;
    let line = bridge.line_with("conn 1 ").await;
    assert_eq!(field(&line, "alpn_offered"), "grpc-exp,h2", "{line}");
    assert_eq!(field(&line, "alpn"), "h2", "{line}");
}

/// The gateway's path: a TLS 1.3 client trusting only the stub's CA goes straight through and
/// sees the STUB's certificate — the bridge never terminates it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_tls13_client_passes_through_end_to_end() {
    let ca = TestCa::new("test CA");
    let mut stub = Stub::start(&ca, UPSTREAM_NAME).await;
    let mut bridge = Running::start(stub.addr, ca.roots()).await;

    let config = client(TLS13_ONLY, ca.roots(), &[b"h2"]);
    let tls = handshake(tcp(bridge.addr).await, config, UPSTREAM_NAME)
        .await
        .expect("TLS 1.3 handshake through the bridge, end to end");
    let connection = tls.get_ref().1;
    assert_eq!(
        connection.protocol_version(),
        Some(ProtocolVersion::TLSv1_3)
    );
    assert_eq!(connection.alpn_protocol(), Some(&b"h2"[..]));
    assert_eq!(
        connection.peer_certificates().unwrap(),
        [stub.cert.clone()],
        "the client did not see the stub's own certificate"
    );
    assert_eq!(
        stub.next_session().await.version,
        Some(ProtocolVersion::TLSv1_3)
    );

    let data = payload(64 * 1024, 2);
    close(echo_through(tls, &data).await).await;
    let line = bridge.line_with("conn 1 ").await;
    assert!(
        line.contains(" conn 1 pass listener=9443 peer=127.0.0.1:"),
        "{line}"
    );
    assert_eq!(field(&line, "offered"), "TLS1.3", "{line}");
    assert_eq!(field(&line, "alpn"), "end-to-end", "{line}");
    // The TLS bytes: more than the data (records, handshake).
    assert!(count(&line, "c2s") > 64 * 1024, "{line}");
    assert!(count(&line, "s2c") > 64 * 1024, "{line}");
    assert_clean_close(&line);
}

/// A name other than the test server's — the production server's, any other, or none — is
/// refused before any upstream connection, in both modes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn another_name_or_no_name_is_refused_with_no_upstream_connection() {
    let ca = TestCa::new("test CA");
    let stub = Stub::start(&ca, UPSTREAM_NAME).await;
    let mut bridge = Running::start(stub.addr, ca.roots()).await;
    let cases: [(&[&SupportedProtocolVersion], Option<&str>); 5] = [
        (TLS12_ONLY, Some("prro.tax.gov.ua")),
        (TLS12_ONLY, Some("evil.example")),
        (TLS13_ONLY, Some("prro.tax.gov.ua")),
        (TLS12_ONLY, None),
        (TLS13_ONLY, None),
    ];
    for (n, (versions, sni)) in cases.into_iter().enumerate() {
        let mut config = client(versions, bridge.bridge_ca(), &[b"h2"]);
        config.enable_sni = sni.is_some();
        let name = sni.unwrap_or(UPSTREAM_NAME);
        let result = handshake(tcp(bridge.addr).await, config, name).await;
        assert!(result.is_err(), "{sni:?}: the handshake went through");
        let line = bridge.line_with(&format!("conn {} ", n + 1)).await;
        assert!(
            line.contains(" refused listener=9443 peer="),
            "{sni:?}: {line}"
        );
        let expected = match sni {
            Some(name) => format!(" end=refused (SNI {name} is not {UPSTREAM_NAME})"),
            None => format!(" end=refused (no SNI; only {UPSTREAM_NAME} is served)"),
        };
        assert!(line.ends_with(&expected), "{sni:?}: {line}");
        assert_eq!(
            stub.accepted(),
            0,
            "{sni:?}: an upstream connection was made"
        );
    }
}

/// Not TLS, or nothing at all: closed, nothing sent back, no upstream connection.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn garbage_or_silence_is_closed_with_no_upstream_connection() {
    let ca = TestCa::new("test CA");
    let stub = Stub::start(&ca, UPSTREAM_NAME).await;
    let timeouts = Timeouts {
        hello: Duration::from_millis(300),
        ..Timeouts::default()
    };
    let mut bridge = Running::start_with(stub.addr, ca.roots(), timeouts).await;

    let mut garbage = tcp(bridge.addr).await;
    garbage
        .write_all(b"GET / HTTP/1.1\r\nHost: cabinet.tax.gov.ua\r\n\r\n")
        .await
        .unwrap();
    assert_closed(garbage, "garbage").await;
    let line = bridge.line_with("conn 1 ").await;
    assert!(line.contains(" conn 1 refused "), "{line}");
    assert!(
        line.contains(" end=refused (not a TLS ClientHello: "),
        "{line}"
    );

    // Half a ClientHello, then nothing: closed when the time for the hello is up.
    let mut half = tcp(bridge.addr).await;
    half.write_all(&[22, 3, 1, 0, 200, 1, 0]).await.unwrap();
    assert_closed(half, "half a hello").await;
    let line = bridge.line_with("conn 2 ").await;
    assert!(
        line.contains(" end=refused (no complete ClientHello within 0.3s)"),
        "{line}"
    );

    let silent = tcp(bridge.addr).await;
    assert_closed(silent, "silence").await;
    let line = bridge.line_with("conn 3 ").await;
    assert!(
        line.contains(" end=refused (no complete ClientHello within 0.3s)"),
        "{line}"
    );

    drop(tcp(bridge.addr).await);
    let line = bridge.line_with("conn 4 ").await;
    assert!(
        line.contains(" end=refused (closed before a ClientHello)"),
        "{line}"
    );

    assert_eq!(stub.accepted(), 0, "an upstream connection was made");
}

/// The upstream's certificate is from a CA the bridge does not trust: the bridge refuses the
/// upstream and closes the client — no fallback, no silent downgrade.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_untrusted_upstream_certificate_is_refused_and_the_client_closed() {
    let trusted = TestCa::new("trusted CA");
    let impostor = TestCa::new("impostor CA");
    let mut stub = Stub::start(&impostor, UPSTREAM_NAME).await;
    let mut bridge = Running::start(stub.addr, trusted.roots()).await;
    let config = client(TLS12_ONLY, bridge.bridge_ca(), &[b"h2"]);
    let result = handshake(tcp(bridge.addr).await, config, UPSTREAM_NAME).await;
    assert!(
        result.is_err(),
        "the client got through an upstream the bridge should have refused"
    );
    let line = bridge.line_with("conn 1 ").await;
    assert!(line.contains(" conn 1 bridge "), "{line}");
    assert!(
        line.contains(" end=upstream-tls-failed (invalid peer certificate: "),
        "{line}"
    );
    let reason = line.to_lowercase();
    assert!(
        reason.contains("unknownissuer") || reason.contains("unknown issuer"),
        "{line}"
    );
    assert_eq!(field(&line, "c2s"), "0", "{line}");
    assert_eq!(stub.accepted(), 1);
    assert!(
        stub.sessions.try_recv().is_err(),
        "the stub finished a handshake"
    );
}

/// The upstream's certificate is trusted but for another name: refused the same way.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_upstream_certificate_for_another_name_is_refused_and_the_client_closed() {
    let ca = TestCa::new("test CA");
    let mut stub = Stub::start(&ca, "other.example").await;
    let mut bridge = Running::start(stub.addr, ca.roots()).await;
    let config = client(TLS12_ONLY, bridge.bridge_ca(), &[b"h2"]);
    let result = handshake(tcp(bridge.addr).await, config, UPSTREAM_NAME).await;
    assert!(
        result.is_err(),
        "the client got through an upstream the bridge should have refused"
    );
    let line = bridge.line_with("conn 1 ").await;
    assert!(line.contains(" conn 1 bridge "), "{line}");
    assert!(
        line.contains(" end=upstream-tls-failed (invalid peer certificate: "),
        "{line}"
    );
    let reason = line.to_lowercase();
    assert!(
        reason.contains("notvalidforname") || reason.contains("not valid for name"),
        "{line}"
    );
    assert!(
        stub.sessions.try_recv().is_err(),
        "the stub finished a handshake"
    );
}

/// A ClientHello arriving in many small TCP segments is still read whole and routed right, in
/// both modes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_client_hello_in_many_tcp_segments_is_routed_right() {
    let ca = TestCa::new("test CA");
    let mut stub = Stub::start(&ca, UPSTREAM_NAME).await;
    let mut bridge = Running::start(stub.addr, ca.roots()).await;
    let gap = Duration::from_millis(15);

    let trickle = Trickle::new(tcp(bridge.addr).await, 4096, 16, gap);
    let config = client(TLS12_ONLY, bridge.bridge_ca(), &[b"h2"]);
    let tls = handshake(trickle, config, UPSTREAM_NAME)
        .await
        .expect("TLS 1.2 handshake in small segments");
    assert_eq!(
        tls.get_ref().1.peer_certificates().unwrap(),
        [bridge.bridge_cert()]
    );
    stub.next_session().await;
    drop(tls); // the line is written when the connection ends
    let line = bridge.line_with("conn 1 ").await;
    assert!(line.contains(" conn 1 bridge "), "{line}");

    let trickle = Trickle::new(tcp(bridge.addr).await, 4096, 16, gap);
    let config = client(TLS13_ONLY, ca.roots(), &[b"h2"]);
    let tls = handshake(trickle, config, UPSTREAM_NAME)
        .await
        .expect("TLS 1.3 handshake in small segments");
    assert_eq!(
        tls.get_ref().1.peer_certificates().unwrap(),
        [stub.cert.clone()]
    );
    drop(tls);
    let line = bridge.line_with("conn 2 ").await;
    assert!(line.contains(" conn 2 pass "), "{line}");
}

/// Several megabytes each way, at the same time, byte for byte — in both modes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn megabytes_pass_intact_both_ways_in_both_modes() {
    const SIZE: usize = 4 * 1024 * 1024;
    let ca = TestCa::new("test CA");
    let stub = Stub::start(&ca, UPSTREAM_NAME).await;
    let mut bridge = Running::start(stub.addr, ca.roots()).await;

    let config = client(TLS12_ONLY, bridge.bridge_ca(), &[b"h2"]);
    let tls = handshake(tcp(bridge.addr).await, config, UPSTREAM_NAME)
        .await
        .expect("TLS 1.2 handshake through the bridge");
    close(echo_through(tls, &payload(SIZE, 3)).await).await;
    let line = bridge.line_with("conn 1 ").await;
    assert!(line.contains(" conn 1 bridge "), "{line}");
    assert_eq!(count(&line, "c2s"), SIZE as u64, "{line}");
    assert_eq!(count(&line, "s2c"), SIZE as u64, "{line}");

    let config = client(TLS13_ONLY, ca.roots(), &[b"h2"]);
    let tls = handshake(tcp(bridge.addr).await, config, UPSTREAM_NAME)
        .await
        .expect("TLS 1.3 handshake through the bridge");
    close(echo_through(tls, &payload(SIZE, 4)).await).await;
    let line = bridge.line_with("conn 2 ").await;
    assert!(line.contains(" conn 2 pass "), "{line}");
    assert!(count(&line, "c2s") > SIZE as u64, "{line}");
    assert!(count(&line, "s2c") > SIZE as u64, "{line}");
}

/// A short drain for the stop tests.
fn quick_drain() -> Timeouts {
    Timeouts {
        drain: Duration::from_millis(300),
        ..Timeouts::default()
    }
}

/// A stop closes the connections still open after the drain (each logs `end=stop`), then the
/// bridge says so.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stop_closes_open_connections_and_is_logged() {
    let ca = TestCa::new("test CA");
    let stub = Stub::start(&ca, UPSTREAM_NAME).await;
    let mut bridge = Running::start_with(stub.addr, ca.roots(), quick_drain()).await;
    let config = client(TLS12_ONLY, bridge.bridge_ca(), &[b"h2"]);
    let tls = handshake(tcp(bridge.addr).await, config, UPSTREAM_NAME)
        .await
        .expect("TLS 1.2 handshake through the bridge");
    let mut tls = echo_through(tls, b"before the stop").await;

    bridge.stop().await;
    let line = bridge.line_with("conn 1 ").await;
    assert!(line.ends_with(" end=stop"), "{line}");
    let line = bridge.line_with(" stopped ").await;
    assert!(
        line.ends_with(
            " stopped (listeners closed; open at the stop: 1, finished by themselves: 0, \
             closed by the stop: 1)"
        ),
        "{line}"
    );
    // The client sees its connection end (without close_notify: the bridge was stopped).
    let mut rest = Vec::new();
    let read = tokio::time::timeout(DEADLINE, tls.read_to_end(&mut rest))
        .await
        .expect("the client was not closed");
    assert!(rest.is_empty(), "{read:?}");
}

/// After a stop no new connection is taken, and an open one that finishes within the drain
/// ends as it would have (not `end=stop`).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stop_lets_open_connections_finish_and_takes_no_new_ones() {
    let ca = TestCa::new("test CA");
    let stub = Stub::start(&ca, UPSTREAM_NAME).await;
    let timeouts = Timeouts {
        drain: Duration::from_secs(10),
        ..Timeouts::default()
    };
    let mut bridge = Running::start_with(stub.addr, ca.roots(), timeouts).await;
    let config = client(TLS12_ONLY, bridge.bridge_ca(), &[b"h2"]);
    let tls = handshake(tcp(bridge.addr).await, config, UPSTREAM_NAME)
        .await
        .expect("TLS 1.2 handshake through the bridge");
    let tls = echo_through(tls, b"before the stop").await;

    let _ = bridge.stop.send_replace(true);
    // The listener closes at once (well within the 10 s drain).
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        TcpStream::connect(bridge.addr).await.is_err(),
        "still listening after the stop"
    );
    // The open connection still carries, and closes by itself.
    let tls = echo_through(tls, b"during the drain").await;
    close(tls).await;
    let line = bridge.line_with("conn 1 ").await;
    assert!(line.ends_with(" end=client-closed"), "{line}");
    let line = bridge.line_with(" stopped ").await;
    assert!(
        line.ends_with("open at the stop: 1, finished by themselves: 1, closed by the stop: 0)"),
        "{line}"
    );
}

/// The service starts before the network: with no DNS answer the bridge serves on, closes a
/// connection with a clear line (no upstream connection), and carries the next one as soon as
/// DNS answers.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn without_dns_it_serves_on_and_carries_as_soon_as_dns_answers() {
    let ca = TestCa::new("test CA");
    let mut stub = Stub::start(&ca, UPSTREAM_NAME).await;
    let up = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let network = Arc::clone(&up);
    let stub_ip = stub.addr.ip();
    let lookup: crate::resolve::Lookup = Arc::new(move || {
        if network.load(Ordering::SeqCst) {
            Ok(vec![stub_ip])
        } else {
            Err("no network".to_owned())
        }
    });
    let upstream = test_upstream(lookup, stub.addr.port(), None, ca.roots());
    let mut bridge = Running::launch(upstream, None, Timeouts::default()).await;
    let line = bridge.line_with(" upstream cabinet.tax.gov.ua: ").await;
    assert!(line.contains(": no address yet (no network)"), "{line}");

    let config = client(TLS13_ONLY, ca.roots(), &[b"h2"]);
    let result = handshake(tcp(bridge.addr).await, config.clone(), UPSTREAM_NAME).await;
    assert!(
        result.is_err(),
        "a connection went through without an address"
    );
    let line = bridge.line_with("conn 1 ").await;
    assert!(line.contains(" conn 1 pass listener=9443 "), "{line}");
    assert!(
        line.ends_with(" end=no-upstream-address (no network)"),
        "{line}"
    );
    assert_eq!(stub.accepted(), 0);

    up.store(true, Ordering::SeqCst);
    let tls = handshake(tcp(bridge.addr).await, config, UPSTREAM_NAME)
        .await
        .expect("carried once DNS answers");
    assert_eq!(
        tls.get_ref().1.peer_certificates().unwrap(),
        [stub.cert.clone()]
    );
    stub.next_session().await;
    close(echo_through(tls, b"now").await).await;
    let line = bridge.line_with(" upstream cabinet.tax.gov.ua -> ").await;
    assert!(
        line.ends_with(&format!(" -> {stub_ip} (test lookup)")),
        "{line}"
    );
    let line = bridge.line_with("conn 2 ").await;
    assert!(line.contains(" conn 2 pass "), "{line}");
}

/// Two stubs: one plays the PRRO API (9443), the other the web cabinet (443).
async fn two_stubs(ca: &TestCa) -> (Stub, Stub, Running) {
    let api = Stub::start(ca, UPSTREAM_NAME).await;
    let web = Stub::start(ca, UPSTREAM_NAME).await;
    let upstream = test_upstream(
        answers(api.addr.ip()),
        api.addr.port(),
        Some(web.addr.port()),
        ca.roots(),
    );
    let bridge = Running::launch(
        upstream,
        Some("127.0.0.1:0".parse().unwrap()),
        Timeouts::default(),
    )
    .await;
    (api, web, bridge)
}

/// The 443 listener passes ONLY: a TLS 1.3 client reaches the web stub (port 443's upstream)
/// end to end; a TLS 1.2-only client is NOT bridged — the TLS 1.3-only stub turns it away.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_web_listener_passes_raw_only_to_port_443() {
    let ca = TestCa::new("test CA");
    let (api, mut web, mut bridge) = two_stubs(&ca).await;
    let line = bridge.line_with(" start listener=443 ").await;
    assert!(
        line.contains(" upstream=cabinet.tax.gov.ua:443 (pass only"),
        "{line}"
    );
    let web_addr = bridge.web_addr.expect("the 443 listener is up");

    let config = client(TLS13_ONLY, ca.roots(), &[b"h2", b"http/1.1"]);
    let tls = handshake(tcp(web_addr).await, config, UPSTREAM_NAME)
        .await
        .expect("TLS 1.3 through the 443 listener");
    assert_eq!(
        tls.get_ref().1.peer_certificates().unwrap(),
        [web.cert.clone()],
        "not the web stub's own certificate"
    );
    web.next_session().await;
    close(echo_through(tls, b"GET / HTTP/1.1").await).await;
    let line = bridge.line_with("conn 1 ").await;
    assert!(line.contains(" conn 1 pass listener=443 "), "{line}");
    assert_eq!(field(&line, "alpn"), "end-to-end", "{line}");

    let config = client(TLS12_ONLY, bridge.bridge_ca(), &[b"h2"]);
    let error = handshake(tcp(web_addr).await, config, UPSTREAM_NAME)
        .await
        .expect_err("a TLS 1.2 client was bridged on 443");
    assert_eq!(
        tls_error(&error),
        Some(&rustls::Error::AlertReceived(
            AlertDescription::ProtocolVersion
        )),
        "{error}"
    );
    let line = bridge.line_with("conn 2 ").await;
    assert!(line.contains(" conn 2 pass listener=443 "), "{line}");
    assert_eq!(field(&line, "offered"), "TLS1.2", "{line}");
    assert_eq!(api.accepted(), 0, "443 went to the 9443 upstream");
    assert_eq!(web.accepted(), 2);
}

/// The same name rule on 443: another name (the production server's too) or none is refused
/// with no upstream connection.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_web_listener_refuses_another_name() {
    let ca = TestCa::new("test CA");
    let (_api, web, mut bridge) = two_stubs(&ca).await;
    let web_addr = bridge.web_addr.expect("the 443 listener is up");
    for (n, sni) in [Some("prro.tax.gov.ua"), Some("www.example"), None]
        .into_iter()
        .enumerate()
    {
        let mut config = client(TLS13_ONLY, ca.roots(), &[b"h2"]);
        config.enable_sni = sni.is_some();
        let result = handshake(tcp(web_addr).await, config, sni.unwrap_or(UPSTREAM_NAME)).await;
        assert!(result.is_err(), "{sni:?} went through");
        let line = bridge.line_with(&format!("conn {} ", n + 1)).await;
        assert!(line.contains(" refused listener=443 "), "{sni:?}: {line}");
    }
    assert_eq!(web.accepted(), 0, "an upstream connection was made");
}

/// With the hosts line kept by the bridge (`--manage-hosts`), a taken 443 means no start: the
/// line may be in place only while both listeners are up.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn with_the_hosts_line_kept_a_taken_web_port_means_no_start() {
    let ca = TestCa::new("test CA");
    let stub = Stub::start(&ca, UPSTREAM_NAME).await;
    let holder = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let taken = holder.local_addr().unwrap();
    let dir = TempDir::new("web-required");
    certs::init(dir.path()).unwrap();
    let (log, _lines) = Log::capturing();
    let config = Config {
        listen: "127.0.0.1:0".parse().unwrap(),
        listen_web: Some(taken),
        web_required: true,
        upstream: test_upstream(answers(stub.addr.ip()), stub.addr.port(), None, ca.roots()),
        identity: Identity::load(dir.path()).unwrap(),
        timeouts: Timeouts::default(),
    };
    let refused = Bridge::bind(config, Arc::new(log))
        .await
        .err()
        .expect("started without its 443 listener");
    assert!(
        refused.contains("starts only with BOTH listeners up"),
        "{refused}"
    );
    drop(holder);
}

/// 443 held by something else: said once, and 9443 serves on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_web_port_that_is_taken_does_not_stop_the_bridge() {
    let ca = TestCa::new("test CA");
    let mut stub = Stub::start(&ca, UPSTREAM_NAME).await;
    let holder = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let taken = holder.local_addr().unwrap();
    let upstream = test_upstream(answers(stub.addr.ip()), stub.addr.port(), None, ca.roots());
    let mut bridge = Running::launch(upstream, Some(taken), Timeouts::default()).await;
    let line = bridge.line_with(" listener=443 not started").await;
    assert!(
        line.contains(&format!("cannot listen on {taken}: ")),
        "{line}"
    );
    assert!(line.contains("9443 serves on"), "{line}");
    assert_eq!(bridge.web_addr, None);

    let config = client(TLS13_ONLY, ca.roots(), &[b"h2"]);
    let tls = handshake(tcp(bridge.addr).await, config, UPSTREAM_NAME)
        .await
        .expect("9443 still serves");
    stub.next_session().await;
    close(echo_through(tls, b"ok").await).await;
    drop(holder);
}
