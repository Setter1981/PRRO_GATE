//! The modes, switched through the control port, over real loopback sockets: a fake server
//! upstream, the test as the client (the gateway).

mod common;

use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

use common::*;

/// A refused connection must fail at least this fast (a TLS client's own timeouts are tens of
/// seconds; the relay itself closes in milliseconds).
const FAST: Duration = Duration::from_secs(5);

fn assert_counters(relay: &link_relay::relay::Relay, expected: &[(&str, u64)]) {
    let json = status(relay);
    for (key, value) in expected {
        assert_eq!(num(&json, key), Some(*value), "{key} in {json}");
    }
}

#[test]
fn pass_relays_every_byte_both_ways_in_order() {
    let server = FakeServer::start();
    let relay = start_relay(&server);
    let (mut c, mut up) = connect(&relay, &server);
    let mut rng = Rng::new(1);
    let mut total = 0u64;
    for size in [1usize, 2, 1_000, 16_383, 16_384, 16_385, 65_536, 1 << 20] {
        let c2s = rng.bytes(size);
        let s2c = rng.bytes(size);
        let seed = rng.next_u64();
        let writers = [
            (c.try_clone().unwrap(), c2s.clone()),
            (up.try_clone().unwrap(), s2c.clone()),
        ]
        .map(|(mut stream, data)| {
            thread::spawn(move || {
                let mut rng = Rng::new(seed);
                write_in_pieces(&mut stream, &data, &mut rng, 64 * 1024);
            })
        });
        let what = format!("{size} bytes");
        assert_same(
            &read_exact(&mut up, size),
            &c2s,
            &format!("client -> server, {what}"),
        );
        assert_same(
            &read_exact(&mut c, size),
            &s2c,
            &format!("server -> client, {what}"),
        );
        for writer in writers {
            writer.join().unwrap();
        }
        total += size as u64;
        assert_counters(&relay, &[("bytes_c2s", total), ("bytes_s2c", total)]);
    }
    assert_counters(
        &relay,
        &[
            ("accepted", 1),
            ("open_connections", 1),
            ("dropped_c2s", 0),
            ("dropped_s2c", 0),
        ],
    );
}

#[test]
fn cut_closes_open_connections_at_once_and_new_ones_fail_fast() {
    let server = FakeServer::start();
    let relay = start_relay(&server);
    let (mut c1, mut up1) = connect(&relay, &server);
    let (mut c2, mut up2) = connect(&relay, &server);
    ping(&mut c1, &mut up1);
    ping(&mut c2, &mut up2);

    let answer = set(&relay, "cut");
    assert_eq!(num(&answer, "closed_connections"), Some(2), "{answer}");
    assert_closed(&mut c1, "client 1 under cut");
    assert_closed(&mut up1, "server side 1 under cut");
    assert_closed(&mut c2, "client 2 under cut");
    assert_closed(&mut up2, "server side 2 under cut");

    // A new connection fails fast: accepted and closed at once (a refusal would do as well).
    let started = Instant::now();
    if let Ok(mut late) = TcpStream::connect(relay.listen_addr()) {
        late.set_read_timeout(Some(DEADLINE)).unwrap();
        assert_closed(&mut late, "a client connecting under cut");
    }
    let took = started.elapsed();
    assert!(took < FAST, "a connection under cut took {took:?} to fail");
    // ... and nothing was connected upstream for it.
    wait_counter(&relay, "accepted", 1);
    assert!(
        server.try_accept(QUIET).is_none(),
        "the relay connected upstream under cut"
    );
    let json = status(&relay);
    assert_eq!(text(&json, "mode").as_deref(), Some("cut"), "{json}");
    assert_eq!(num(&json, "open_connections"), Some(0), "{json}");

    // The cable is back.
    set(&relay, "pass");
    let (mut c3, mut up3) = connect(&relay, &server);
    ping(&mut c3, &mut up3);
}

/// A client connecting now is accepted and closed at once (a refusal would do as well), fast.
fn assert_refused_fast(relay: &link_relay::relay::Relay, what: &str) {
    let started = Instant::now();
    if let Ok(mut late) = TcpStream::connect(relay.listen_addr()) {
        late.set_read_timeout(Some(DEADLINE)).unwrap();
        assert_closed(&mut late, what);
    }
    let took = started.elapsed();
    assert!(took < FAST, "{what}: took {took:?} to fail");
}

