//! A send that failed while the connection to the tax service was being OPENED never left:
//! not one byte of the request was written. The transport says so in its evidence
//! (`NoResponse { LocalHandshakeFailure }`), minted from tonic's own connect-failure error
//! (`grpc::failed_before_request_written`). A failure after the request was written stays
//! ambiguous (`CallFailedWithoutTrustedDpsEnvelope`) — bytes may have reached the server.
//!
//! Also the reachability probe of an `https` address: it counts a connection only once the TLS
//! handshake has completed, so a relay that accepts TCP and closes it (the rehearsal of
//! 2026-12-14) is an outage, not the tax service.
//!
//! Real sockets on 127.0.0.1, the real `GrpcDpsChannel`; no tax service is contacted.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use prro::services::offline_sync::auto_entry::{DpsReachability, TcpReachability};
use prro::transports::dps::dto::{CheckEnvelope, DpsCheckType};
use prro::transports::dps::error::CodeRequestFailure;
use prro::transports::dps::{DpsChannel, DpsError, GrpcDpsChannel, RawSendReplyKind};
use prro_domain::delivery::NoResponseCause;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const MARKER: &[u8] = b"UNSENT-PROBE-MARKER-7f3a9c";

fn envelope() -> CheckEnvelope {
    CheckEnvelope {
        rro_fn: "4000000023".into(),
        date_time: 1_765_000_000,
        check_sign: MARKER.to_vec(),
        local_number: 7,
        check_type: DpsCheckType::Chk,
        id_offline: String::new(),
        id_cancel: String::new(),
    }
}

/// A port nothing listens on (bound, never listening, held until the process exits).
async fn closed_port() -> SocketAddr {
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.set_reuseaddr(true).unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let addr = socket.local_addr().unwrap();
    std::mem::forget(socket);
    addr
}

/// A link relay in the mode seen at the rehearsal: it accepts every TCP connection and closes it
/// at once. Returns its address and how many connections it has accepted.
async fn accept_and_close_relay() -> (SocketAddr, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let accepted = Arc::new(AtomicUsize::new(0));
    let counter = accepted.clone();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            counter.fetch_add(1, Ordering::SeqCst);
            drop(stream);
        }
    });
    (addr, accepted)
}

/// A server that reads what the client writes until the request's own bytes (`MARKER`, carried
/// uncompressed in the gRPC message) have arrived — the request WAS written — and only then
/// closes the connection without answering.
async fn close_after_the_request_arrived() -> (SocketAddr, Arc<AtomicBool>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let saw_request = Arc::new(AtomicBool::new(false));
    let flag = saw_request.clone();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let flag = flag.clone();
            tokio::spawn(async move {
                // An empty HTTP/2 SETTINGS frame, so the client has nothing to wait for.
                let _ = stream.write_all(&[0, 0, 0, 4, 0, 0, 0, 0, 0]).await;
                let mut seen = Vec::new();
                let mut buf = [0u8; 4096];
                loop {
                    match stream.read(&mut buf).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => seen.extend_from_slice(&buf[..n]),
                    }
                    if seen.windows(MARKER.len()).any(|w| w == MARKER) {
                        flag.store(true, Ordering::SeqCst);
                        return; // drops the stream: closed after the request, no answer
                    }
                }
            });
        }
    });
    (addr, saw_request)
}

fn cause_of(kind: RawSendReplyKind<'_>) -> NoResponseCause {
    match kind {
        RawSendReplyKind::NoResponse { cause } => cause,
        other => panic!("expected a NoResponse observation, got {other:?}"),
    }
}

#[tokio::test]
async fn a_refused_connection_is_a_send_that_never_left() {
    let closed = closed_port().await;
    let channel =
        GrpcDpsChannel::connect_lazy(&format!("http://{closed}"), Duration::from_secs(5)).unwrap();

    let (legacy, observation) = channel.send_chk_observed(envelope()).await;

    assert!(
        matches!(legacy, Err(DpsError::Transport(_))),
        "the legacy result is unchanged: {legacy:?}"
    );
    assert_eq!(
        cause_of(observation.evidence().kind()),
        NoResponseCause::LocalHandshakeFailure
    );
}

