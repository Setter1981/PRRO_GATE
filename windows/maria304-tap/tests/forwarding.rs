//! The tap passes bytes unchanged, in order, one client at a time, and ends connections the
//! way the other side ended them. Real loopback sockets; a fake device and a fake 1C.

mod common;

use std::io::Write;
use std::net::Shutdown;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::*;
use maria304_tap::tap::{Faults, Hooks, ACCEPT_ERRORS_BEFORE_REBIND};

#[test]
fn bytes_pass_unchanged_both_ways_for_any_chunking_and_the_spool_holds_exactly_them() {
    let spool = tempfile::tempdir().unwrap();
    let device = FakeDevice::start();
    let (tap, addr) = start_tap(&device.addr.to_string(), spool.path(), Hooks::default());
    // The largest piece each side writes at once: single bytes, small, MTU-ish, whole.
    let shapes: [(u64, usize, usize); 5] = [
        (1, 1, 3_000),
        (2, 7, 20_000),
        (3, 64, 40_000),
        (4, 1_500, 60_000),
        (5, 60_000, 60_000),
    ];
    let mut sent = Vec::new();
    for (seed, max_piece, len) in shapes {
        let mut rng = Rng::new(seed);
        let up = rng.bytes(len);
        let down = rng.bytes(len / 2 + 1);
        let mut one_c = client(addr);
        let mut dev = device.accept();

        let device_side = {
            let down = down.clone();
            let mut dev = dev.try_clone().unwrap();
            std::thread::spawn(move || {
                let mut rng = Rng::new(seed + 100);
                write_in_pieces(&mut dev, &down, &mut rng, max_piece);
                dev.shutdown(Shutdown::Write).unwrap();
            })
        };
        let client_side = {
            let up = up.clone();
            let mut one_c = one_c.try_clone().unwrap();
            std::thread::spawn(move || {
                let mut rng = Rng::new(seed + 200);
                write_in_pieces(&mut one_c, &up, &mut rng, max_piece);
                one_c.shutdown(Shutdown::Write).unwrap();
            })
        };
        let device_got = read_to_end(&mut dev);
        let client_got = read_to_end(&mut one_c);
        device_side.join().unwrap();
        client_side.join().unwrap();
        assert!(device_got == up, "1C -> device changed (seed {seed})");
        assert!(client_got == down, "device -> 1C changed (seed {seed})");
        assert!(tap.wait_idle(DEADLINE), "the connection did not end");
        sent.push((up, down));
    }
    let stats = tap.stats();
    let report = tap.stop();
    assert!(report.spool_flushed && report.session_closed && report.accept_ended);
    assert_eq!(stats.records_dropped, 0);

    let lines = spool_lines(spool.path());
    let conns = byte_conns(&lines);
    assert_eq!(conns.len(), sent.len());
    for (conn, (up, down)) in conns.iter().zip(&sent) {
        assert!(
            reassemble(&lines, *conn, "c2d") == *up,
            "spool c2d of {conn}"
        );
        assert!(
            reassemble(&lines, *conn, "d2c") == *down,
            "spool d2c of {conn}"
        );
    }
    assert_eq!(events(&lines, "open").len(), sent.len());
    assert_eq!(events(&lines, "close").len(), sent.len());
}

#[test]
fn a_one_mebibyte_burst_passes_each_way() {
    let spool = tempfile::tempdir().unwrap();
    let device = FakeDevice::start();
    let (tap, addr) = start_tap(&device.addr.to_string(), spool.path(), Hooks::default());
    let mut rng = Rng::new(42);
    let up = rng.bytes(1 << 20);
    let down = rng.bytes(1 << 20);
    let mut one_c = client(addr);
    let mut dev = device.accept();
    let writer_up = {
        let (up, mut one_c) = (up.clone(), one_c.try_clone().unwrap());
        std::thread::spawn(move || {
            one_c.write_all(&up).unwrap();
            one_c.shutdown(Shutdown::Write).unwrap();
        })
    };
    let writer_down = {
        let (down, mut dev) = (down.clone(), dev.try_clone().unwrap());
        std::thread::spawn(move || {
            dev.write_all(&down).unwrap();
            dev.shutdown(Shutdown::Write).unwrap();
        })
    };
    assert!(read_to_end(&mut dev) == up, "1 MiB from 1C arrived changed");
    assert!(
        read_to_end(&mut one_c) == down,
        "1 MiB from the device arrived changed"
    );
    writer_up.join().unwrap();
    writer_down.join().unwrap();
    assert!(tap.wait_idle(DEADLINE));
    let stats = tap.stats();
    assert_eq!(stats.bytes_c2d, 1 << 20);
    assert_eq!(stats.bytes_d2c, 1 << 20);
    tap.stop();
    let lines = spool_lines(spool.path());
    let conn = byte_conns(&lines)[0];
    assert!(reassemble(&lines, conn, "c2d") == up);
    assert!(reassemble(&lines, conn, "d2c") == down);
}