/// The rehearsal case: the gateway's long-lived connection is open when the mode is set; the
/// next connections (the gateway's own connection check) must reach the server; every later
/// one (the send's new connection) must fail at once.
#[test]
fn cut_after_closes_open_connections_lets_the_next_n_through_then_cuts() {
    let server = FakeServer::start();
    let relay = start_relay(&server);
    let (mut open, mut open_up) = connect(&relay, &server);
    ping(&mut open, &mut open_up);

    let answer = set(&relay, "cut-after 2");
    assert_eq!(
        text(&answer, "mode").as_deref(),
        Some("cut-after"),
        "{answer}"
    );
    assert_eq!(num(&answer, "remaining"), Some(2), "{answer}");
    assert_eq!(num(&answer, "closed_connections"), Some(1), "{answer}");
    assert_eq!(text(&answer, "was").as_deref(), Some("pass"), "{answer}");
    assert_closed(&mut open, "the client open at the switch");
    assert_closed(&mut open_up, "its server side");
    assert_counters(
        &relay,
        &[("remaining", 2), ("accepted", 0), ("open_connections", 0)],
    );

    // The next two are connected upstream and relayed untouched; each accepted one takes one.
    let (mut first, mut first_up) = connect(&relay, &server);
    ping(&mut first, &mut first_up);
    assert_counters(&relay, &[("remaining", 1), ("accepted", 1)]);
    // Bytes and control commands are not connections: they take nothing.
    let mut rng = Rng::new(21);
    let data = rng.bytes(100_000);
    first.write_all(&data).unwrap();
    assert_same(
        &read_exact(&mut first_up, data.len()),
        &data,
        "client -> server on a connection let through",
    );
    for _ in 0..3 {
        status(&relay);
    }
    assert_counters(&relay, &[("remaining", 1), ("accepted", 1)]);
    let (mut second, mut second_up) = connect(&relay, &server);
    ping(&mut second, &mut second_up);
    assert_counters(
        &relay,
        &[("remaining", 0), ("accepted", 2), ("open_connections", 2)],
    );

    // Every later one: accepted and closed at once, nothing connected upstream for it.
    assert_refused_fast(&relay, "a third client under cut-after 2");
    assert_refused_fast(&relay, "a fourth client under cut-after 2");
    wait_counter(&relay, "accepted", 4);
    assert!(
        server.try_accept(QUIET).is_none(),
        "the relay connected upstream once the count was used up"
    );
    // The two let through carry on, both ways.
    ping(&mut first, &mut first_up);
    ping(&mut second, &mut second_up);
    let json = status(&relay);
    assert_eq!(text(&json, "mode").as_deref(), Some("cut-after"), "{json}");
    assert_eq!(num(&json, "remaining"), Some(0), "{json}");
    assert_eq!(num(&json, "open_connections"), Some(2), "{json}");
}

