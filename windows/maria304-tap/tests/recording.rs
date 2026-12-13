//! Recording: the password never reaches the disk, and nothing the spool does — slow, full,
//! gone, panicking — delays or breaks forwarding.

mod common;

use std::io::Write;
use std::time::{Duration, Instant};

use common::*;
use maria304_tap::spool::WriterHooks;
use maria304_tap::tap::Hooks;

/// What the DLL sends around a login: `CSIN1`, `SYNC`, `UPAS` with the password and the
/// cashier, then the system key with its password (`SVSL`), with CRCs after `CSIN1`. Each frame
/// with whether it carries a CRC.
fn login() -> Vec<(Vec<u8>, bool)> {
    let mut upas = b"UPAS7391046285".to_vec();
    upas.extend_from_slice(&[0x8A, 0xA0, 0xE1, 0xA8, 0xE0]); // "Касир" in CP866
    vec![
        (frame(b"CSIN1", false), false),
        (frame(b"SYNC", true), true),
        (frame(&upas, true), true),
        (frame(b"SVSL8QzXw", true), true),
    ]
}

#[test]
fn the_passwords_reach_the_device_but_never_the_spool() {
    let spool = tempfile::tempdir().unwrap();
    let device = FakeDevice::start();
    let (tap, addr) = start_tap(&device.addr.to_string(), spool.path(), Hooks::default());
    let frames = login();
    let bytes: Vec<u8> = frames.iter().flat_map(|(f, _)| f.clone()).collect();
    let mut one_c = client(addr);
    let mut dev = device.accept();
    // One byte at a time: the commands, the passwords and the CRCs are split at every
    // boundary.
    for byte in &bytes {
        one_c.write_all(std::slice::from_ref(byte)).unwrap();
    }
    assert!(
        read_exact(&mut dev, bytes.len()) == bytes,
        "the device must get the real bytes"
    );
    drop(one_c);
    drop(dev);
    assert!(tap.wait_idle(DEADLINE));
    tap.stop();

    let lines = spool_lines(spool.path());
    let conn = byte_conns(&lines)[0];
    let expected: Vec<u8> = frames
        .iter()
        .flat_map(|(f, crc)| spool_view(f, *crc))
        .collect();
    assert!(reassemble(&lines, conn, "c2d") == expected);
    for file in std::fs::read_dir(spool.path()).unwrap() {
        let text = std::fs::read_to_string(file.unwrap().path()).unwrap();
        for secret in [&b"7391046285"[..], b"QzXw"] {
            let shown = String::from_utf8_lossy(secret);
            assert!(!text.contains(&*shown), "{shown} as text on disk");
            assert!(
                !text.contains(&maria304_tap::spool::hex(secret)),
                "{shown} as hex on disk"
            );
        }
    }
}

#[test]
fn an_unwritable_spool_costs_records_never_bytes() {
    let place = tempfile::tempdir().unwrap();
    // The spool "folder" is a file: nothing can ever be written there.
    let spool = place.path().join("spool");
    std::fs::write(&spool, b"not a folder").unwrap();
    let device = FakeDevice::start();
    let (tap, addr) = start_tap(&device.addr.to_string(), &spool, Hooks::default());
    let mut rng = Rng::new(3);
    for _ in 0..3 {
        let up = rng.bytes(50_000);
        let down = rng.bytes(50_000);
        let mut one_c = client(addr);
        let mut dev = device.accept();
        let writer = {
            let (up, mut one_c) = (up.clone(), one_c.try_clone().unwrap());
            std::thread::spawn(move || one_c.write_all(&up).unwrap())
        };
        assert!(read_exact(&mut dev, up.len()) == up);
        writer.join().unwrap();
        let writer = {
            let (down, mut dev) = (down.clone(), dev.try_clone().unwrap());
            std::thread::spawn(move || dev.write_all(&down).unwrap())
        };
        assert!(read_exact(&mut one_c, down.len()) == down);
        writer.join().unwrap();
        drop(one_c);
        drop(dev);
        assert!(tap.wait_idle(DEADLINE));
    }
    let stats = tap.stats();
    assert_eq!(stats.records_written, 0);
    assert!(stats.records_dropped > 0);
    assert_eq!(stats.connections, 3);
    assert!(stats.errors.iter().any(|e| e.kind == "spool_write_failed"));
    let report = tap.stop();
    assert!(report.session_closed && report.accept_ended);
}