#[test]
fn reads_are_numbered_in_causal_order_an_answer_after_its_request() {
    let spool = tempfile::tempdir().unwrap();
    let device = FakeDevice::start();
    let (tap, addr) = start_tap(&device.addr.to_string(), spool.path(), Hooks::default());
    let mut rng = Rng::new(7);
    let requests: Vec<Vec<u8>> = (0..60)
        .map(|_| {
            let len = 5 + rng.below(300);
            rng.bytes(len)
        })
        .collect();
    let answers: Vec<Vec<u8>> = (0..60)
        .map(|_| {
            let len = 5 + rng.below(300);
            rng.bytes(len)
        })
        .collect();
    let mut one_c = client(addr);
    let mut dev = device.accept();
    for (request, answer) in requests.iter().zip(&answers) {
        one_c.write_all(request).unwrap();
        assert!(read_exact(&mut dev, request.len()) == *request);
        dev.write_all(answer).unwrap();
        assert!(read_exact(&mut one_c, answer.len()) == *answer);
    }
    drop(one_c);
    drop(dev);
    assert!(tap.wait_idle(DEADLINE));
    tap.stop();

    let lines = spool_lines(spool.path());
    let conn = byte_conns(&lines)[0];
    let mut reads: Vec<(u64, String, usize, u64)> = lines
        .iter()
        .filter(|l| l["conn"].as_u64() == Some(conn) && l.get("hex").is_some())
        .map(|l| {
            (
                l["n"].as_u64().unwrap(),
                l["dir"].as_str().unwrap().to_owned(),
                l["hex"].as_str().unwrap().len() / 2,
                // A line the writer merged holds `reads` reads, numbered on from `n`.
                l.get("reads").map_or(1, |k| k.as_u64().unwrap()),
            )
        })
        .collect();
    reads.sort_by_key(|r| r.0);
    // `n` runs 0, 1, 2, … without holes (a merged line standing for the reads it holds).
    let mut next = 0;
    for read in &reads {
        assert_eq!(read.0, next, "a hole before read {}", read.0);
        next += read.3;
    }
    // Every answer byte is numbered after the whole of the request it answers.
    let cumulative = |sizes: &[Vec<u8>]| -> Vec<usize> {
        sizes
            .iter()
            .scan(0, |sum, s| {
                *sum += s.len();
                Some(*sum)
            })
            .collect()
    };
    let request_ends = cumulative(&requests);
    let answer_ends = cumulative(&answers);
    let (mut up, mut down) = (0usize, 0usize);
    for (n, dir, len, _) in reads {
        if dir == "c2d" {
            up += len;
        } else {
            down += len;
            let answer = answer_ends.iter().position(|&end| end >= down).unwrap();
            assert!(
                up >= request_ends[answer],
                "read {n} carries answer {answer} but its request was not all read before it"
            );
        }
    }
}