#[test]
fn pass_ends_cut_after_and_a_new_cut_after_counts_from_its_own_number() {
    let server = FakeServer::start();
    let relay = start_relay(&server);
    let json = status(&relay);
    assert!(json.contains("\"remaining\":null"), "{json}");
    set(&relay, "cut-after 2");
    let (mut a, mut a_up) = connect(&relay, &server);
    ping(&mut a, &mut a_up);
    assert_counters(&relay, &[("remaining", 1)]);

    // `pass` ends it: no count any more, every new connection relayed; the one let through
    // carries on.
    let answer = set(&relay, "pass");
    assert_eq!(
        text(&answer, "was").as_deref(),
        Some("cut-after (1 left)"),
        "{answer}"
    );
    assert_eq!(num(&answer, "closed_connections"), Some(0), "{answer}");
    assert!(answer.contains("\"remaining\":null"), "{answer}");
    let json = status(&relay);
    assert_eq!(text(&json, "mode").as_deref(), Some("pass"), "{json}");
    assert!(json.contains("\"remaining\":null"), "{json}");
    let mut relayed = Vec::new();
    for _ in 0..3 {
        let (mut c, mut up) = connect(&relay, &server);
        ping(&mut c, &mut up);
        relayed.push((c, up));
    }
    ping(&mut a, &mut a_up);
    assert_counters(&relay, &[("accepted", 3), ("open_connections", 4)]);

    // A new `cut-after` counts from its own number, whatever an earlier one had left.
    let answer = set(&relay, "cut-after 2");
    assert_eq!(num(&answer, "closed_connections"), Some(4), "{answer}");
    let (mut b, mut b_up) = connect(&relay, &server);
    ping(&mut b, &mut b_up);
    assert_counters(&relay, &[("remaining", 1)]);
    let answer = set(&relay, "cut-after 3");
    assert_eq!(num(&answer, "remaining"), Some(3), "{answer}");
    assert_eq!(
        text(&answer, "was").as_deref(),
        Some("cut-after (1 left)"),
        "{answer}"
    );
    assert_eq!(num(&answer, "closed_connections"), Some(1), "{answer}");
    assert_closed(&mut b, "the client let through by the earlier cut-after");
    for i in 1..=3 {
        let (mut c, mut up) = connect(&relay, &server);
        ping(&mut c, &mut up);
        assert_counters(&relay, &[("remaining", 3 - i), ("accepted", i)]);
        relayed.push((c, up));
    }
    assert_refused_fast(&relay, "a fourth client under cut-after 3");
    assert!(
        server.try_accept(QUIET).is_none(),
        "the relay connected upstream past the count"
    );

    // Refused commands change nothing.
    for bad in ["cut-after", "cut-after 0", "cut-after 1001", "cut-after x"] {
        let answer = ctl(&relay, bad);
        assert!(
            answer.starts_with("{\"ok\":false,\"error\":"),
            "{bad:?}: {answer}"
        );
    }
    assert_counters(&relay, &[("remaining", 0), ("accepted", 4)]);
}

#[test]
fn mute_answers_relays_requests_and_swallows_answers_on_open_and_new_connections() {
    let server = FakeServer::start();
    let relay = start_relay(&server);
    let (mut c, mut up) = connect(&relay, &server);
    ping(&mut c, &mut up);
    let answer = set(&relay, "mute-answers");
    assert_eq!(num(&answer, "closed_connections"), Some(0), "{answer}");
    assert_eq!(text(&answer, "was").as_deref(), Some("pass"), "{answer}");
    let mut rng = Rng::new(3);

    // The request reaches the server, every byte of it.
    let request = rng.bytes(3_000);
    c.write_all(&request).unwrap();
    assert_same(
        &read_exact(&mut up, 3_000),
        &request,
        "the request at the server",
    );
    // The answer is read and thrown away; the connection stays open.
    let reply = rng.bytes(5_000);
    up.write_all(&reply).unwrap();
    wait_counter(&relay, "dropped_s2c", 5_000);
    assert_silent(&mut c, "the client under mute-answers");
    // Still open: another request goes through.
    c.write_all(b"again").unwrap();
    assert_eq!(read_exact(&mut up, 5), b"again");
    assert_counters(
        &relay,
        &[
            ("accepted", 0),
            ("open_connections", 1),
            ("open_with_dropped_bytes", 1),
            ("bytes_c2s", 3_005),
            ("bytes_s2c", 0),
            ("dropped_c2s", 0),
            ("dropped_s2c", 5_000),
        ],
    );

    // A new connection is connected upstream, under the same rule.
    let (mut c2, mut up2) = connect(&relay, &server);
    c2.write_all(b"new request").unwrap();
    assert_eq!(read_exact(&mut up2, 11), b"new request");
    up2.write_all(b"lost").unwrap();
    wait_counter(&relay, "dropped_s2c", 5_004);
    assert_silent(&mut c2, "a new client under mute-answers");
    assert_counters(
        &relay,
        &[
            ("accepted", 1),
            ("open_connections", 2),
            ("open_with_dropped_bytes", 2),
            ("bytes_c2s", 3_016),
            ("bytes_s2c", 0),
            ("dropped_c2s", 0),
        ],
    );
}