#[cfg(unix)]
#[test]
fn a_spool_folder_replaced_by_a_file_mid_run_costs_records_never_bytes() {
    let place = tempfile::tempdir().unwrap();
    let spool = place.path().join("spool");
    let device = FakeDevice::start();
    let (tap, addr) = start_tap(&device.addr.to_string(), &spool, Hooks::default());
    let mut one_c = client(addr);
    let mut dev = device.accept();
    let mut round_trip = |payload: &[u8]| {
        one_c.write_all(payload).unwrap();
        assert!(read_exact(&mut dev, payload.len()) == payload);
        dev.write_all(payload).unwrap();
        assert!(read_exact(&mut one_c, payload.len()) == payload);
    };
    round_trip(b"before");
    wait_until("the first lines are written", DEADLINE, || {
        tap.stats().records_written >= 3
    });
    std::fs::remove_dir_all(&spool).unwrap();
    std::fs::write(&spool, b"in the folder's place").unwrap();
    let dropped_before = tap.stats().records_dropped;
    let mut sent = 0;
    wait_until("records are dropped", DEADLINE, || {
        round_trip(b"during");
        sent += 1;
        tap.stats().records_dropped > dropped_before
    });
    // Forwarding never noticed.
    for _ in 0..20 {
        round_trip(b"after");
    }
    assert!(sent > 0);
    assert!(tap
        .stats()
        .errors
        .iter()
        .any(|e| e.kind == "spool_file_vanished" || e.kind == "spool_write_failed"));
    tap.stop();
}

#[test]
fn a_slow_spool_does_not_delay_forwarding() {
    let spool = tempfile::tempdir().unwrap();
    let device = FakeDevice::start();
    // Every record takes the writer a full second, and the queue holds one: were recording
    // in the path, each round trip would take seconds.
    let hooks = Hooks {
        writer: WriterHooks {
            delay_per_item: Some(Duration::from_secs(1)),
            panic_on_item: None,
        },
        queue_capacity: Some(1),
        ..Hooks::default()
    };
    let (tap, addr) = start_tap(&device.addr.to_string(), spool.path(), hooks);
    let mut one_c = client(addr);
    let mut dev = device.accept();
    let started = Instant::now();
    let mut slowest = Duration::ZERO;
    for i in 0..30u8 {
        let request = [b'Q', i, i, i, i];
        let at = Instant::now();
        one_c.write_all(&request).unwrap();
        assert_eq!(read_exact(&mut dev, 5), request);
        dev.write_all(&[b'A', i]).unwrap();
        assert_eq!(read_exact(&mut one_c, 2), [b'A', i]);
        slowest = slowest.max(at.elapsed());
    }
    let total = started.elapsed();
    // Generous bounds: loopback round trips take microseconds; a blocking recorder would
    // need at least 30 s here.
    assert!(
        slowest < Duration::from_millis(500),
        "slowest round trip {slowest:?}"
    );
    assert!(
        total < Duration::from_secs(5),
        "30 round trips took {total:?}"
    );
    assert!(tap.stats().records_dropped > 0);
    drop(one_c);
    drop(dev);
    assert!(tap.wait_idle(DEADLINE));
    tap.stop();
}