#[test]
fn a_second_client_is_refused_while_one_is_served_and_served_after_it_leaves() {
    let spool = tempfile::tempdir().unwrap();
    let device = FakeDevice::start();
    let (tap, addr) = start_tap(&device.addr.to_string(), spool.path(), Hooks::default());
    let mut first = client(addr);
    let mut dev1 = device.accept();
    first.write_all(b"hello").unwrap();
    assert_eq!(read_exact(&mut dev1, 5), b"hello");

    let mut second = client(addr);
    assert_closed(&mut second);
    wait_until("the refusal is counted", DEADLINE, || {
        tap.stats().refused_second_client == 1
    });
    assert!(
        device.try_accept(Duration::from_millis(300)).is_none(),
        "the refused client must not get a device connection"
    );
    // The first client is untouched.
    first.write_all(b"still here").unwrap();
    assert_eq!(read_exact(&mut dev1, 10), b"still here");
    dev1.write_all(b"ok").unwrap();
    assert_eq!(read_exact(&mut first, 2), b"ok");

    drop(first);
    assert_eq!(read_to_end(&mut dev1), b"");
    drop(dev1);
    assert!(tap.wait_idle(DEADLINE), "the slot was not freed");

    let mut third = client(addr);
    let mut dev3 = device.accept();
    third.write_all(b"third").unwrap();
    assert_eq!(read_exact(&mut dev3, 5), b"third");
    drop(third);
    drop(dev3);
    assert!(tap.wait_idle(DEADLINE));
    let stats = tap.stats();
    assert_eq!(stats.connections, 2);
    tap.stop();

    let lines = spool_lines(spool.path());
    let refused = events(&lines, "refused_second_client");
    assert_eq!(refused.len(), 1);
    let served = events(&lines, "open");
    assert_eq!(served.len(), 2);
    assert_eq!(refused[0]["detail"]["busy_with"], served[0]["conn"]);
}

#[test]
fn the_device_ending_its_side_reaches_1c_after_all_its_bytes() {
    let spool = tempfile::tempdir().unwrap();
    let device = FakeDevice::start();
    let (tap, addr) = start_tap(&device.addr.to_string(), spool.path(), Hooks::default());
    let mut rng = Rng::new(9);
    let last_words = rng.bytes(100_000);

    // Half-close: the device stops writing but still listens.
    let mut one_c = client(addr);
    let mut dev = device.accept();
    let writer = {
        let (bytes, mut dev) = (last_words.clone(), dev.try_clone().unwrap());
        std::thread::spawn(move || {
            dev.write_all(&bytes).unwrap();
            dev.shutdown(Shutdown::Write).unwrap();
        })
    };
    assert!(
        read_to_end(&mut one_c) == last_words,
        "bytes before the end were lost"
    );
    writer.join().unwrap();
    one_c.write_all(b"after").unwrap();
    assert_eq!(read_exact(&mut dev, 5), b"after");
    one_c.shutdown(Shutdown::Write).unwrap();
    assert_eq!(read_to_end(&mut dev), b"");
    assert!(tap.wait_idle(DEADLINE));

    // Full close.
    let mut one_c = client(addr);
    let dev = device.accept();
    let writer = {
        let bytes = last_words.clone();
        std::thread::spawn(move || {
            let mut dev = dev;
            dev.write_all(&bytes).unwrap();
            drop(dev);
        })
    };
    assert!(read_to_end(&mut one_c) == last_words);
    writer.join().unwrap();
    // What the DLL does when the device is gone: it closes too.
    drop(one_c);
    assert!(tap.wait_idle(DEADLINE));
    tap.stop();

    let lines = spool_lines(spool.path());
    let reasons: Vec<&str> = events(&lines, "close")
        .iter()
        .map(|e| e["detail"]["reason"].as_str().unwrap())
        .collect();
    assert_eq!(reasons, ["device_closed", "device_closed"]);
}

#[test]
fn one_c_ending_its_side_reaches_the_device() {
    let spool = tempfile::tempdir().unwrap();
    let device = FakeDevice::start();
    let (tap, addr) = start_tap(&device.addr.to_string(), spool.path(), Hooks::default());
    let mut one_c = client(addr);
    let mut dev = device.accept();
    one_c.write_all(b"CANC").unwrap();
    one_c.shutdown(Shutdown::Write).unwrap();
    assert_eq!(read_to_end(&mut dev), b"CANC");
    // The device may still answer a half-closed client.
    dev.write_all(b"DONE").unwrap();
    drop(dev);
    assert_eq!(read_to_end(&mut one_c), b"DONE");
    assert!(tap.wait_idle(DEADLINE));

    // A client that simply goes away.
    let one_c = client(addr);
    let mut dev = device.accept();
    drop(one_c);
    assert_eq!(read_to_end(&mut dev), b"");
    drop(dev);
    assert!(tap.wait_idle(DEADLINE));
    tap.stop();

    let lines = spool_lines(spool.path());
    let reasons: Vec<&str> = events(&lines, "close")
        .iter()
        .map(|e| e["detail"]["reason"].as_str().unwrap())
        .collect();
    assert_eq!(reasons, ["client_closed", "client_closed"]);
}