#[test]
fn mute_requests_swallows_requests_and_relays_answers() {
    let server = FakeServer::start();
    let relay = start_relay(&server);
    let (mut c, mut up) = connect(&relay, &server);
    ping(&mut c, &mut up);
    set(&relay, "mute-requests");
    let mut rng = Rng::new(4);

    let request = rng.bytes(3_000);
    c.write_all(&request).unwrap();
    wait_counter(&relay, "dropped_c2s", 3_000);
    assert_silent(&mut up, "the server under mute-requests");
    let reply = rng.bytes(5_000);
    up.write_all(&reply).unwrap();
    assert_same(
        &read_exact(&mut c, 5_000),
        &reply,
        "the answer at the client",
    );
    assert_counters(
        &relay,
        &[
            ("open_connections", 1),
            ("open_with_dropped_bytes", 1),
            ("bytes_c2s", 0),
            ("bytes_s2c", 5_000),
            ("dropped_c2s", 3_000),
            ("dropped_s2c", 0),
        ],
    );

    let (mut c2, mut up2) = connect(&relay, &server);
    c2.write_all(b"lost request").unwrap();
    wait_counter(&relay, "dropped_c2s", 3_012);
    assert_silent(
        &mut up2,
        "the server side of a new connection under mute-requests",
    );
    up2.write_all(b"answer").unwrap();
    assert_eq!(read_exact(&mut c2, 6), b"answer");

    // Leaving the mute for any other mode (here: a delay) closes both: they dropped bytes.
    let answer = set(&relay, "delay 100");
    assert_eq!(num(&answer, "closed_connections"), Some(2), "{answer}");
    assert_closed(&mut c, "client 1 after mute-requests");
    assert_closed(&mut up, "server side 1 after mute-requests");
    assert_closed(&mut c2, "client 2 after mute-requests");
    assert_closed(&mut up2, "server side 2 after mute-requests");
}

#[test]
fn hold_swallows_both_ways_keeps_connections_open_and_connects_nothing_new() {
    let server = FakeServer::start();
    let relay = start_relay(&server);
    // `a` will lose bytes during the hold; `b` stays idle through it.
    let (mut a, mut a_up) = connect(&relay, &server);
    let (mut b, mut b_up) = connect(&relay, &server);
    ping(&mut a, &mut a_up);
    ping(&mut b, &mut b_up);
    set(&relay, "hold");

    a.write_all(&[7u8; 1_000]).unwrap();
    wait_counter(&relay, "dropped_c2s", 1_000);
    assert_silent(&mut a_up, "the server under hold");
    a_up.write_all(&[8u8; 2_000]).unwrap();
    wait_counter(&relay, "dropped_s2c", 2_000);
    assert_silent(&mut a, "the client under hold");

    // A new client is accepted, nothing is connected upstream, nothing answers it.
    let mut late = client(&relay);
    wait_counter(&relay, "accepted", 1);
    late.write_all(b"client hello").unwrap();
    wait_counter(&relay, "dropped_c2s", 1_012);
    assert_silent(&mut late, "a client accepted under hold");
    assert!(
        server.try_accept(QUIET).is_none(),
        "the relay connected upstream under hold"
    );
    assert_counters(
        &relay,
        &[
            ("open_connections", 3),
            ("open_with_dropped_bytes", 2),
            ("bytes_c2s", 0),
            ("bytes_s2c", 0),
        ],
    );

    // The hold ends: the connection that lost bytes and the one without an upstream are
    // closed; the idle one carries on.
    let answer = set(&relay, "pass");
    assert_eq!(num(&answer, "closed_connections"), Some(2), "{answer}");
    assert_closed(&mut a, "the client that lost bytes in the hold");
    assert_closed(&mut a_up, "the server side of it");
    assert_closed(&mut late, "the client accepted during the hold");
    ping(&mut b, &mut b_up);
    assert_counters(&relay, &[("open_connections", 1)]);
}

#[test]
fn leaving_a_mute_closes_the_connection_that_dropped_bytes_and_keeps_the_one_that_did_not() {
    let server = FakeServer::start();
    let relay = start_relay(&server);
    let (mut lost, mut lost_up) = connect(&relay, &server);
    let (mut kept, mut kept_up) = connect(&relay, &server);
    ping(&mut lost, &mut lost_up);
    ping(&mut kept, &mut kept_up);
    set(&relay, "mute-answers");

    // `lost`: the request goes through, the answer is swallowed.
    lost.write_all(b"request-1").unwrap();
    assert_eq!(read_exact(&mut lost_up, 9), b"request-1");
    lost_up.write_all(b"answer-1").unwrap();
    wait_counter(&relay, "dropped_s2c", 8);
    // `kept`: the request goes through; no answer yet, so nothing of it was dropped.
    kept.write_all(b"request-2").unwrap();
    assert_eq!(read_exact(&mut kept_up, 9), b"request-2");
    assert_counters(&relay, &[("open_with_dropped_bytes", 1)]);

    let answer = set(&relay, "pass");
    assert_eq!(num(&answer, "closed_connections"), Some(1), "{answer}");
    assert_closed(&mut lost, "the client whose answer was dropped");
    assert_closed(&mut lost_up, "the server side of it");
    // The other one lost nothing: its answer comes now, and it goes on both ways.
    kept_up.write_all(b"answer-2").unwrap();
    assert_eq!(read_exact(&mut kept, 8), b"answer-2");
    ping(&mut kept, &mut kept_up);
    assert_counters(
        &relay,
        &[("open_connections", 1), ("open_with_dropped_bytes", 0)],
    );
}