#[tokio::test]
async fn a_relay_that_closes_during_the_tls_handshake_is_a_send_that_never_left() {
    let (relay, accepted) = accept_and_close_relay().await;
    let channel =
        GrpcDpsChannel::connect_lazy(&format!("https://{relay}"), Duration::from_secs(5)).unwrap();

    let (legacy, observation) = channel.send_chk_observed(envelope()).await;

    assert!(
        accepted.load(Ordering::SeqCst) >= 1,
        "the relay was reached"
    );
    assert!(matches!(legacy, Err(DpsError::Transport(_))), "{legacy:?}");
    assert_eq!(
        cause_of(observation.evidence().kind()),
        NoResponseCause::LocalHandshakeFailure
    );
}

#[tokio::test]
async fn a_connection_that_dies_after_the_request_was_written_stays_ambiguous() {
    let (server, saw_request) = close_after_the_request_arrived().await;
    let channel =
        GrpcDpsChannel::connect_lazy(&format!("http://{server}"), Duration::from_secs(5)).unwrap();

    let (legacy, observation) = channel.send_chk_observed(envelope()).await;

    assert!(
        saw_request.load(Ordering::SeqCst),
        "the request's bytes reached the server before it closed"
    );
    assert!(legacy.is_err(), "{legacy:?}");
    assert_eq!(
        cause_of(observation.evidence().kind()),
        NoResponseCause::CallFailedWithoutTrustedDpsEnvelope,
        "bytes may have reached the server: never classified as not sent"
    );
}

/// The request for offline codes tells the same two apart, by its error alone.
#[tokio::test]
async fn a_code_request_tells_never_left_from_no_answer_too() {
    let closed = closed_port().await;
    let (relay, _) = accept_and_close_relay().await;
    let (server, saw_request) = close_after_the_request_arrived().await;
    let ask = |url: String| async move {
        GrpcDpsChannel::connect_lazy(&url, Duration::from_secs(5))
            .unwrap()
            .ask_offline_codes(envelope())
            .await
            .expect_err("nobody answers")
    };

    for unopened in [format!("http://{closed}"), format!("https://{relay}")] {
        let e = ask(unopened).await;
        assert!(matches!(e, DpsError::NeverLeft(_)), "{e:?}");
        assert_eq!(e.code_request_failure(), CodeRequestFailure::NeverLeft);
    }

    let e = ask(format!("http://{server}")).await;
    assert!(saw_request.load(Ordering::SeqCst));
    assert_eq!(
        e.code_request_failure(),
        CodeRequestFailure::MayHaveBeenTaken,
        "{e:?}"
    );
}

#[tokio::test]
async fn the_probe_of_an_https_address_needs_the_tls_handshake() {
    let (relay, accepted) = accept_and_close_relay().await;
    let closed = closed_port().await;
    let timeout = Duration::from_secs(2);

    // TCP to the relay succeeds; the TLS handshake does not → not reachable.
    let through_relay = TcpReachability::for_endpoint(&format!("https://{relay}")).unwrap();
    assert!(!through_relay.reachable(timeout).await);
    assert!(
        accepted.load(Ordering::SeqCst) >= 1,
        "the probe went to the relay"
    );
    assert!(
        !prro::transports::dps::grpc::connection_opens(&format!("https://{relay}"), timeout).await
    );

    // A refused port is not reachable either.
    let refused = TcpReachability::for_endpoint(&format!("https://{closed}")).unwrap();
    assert!(!refused.reachable(timeout).await);

    // A plain `http` address (in-process test servers) is still a TCP connect.
    let plain = TcpReachability::for_endpoint(&format!("http://{relay}")).unwrap();
    assert!(plain.reachable(timeout).await);
}