#[test]
fn a_peer_that_never_finishes_its_half_is_closed_after_the_grace() {
    let spool = tempfile::tempdir().unwrap();
    let device = FakeDevice::start();
    let hooks = Hooks {
        half_close_grace: Some(Duration::from_millis(300)),
        ..Hooks::default()
    };
    let (tap, addr) = start_tap(&device.addr.to_string(), spool.path(), hooks);
    let one_c = client(addr);
    let mut dev = device.accept();
    drop(one_c);
    // The device sees the end but keeps its own side open: the tap must not hold the slot.
    assert_eq!(read_to_end(&mut dev), b"");
    assert!(tap.wait_idle(DEADLINE), "a silent device held the slot");
    let mut next = client(addr);
    let mut dev2 = device.accept();
    next.write_all(b"next").unwrap();
    assert_eq!(read_exact(&mut dev2, 4), b"next");
    drop(dev);
    drop(next);
    drop(dev2);
    assert!(tap.wait_idle(DEADLINE));
    tap.stop();
    let lines = spool_lines(spool.path());
    assert_eq!(
        events(&lines, "close")[0]["detail"]["closed_after_grace"],
        true
    );
}

#[test]
fn an_unreachable_device_closes_the_client_and_is_recorded() {
    let spool = tempfile::tempdir().unwrap();
    let dead = dead_address();
    let (tap, addr) = start_tap(&dead.to_string(), spool.path(), Hooks::default());
    let mut one_c = client(addr);
    assert_closed(&mut one_c);
    wait_until("the failure is counted", DEADLINE, || {
        tap.stats().device_unreachable == 1
    });
    assert!(tap.wait_idle(DEADLINE));
    let stats = tap.stats();
    assert_eq!(stats.connections, 1);
    assert!(stats.errors.iter().any(|e| e.kind == "device_unreachable"));
    tap.stop();
    let lines = spool_lines(spool.path());
    let unreachable = events(&lines, "device_unreachable");
    assert_eq!(unreachable.len(), 1);
    assert_eq!(unreachable[0]["detail"]["device"], dead.to_string());
    assert!(events(&lines, "open").is_empty());
}

#[test]
fn a_device_that_does_not_answer_the_connect_is_given_up_after_the_timeout() {
    let spool = tempfile::tempdir().unwrap();
    // TEST-NET-1: never routed. Either the connect times out (300 ms) or the network says
    // at once that it cannot get there — both must end the client's connection.
    let mut config = config("192.0.2.1:9100", spool.path(), Hooks::default());
    config.connect_timeout = Duration::from_millis(300);
    let tap = maria304_tap::tap::Tap::start(config).unwrap();
    let addr = tap.local_addr(DEADLINE).unwrap();
    let started = Instant::now();
    let mut one_c = client(addr);
    assert_closed(&mut one_c);
    assert!(started.elapsed() < Duration::from_secs(10));
    wait_until("the failure is counted", DEADLINE, || {
        tap.stats().device_unreachable == 1
    });
    tap.stop();
    assert_eq!(
        events(&spool_lines(spool.path()), "device_unreachable").len(),
        1
    );
}

#[test]
fn a_stop_closes_both_sides_flushes_the_spool_and_says_so() {
    let spool = tempfile::tempdir().unwrap();
    let device = FakeDevice::start();
    let (tap, addr) = start_tap(&device.addr.to_string(), spool.path(), Hooks::default());
    let mut one_c = client(addr);
    let mut dev = device.accept();
    one_c.write_all(b"PREP1").unwrap();
    assert_eq!(read_exact(&mut dev, 5), b"PREP1");
    wait_until("the heartbeat shows the client", DEADLINE, || {
        heartbeat(spool.path()).is_some_and(|h| h["connected"] == true)
    });

    let report = tap.stop();
    assert!(report.session_closed, "{report:?}");
    assert!(report.spool_flushed, "{report:?}");
    assert!(report.accept_ended, "{report:?}");
    assert_closed(&mut one_c);
    assert_eq!(read_to_end(&mut dev), b"");

    let lines = spool_lines(spool.path());
    let close = events(&lines, "close");
    assert_eq!(close.len(), 1);
    assert_eq!(close[0]["detail"]["reason"], "stop");
    assert_eq!(close[0]["detail"]["c2d_bytes"], 5);
    assert_eq!(lines.last().unwrap()["ev"], "stop");
    let beat = heartbeat(spool.path()).unwrap();
    assert_eq!(beat["counters"]["stopped"], 1);
    assert_eq!(beat["connected"], false);
}