/// Windows CI (2026-12-13): a close that relied on `shutdown()` never reached the SERVER side
/// (its read timed out; the client side saw the end). With `shutdown()` turned off — a
/// platform where it shows nothing — every close must still reach BOTH peers, by the sockets
/// being closed: leaving a mute, leaving the hold, `cut`, the stop.
#[test]
fn every_close_reaches_both_peers_even_when_shutdown_signals_nothing() {
    let server = FakeServer::start();
    let relay = start_relay_with(&server, |config| config.close_without_shutdown = true);
    let (mut lost, mut lost_up) = connect(&relay, &server);
    let (mut held, mut held_up) = connect(&relay, &server);
    let (mut cut, mut cut_up) = connect(&relay, &server);
    ping(&mut lost, &mut lost_up);
    ping(&mut held, &mut held_up);
    ping(&mut cut, &mut cut_up);

    // Leaving a mute closes the connection whose answer was dropped.
    set(&relay, "mute-answers");
    lost_up.write_all(b"answer").unwrap();
    wait_counter(&relay, "dropped_s2c", 6);
    let answer = set(&relay, "pass");
    assert_eq!(num(&answer, "closed_connections"), Some(1), "{answer}");
    assert_closed(&mut lost, "the client, leaving the mute");
    assert_closed(&mut lost_up, "the server side, leaving the mute");

    // Leaving the hold closes the connection that lost a request and the one accepted
    // without an upstream.
    set(&relay, "hold");
    held.write_all(b"request").unwrap();
    wait_counter(&relay, "dropped_c2s", 7);
    let mut late = client(&relay);
    wait_counter(&relay, "accepted", 1);
    let answer = set(&relay, "pass");
    assert_eq!(num(&answer, "closed_connections"), Some(2), "{answer}");
    assert_closed(&mut held, "the client, leaving the hold");
    assert_closed(&mut held_up, "the server side, leaving the hold");
    assert_closed(&mut late, "the client accepted during the hold");

    // Cut.
    let answer = set(&relay, "cut");
    assert_eq!(num(&answer, "closed_connections"), Some(1), "{answer}");
    assert_closed(&mut cut, "the client under cut");
    assert_closed(&mut cut_up, "the server side under cut");

    // The stop.
    set(&relay, "pass");
    let (mut last, mut last_up) = connect(&relay, &server);
    ping(&mut last, &mut last_up);
    let report = relay.stop();
    assert!(
        report.connections_closed && report.listeners_closed,
        "{report:?}"
    );
    assert_closed(&mut last, "the client at the stop");
    assert_closed(&mut last_up, "the server side at the stop");
}

const RECORD: usize = 32;

/// A numbered record: the index, then the tag.
fn record(i: usize, tag: u8) -> Vec<u8> {
    let mut bytes = vec![tag; RECORD];
    bytes[..8].copy_from_slice(&(i as u64).to_le_bytes());
    bytes
}