#[test]
fn a_writer_that_panics_ends_recording_not_forwarding() {
    let spool = tempfile::tempdir().unwrap();
    let device = FakeDevice::start();
    // Record 1 is the tap's `start` event; the writer dies on the next one.
    let hooks = Hooks {
        writer: WriterHooks {
            delay_per_item: None,
            panic_on_item: Some(2),
        },
        ..Hooks::default()
    };
    let (tap, addr) = start_tap(&device.addr.to_string(), spool.path(), hooks);
    for round in 0..3u8 {
        let mut one_c = client(addr);
        let mut dev = device.accept();
        one_c.write_all(&[b'R', round]).unwrap();
        assert_eq!(read_exact(&mut dev, 2), [b'R', round]);
        dev.write_all(&[b'D', round]).unwrap();
        assert_eq!(read_exact(&mut one_c, 2), [b'D', round]);
        drop(one_c);
        drop(dev);
        assert!(tap.wait_idle(DEADLINE));
    }
    wait_until("the panic is recorded", DEADLINE, || {
        tap.stats()
            .errors
            .iter()
            .any(|e| e.kind == "writer_panicked")
    });
    let stats = tap.stats();
    assert_eq!(stats.records_written, 1);
    assert!(stats.records_dropped >= 3 * 4, "{stats:?}");
    assert_eq!(stats.connections, 3);
    let report = tap.stop();
    assert!(report.session_closed && report.accept_ended);
}

#[test]
fn the_heartbeat_says_what_the_tap_does() {
    let spool = tempfile::tempdir().unwrap();
    let device = FakeDevice::start();
    let (tap, addr) = start_tap(&device.addr.to_string(), spool.path(), Hooks::default());
    let mut one_c = client(addr);
    let mut dev = device.accept();
    wait_until("the heartbeat shows the client", DEADLINE, || {
        heartbeat(spool.path()).is_some_and(|h| h["connected"] == true)
    });
    let beat = heartbeat(spool.path()).unwrap();
    assert_eq!(beat["schema_version"], 1);
    assert_eq!(beat["component"], "maria304-tap");
    assert_eq!(beat["pid"], std::process::id());
    assert_eq!(beat["listen"], "127.0.0.1:0");
    assert_eq!(beat["listening"], addr.to_string());
    assert_eq!(beat["device"], device.addr.to_string());
    assert_eq!(beat["spool"], spool.path().display().to_string());
    assert!(beat["current_conn"].as_u64().is_some());
    assert_eq!(beat["counters"]["connected"], 1);
    assert_eq!(beat["counters"]["stopped"], 0);
    assert!(beat["started_at"].as_str().unwrap().ends_with('Z'));

    one_c.write_all(b"0123456789").unwrap();
    assert_eq!(read_exact(&mut dev, 10), b"0123456789");
    dev.write_all(b"abc").unwrap();
    assert_eq!(read_exact(&mut one_c, 3), b"abc");
    drop(one_c);
    drop(dev);
    assert!(tap.wait_idle(DEADLINE));
    wait_until("the heartbeat shows the client gone", DEADLINE, || {
        heartbeat(spool.path()).is_some_and(|h| h["connected"] == false)
    });
    let beat = heartbeat(spool.path()).unwrap();
    assert_eq!(beat["counters"]["connections"], 1);
    assert_eq!(beat["counters"]["bytes_c2d"], 10);
    assert_eq!(beat["counters"]["bytes_d2c"], 3);
    assert_eq!(beat["counters"]["records_dropped"], 0);
    assert_eq!(beat["current_conn"], serde_json::Value::Null);
    assert_eq!(beat["last_errors"], serde_json::json!([]));

    tap.stop();
    let beat = heartbeat(spool.path()).unwrap();
    assert_eq!(beat["counters"]["stopped"], 1);
    assert_eq!(beat["listening"], serde_json::Value::Null);
    // start, open, the reads (2 unless TCP split one), close, stop — every one on disk.
    let written = beat["counters"]["records_written"].as_u64().unwrap();
    assert!(written >= 6);
    assert_eq!(written, spool_lines(spool.path()).len() as u64);
    // No temporary file is left behind.
    let leftovers: Vec<_> = std::fs::read_dir(spool.path())
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
        .collect();
    assert!(leftovers.is_empty());
}