#[test]
fn a_stop_does_not_wait_for_forwarding_threads_that_never_wake() {
    // What Windows does to a read blocked in another thread — not woken by shutting the socket
    // down — made to happen here: the tap's own shutdowns do nothing, and both peers stay
    // silent. The stop must still end the connection in time and record it.
    let spool = tempfile::tempdir().unwrap();
    let device = FakeDevice::start();
    let hooks = Hooks {
        sockets_do_not_wake: true,
        ..Hooks::default()
    };
    let (tap, addr) = start_tap(&device.addr.to_string(), spool.path(), hooks);
    let mut one_c = client(addr);
    let mut dev = device.accept();
    one_c.write_all(b"PREP1").unwrap();
    assert_eq!(read_exact(&mut dev, 5), b"PREP1");
    wait_until("the heartbeat shows the client", DEADLINE, || {
        heartbeat(spool.path()).is_some_and(|h| h["connected"] == true)
    });

    let report = tap.stop();
    assert!(report.session_closed, "{report:?}");
    assert!(report.spool_flushed, "{report:?}");
    assert!(report.accept_ended, "{report:?}");

    let lines = spool_lines(spool.path());
    let close = events(&lines, "close");
    assert_eq!(close.len(), 1);
    assert_eq!(close[0]["detail"]["reason"], "stop");
    assert_eq!(close[0]["detail"]["detached"], true);
    assert_eq!(close[0]["detail"]["c2d_bytes"], 5);
    assert_eq!(lines.last().unwrap()["ev"], "stop");
    let beat = heartbeat(spool.path()).unwrap();
    assert_eq!(beat["counters"]["stopped"], 1);
    assert_eq!(beat["connected"], false);
    // The left-behind threads end when their peers go.
    drop(one_c);
    drop(dev);
}

#[test]
fn connection_numbers_continue_after_a_restart() {
    let spool = tempfile::tempdir().unwrap();
    let device = FakeDevice::start();
    let mut seen = Vec::new();
    for _ in 0..2 {
        let (tap, addr) = start_tap(&device.addr.to_string(), spool.path(), Hooks::default());
        for _ in 0..2 {
            let mut one_c = client(addr);
            let mut dev = device.accept();
            one_c.write_all(b"x").unwrap();
            assert_eq!(read_exact(&mut dev, 1), b"x");
            drop(one_c);
            drop(dev);
            assert!(tap.wait_idle(DEADLINE));
        }
        tap.stop();
        seen = byte_conns(&spool_lines(spool.path()));
    }
    assert_eq!(seen.len(), 4);
    assert!(
        seen.windows(2).all(|pair| pair[0] < pair[1]),
        "a restart reused a connection number: {seen:?}"
    );
}

#[test]
fn the_grace_leaves_a_healthy_idle_session_alone() {
    let spool = tempfile::tempdir().unwrap();
    let device = FakeDevice::start();
    let grace = Duration::from_millis(200);
    let hooks = Hooks {
        half_close_grace: Some(grace),
        ..Hooks::default()
    };
    let (tap, addr) = start_tap(&device.addr.to_string(), spool.path(), hooks);
    let mut one_c = client(addr);
    let mut dev = device.accept();
    one_c.write_all(b"CONF").unwrap();
    assert_eq!(read_exact(&mut dev, 4), b"CONF");
    // Both sides idle for five times the grace: this pause IS the scenario, not a wait for
    // something to happen.
    std::thread::sleep(grace * 5);
    one_c.write_all(b"PREP1").unwrap();
    assert_eq!(read_exact(&mut dev, 5), b"PREP1");
    dev.write_all(b"DONE").unwrap();
    assert_eq!(read_exact(&mut one_c, 4), b"DONE");
    assert!(tap.stats().connected);
    // 1C leaves first, and only then the device: the end is the client's.
    drop(one_c);
    assert_eq!(read_to_end(&mut dev), b"");
    drop(dev);
    assert!(tap.wait_idle(DEADLINE));
    tap.stop();
    let lines = spool_lines(spool.path());
    let close = &events(&lines, "close")[0]["detail"];
    assert_eq!(close["reason"], "client_closed");
    assert_eq!(close["closed_after_grace"], false);
}