#[test]
fn delay_passes_everything_in_order_and_nothing_before_the_delay() {
    const RECORDS: usize = 40;
    let server = FakeServer::start();
    let relay = start_relay(&server);
    let (mut c, mut up) = connect(&relay, &server);
    ping(&mut c, &mut up);
    let delay = Duration::from_millis(400);
    let answer = set(&relay, "delay 400");
    assert_eq!(num(&answer, "delay_ms"), Some(400), "{answer}");

    // Each side reads numbered records and notes when each one was complete...
    let receive = |mut stream: TcpStream, tag: u8| {
        thread::spawn(move || {
            (0..RECORDS)
                .map(|i| {
                    let got = read_exact(&mut stream, RECORD);
                    assert_eq!(
                        got,
                        record(i, tag),
                        "record {i}: out of order, lost or altered"
                    );
                    Instant::now()
                })
                .collect::<Vec<_>>()
        })
    };
    // ... and the other side sends them in bursts, noting when each was handed to the socket.
    let send = |mut stream: TcpStream, tag: u8| {
        thread::spawn(move || {
            let mut sent = Vec::with_capacity(RECORDS);
            for i in 0..RECORDS {
                sent.push(Instant::now());
                stream.write_all(&record(i, tag)).unwrap();
                if i % 8 == 7 {
                    thread::sleep(Duration::from_millis(20));
                }
            }
            sent
        })
    };
    let at_server = receive(up.try_clone().unwrap(), b'q');
    let at_client = receive(c.try_clone().unwrap(), b'a');
    let sent_c2s = send(c.try_clone().unwrap(), b'q').join().unwrap();
    let sent_s2c = send(up.try_clone().unwrap(), b'a').join().unwrap();
    let at_server = at_server.join().expect("client -> server records");
    let at_client = at_client.join().expect("server -> client records");

    for (dir, sent, arrived) in [
        ("client -> server", &sent_c2s, &at_server),
        ("server -> client", &sent_s2c, &at_client),
    ] {
        for (i, (sent, arrived)) in sent.iter().zip(arrived).enumerate() {
            let after = arrived.duration_since(*sent);
            assert!(
                after >= delay,
                "{dir} record {i} arrived {after:?} after it was sent: earlier than the delay"
            );
        }
    }
    let all = (RECORDS * RECORD) as u64;
    assert_counters(
        &relay,
        &[
            ("bytes_c2s", all),
            ("bytes_s2c", all),
            ("dropped_c2s", 0),
            ("dropped_s2c", 0),
        ],
    );
}

#[test]
fn pass_delay_pass_while_data_flows_loses_and_duplicates_nothing() {
    const PHASE: usize = 256 * 1024;
    let server = FakeServer::start();
    let relay = start_relay(&server);
    let (mut c, mut up) = connect(&relay, &server);
    ping(&mut c, &mut up);
    let mut rng = Rng::new(8);
    let c2s = rng.bytes(3 * PHASE);
    let s2c = rng.bytes(3 * PHASE);

    let reader = |mut stream: TcpStream, len: usize, progress: Arc<AtomicUsize>| {
        thread::spawn(move || {
            let mut got = Vec::with_capacity(len);
            let mut buffer = vec![0u8; 64 * 1024];
            while got.len() < len {
                let want = (len - got.len()).min(buffer.len());
                let count = stream.read(&mut buffer[..want]).expect("read");
                assert!(
                    count > 0,
                    "the stream ended after {} of {len} bytes",
                    got.len()
                );
                got.extend_from_slice(&buffer[..count]);
                progress.store(got.len(), Ordering::SeqCst);
            }
            got
        })
    };
    let to_server = Arc::new(AtomicUsize::new(0));
    let to_client = Arc::new(AtomicUsize::new(0));
    let at_server = reader(up.try_clone().unwrap(), c2s.len(), Arc::clone(&to_server));
    let at_client = reader(c.try_clone().unwrap(), s2c.len(), Arc::clone(&to_client));

    // The writers write three phases each; between phases the test changes the mode.
    let barrier = Arc::new(Barrier::new(3));
    let writer = |mut stream: TcpStream, data: Vec<u8>, seed: u64| {
        let barrier = Arc::clone(&barrier);
        thread::spawn(move || {
            let mut rng = Rng::new(seed);
            for phase in data.chunks(PHASE) {
                write_in_pieces(&mut stream, phase, &mut rng, 8 * 1024);
                barrier.wait(); // this phase is written
                barrier.wait(); // the mode was changed: go on
            }
        })
    };
    let writers = [
        writer(c.try_clone().unwrap(), c2s.clone(), 1),
        writer(up.try_clone().unwrap(), s2c.clone(), 2),
    ];
    // Phase 1 written under `pass` (possibly still on its way).
    barrier.wait();
    set(&relay, "delay 1000");
    barrier.wait();
    // Phase 2 written under the delay: held for 1 s after it was read. Back to `pass` NOW,
    // while it is held: phase 3, written under `pass`, must still come after it.
    barrier.wait();
    for (progress, what) in [
        (&to_server, "client -> server"),
        (&to_client, "server -> client"),
    ] {
        let arrived = progress.load(Ordering::SeqCst);
        assert!(
            arrived <= PHASE,
            "{what}: {arrived} bytes arrived before the switch; phase 2 was not held"
        );
    }
    set(&relay, "pass");
    barrier.wait();
    // Phase 3.
    barrier.wait();
    barrier.wait();
    for writer in writers {
        writer.join().unwrap();
    }
    assert_same(&at_server.join().unwrap(), &c2s, "client -> server");
    assert_same(&at_client.join().unwrap(), &s2c, "server -> client");
}