#[test]
fn the_grace_starts_again_with_every_byte_the_other_side_sends() {
    let spool = tempfile::tempdir().unwrap();
    let device = FakeDevice::start();
    let grace = Duration::from_millis(500);
    let hooks = Hooks {
        half_close_grace: Some(grace),
        ..Hooks::default()
    };
    let (tap, addr) = start_tap(&device.addr.to_string(), spool.path(), hooks);
    let mut one_c = client(addr);
    let mut dev = device.accept();
    // 1C asks and half-closes; the answer comes in pieces over three times the grace, each
    // pause well inside it.
    one_c.write_all(b"ZREP").unwrap();
    one_c.shutdown(Shutdown::Write).unwrap();
    assert_eq!(read_to_end(&mut dev), b"ZREP");
    let pieces = 10;
    let answer = {
        let mut dev = dev.try_clone().unwrap();
        std::thread::spawn(move || {
            for i in 0..pieces {
                dev.write_all(&[b'0' + i; 100]).unwrap();
                // The pacing under test, not a synchronisation.
                std::thread::sleep(grace * 3 / 10);
            }
        })
    };
    let got = read_exact(&mut one_c, 100 * usize::from(pieces));
    answer.join().unwrap();
    drop(dev);
    assert_eq!(read_to_end(&mut one_c), b"");
    let expected: Vec<u8> = (0..pieces).flat_map(|i| [b'0' + i; 100]).collect();
    assert!(got == expected, "the long answer was cut");
    assert!(tap.wait_idle(DEADLINE));
    tap.stop();
    let lines = spool_lines(spool.path());
    let close = &events(&lines, "close")[0]["detail"];
    assert_eq!(close["closed_after_grace"], false);
    assert_eq!(close["d2c_bytes"], 100 * u64::from(pieces));
}

#[test]
fn a_listener_that_keeps_failing_is_closed_and_bound_again() {
    let spool = tempfile::tempdir().unwrap();
    let device = FakeDevice::start();
    let faults = Arc::new(Faults::default());
    let hooks = Hooks {
        faults: Some(Arc::clone(&faults)),
        bind_retry: Some(Duration::from_millis(300)),
        ..Hooks::default()
    };
    let (tap, first_addr) = start_tap(&device.addr.to_string(), spool.path(), hooks);
    // The next accepts fail as many times as it takes, and so do the next two binds.
    faults.fail_binds.store(2, Ordering::SeqCst);
    faults
        .fail_accepts
        .store(u64::from(ACCEPT_ERRORS_BEFORE_REBIND), Ordering::SeqCst);
    let mut doomed: Vec<_> = (0..ACCEPT_ERRORS_BEFORE_REBIND)
        .map(|_| client(first_addr))
        .collect();
    wait_until(
        "the heartbeat says not listening, and why",
        DEADLINE,
        || {
            heartbeat(spool.path()).is_some_and(|h| {
                let kinds: Vec<&str> = h["last_errors"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|e| e["kind"].as_str().unwrap())
                    .collect();
                h["listening"].is_null()
                    && kinds.contains(&"listener_reset")
                    && kinds.last() == Some(&"listen_failed")
            })
        },
    );
    for client in &mut doomed {
        assert_closed(client);
    }
    let mut again = None;
    wait_until("listening again", DEADLINE, || {
        again = tap.stats().listening;
        again.is_some()
    });
    let addr: std::net::SocketAddr = again.unwrap().parse().unwrap();
    let mut one_c = client(addr);
    let mut dev = device.accept();
    one_c.write_all(b"after").unwrap();
    assert_eq!(read_exact(&mut dev, 5), b"after");
    dev.write_all(b"ok").unwrap();
    assert_eq!(read_exact(&mut one_c, 2), b"ok");
    assert_eq!(tap.stats().connections, 1);
    drop(one_c);
    drop(dev);
    assert!(tap.wait_idle(DEADLINE));
    tap.stop();
}