#[test]
fn status_reports_the_mode_since_when_and_exact_counters() {
    let server = FakeServer::start();
    let relay = start_relay(&server);
    let json = status(&relay);
    assert!(json.starts_with("{\"ok\":true,"), "{json}");
    assert!(!json.contains('\n'), "{json}");
    assert_eq!(text(&json, "mode").as_deref(), Some("pass"), "{json}");
    assert!(json.contains("\"delay_ms\":null"), "{json}");
    let since = text(&json, "since").unwrap();
    assert!(is_utc_millis(&since), "{since}");
    assert_eq!(text(&json, "upstream").as_deref(), Some(UPSTREAM_NAME));
    let zero = [
        "open_connections",
        "open_with_dropped_bytes",
        "accepted",
        "bytes_c2s",
        "bytes_s2c",
        "dropped_c2s",
        "dropped_s2c",
    ];
    for key in zero {
        assert_eq!(num(&json, key), Some(0), "{key} in {json}");
    }

    let (mut c, mut up) = connect(&relay, &server);
    ping(&mut c, &mut up);
    assert_counters(
        &relay,
        &[
            ("accepted", 1),
            ("open_connections", 1),
            ("bytes_c2s", 4),
            ("bytes_s2c", 4),
        ],
    );

    let answer = set(&relay, "delay 250");
    assert_eq!(text(&answer, "mode").as_deref(), Some("delay"), "{answer}");
    assert_eq!(num(&answer, "delay_ms"), Some(250), "{answer}");
    assert_eq!(text(&answer, "was").as_deref(), Some("pass"), "{answer}");
    assert_eq!(num(&answer, "closed_connections"), Some(0), "{answer}");
    let json = status(&relay);
    assert_eq!(text(&json, "mode").as_deref(), Some("delay"), "{json}");
    assert_eq!(num(&json, "delay_ms"), Some(250), "{json}");
    let since_change = text(&json, "since").unwrap();
    assert!(is_utc_millis(&since_change), "{since_change}");
    assert!(since_change >= since, "{since_change} < {since}");
    // The counters start again with the mode; open connections are not a counter.
    assert_counters(
        &relay,
        &[
            ("accepted", 0),
            ("bytes_c2s", 0),
            ("bytes_s2c", 0),
            ("open_connections", 1),
        ],
    );

    // Refused commands change nothing.
    for bad in [
        "bogus", "", "delay", "delay 0", "delay x", "pass now", "STATUS",
    ] {
        let answer = ctl(&relay, bad);
        assert!(
            answer.starts_with("{\"ok\":false,\"error\":"),
            "{bad:?}: {answer}"
        );
    }
    let json = status(&relay);
    assert_eq!(text(&json, "mode").as_deref(), Some("delay"), "{json}");
    assert_eq!(text(&json, "since"), Some(since_change), "{json}");
}

#[test]
fn stop_closes_every_connection_and_both_listeners() {
    let server = FakeServer::start();
    let relay = start_relay(&server);
    let (mut c, mut up) = connect(&relay, &server);
    ping(&mut c, &mut up);
    set(&relay, "mute-answers");
    let control = relay.control_addr();
    let report = relay.stop();
    assert!(
        report.connections_closed && report.listeners_closed,
        "{report:?}"
    );
    assert_closed(&mut c, "the client at the stop");
    assert_closed(&mut up, "the server side at the stop");
    assert!(
        link_relay::control::send(control, "status", Duration::from_secs(3)).is_err(),
        "the control port still answers after the stop"
    );
}
