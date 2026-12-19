//! Recording: the password never reaches the disk, and nothing the spool does — slow, full,
//! gone, panicking — delays or breaks forwarding.

mod common;

use std::io::Write;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use common::*;
use maria304_tap::heartbeat::Stats;
use maria304_tap::redact::Redactor;
use maria304_tap::spool::{self, line, unhex, Dir, Item, Merger, WriterHooks, MERGE_MAX_BYTES};
use maria304_tap::tap::Hooks;
use serde_json::Value;

/// What the DLL sends around a login: `CSIN1`, `SYNC`, `UPAS` with the password and the
/// cashier, then the system key with its password (`SVSL`), all with CRCs.
fn login() -> Vec<Vec<u8>> {
    let mut upas = b"UPAS7391046285".to_vec();
    upas.extend_from_slice(&[0x8A, 0xA0, 0xE1, 0xA8, 0xE0]); // "Касир" in CP866
    vec![
        frame(b"CSIN1", true),
        frame(b"SYNC", true),
        frame(&upas, true),
        frame(b"SVSL8QzXw", true),
    ]
}

const SECRETS: [&[u8]; 2] = [b"7391046285", b"QzXw"];

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// Send the login through a tap; `whole_frames`: one write per frame, each read by the device
/// before the next is sent (so the tap reads each frame whole), else one byte per write.
/// Returns the spool folder.
fn record_login(whole_frames: bool) -> tempfile::TempDir {
    let spool = tempfile::tempdir().unwrap();
    let device = FakeDevice::start();
    let (tap, addr) = start_tap(&device.addr.to_string(), spool.path(), Hooks::default());
    let mut one_c = client(addr);
    let mut dev = device.accept();
    for part in login() {
        if whole_frames {
            one_c.write_all(&part).unwrap();
        } else {
            for byte in &part {
                one_c.write_all(std::slice::from_ref(byte)).unwrap();
            }
        }
        assert!(
            read_exact(&mut dev, part.len()) == part,
            "the device must get the real bytes"
        );
    }
    drop(one_c);
    drop(dev);
    assert!(tap.wait_idle(DEADLINE));
    tap.stop();
    spool
}

#[test]
fn the_passwords_reach_the_device_but_never_the_recorded_streams() {
    // One byte per write: the commands, the passwords and the CRCs are cut at every boundary.
    // A text search of the files could not see a password spread over 1-byte lines; the
    // check is on the streams the spool puts back together, both directions.
    let spool = record_login(false);
    let lines = spool_lines(spool.path());
    let conn = byte_conns(&lines)[0];
    let c2d = reassemble(&lines, conn, "c2d");
    let d2c = reassemble(&lines, conn, "d2c");
    for secret in SECRETS {
        let shown = String::from_utf8_lossy(secret);
        assert!(
            !contains(&c2d, secret),
            "{shown} in the recorded 1C -> device stream"
        );
        assert!(
            !contains(&d2c, secret),
            "{shown} in the recorded device -> 1C stream"
        );
    }
    assert!(c2d == spool_view(&login()));
}

#[test]
fn the_passwords_are_in_no_spool_file_when_frames_are_read_whole() {
    // Each frame in one read, so an unhidden password would sit in one line's hex: here a
    // search of the files' text bites.
    let spool = record_login(true);
    let mut files = 0;
    for file in std::fs::read_dir(spool.path()).unwrap() {
        let text = std::fs::read_to_string(file.unwrap().path()).unwrap();
        files += 1;
        for secret in SECRETS {
            let shown = String::from_utf8_lossy(secret);
            assert!(!text.contains(&*shown), "{shown} as text on disk");
            assert!(
                !text.contains(&maria304_tap::spool::hex(secret)),
                "{shown} as hex on disk"
            );
        }
    }
    assert!(files >= 2, "the spool file and the heartbeat");
}

/// A fixed instant for records made by hand: what the writer merges follows from their times.
fn at(ms: u64) -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_millis(1_765_620_015_123 + ms)
}

fn read(conn: u64, n: u64, dir: Dir, at: SystemTime, bytes: &[u8]) -> Item {
    Item::Bytes {
        conn,
        n,
        dir,
        at,
        bytes: bytes.to_vec(),
    }
}

/// How many reads the spool lines hold (a merged line holds `reads`).
fn reads_on_disk(lines: &[Value]) -> u64 {
    lines
        .iter()
        .filter(|l| l.get("hex").is_some())
        .map(|l| l.get("reads").map_or(1, |k| k.as_u64().unwrap()))
        .sum()
}

#[test]
fn a_password_split_over_one_byte_reads_stays_hidden_in_the_merged_line() {
    // As the forwarding thread does it: each read hidden on its own by the direction's one
    // scanner, BEFORE it is offered — the writer's merger only joins bytes already hidden.
    let stream = login().concat();
    let mut redactor = Redactor::new();
    let mut merger = Merger::default();
    let mut lines = Vec::new();
    for (n, byte) in (0u64..).zip(&stream) {
        let mut copy = vec![*byte];
        redactor.redact(&mut copy);
        let item = read(3, n, Dir::C2d, at(n), &copy);
        lines.extend(merger.push(item).iter().flatten().map(line));
    }
    lines.extend(merger.take().as_ref().map(line));
    assert_eq!(lines.len(), 1, "one merged line: {lines:?}");
    let value: Value = serde_json::from_str(&lines[0]).unwrap();
    assert_eq!(value["reads"], stream.len());
    let bytes = unhex(value["hex"].as_str().unwrap()).unwrap();
    assert!(bytes == spool_view(&login()));
    for secret in SECRETS {
        let shown = String::from_utf8_lossy(secret);
        assert!(!contains(&bytes, secret), "{shown} in the merged line");
        assert!(!lines[0].contains(&spool::hex(secret)), "{shown} as hex");
        assert!(!lines[0].contains(&*shown), "{shown} as text");
    }
}

#[test]
fn a_burst_of_one_byte_reads_is_written_as_a_few_lines_that_give_the_bytes_back() {
    let place = tempfile::tempdir().unwrap();
    let stats = Arc::new(Stats::default());
    let (recorder, writer) = spool::start(
        place.path().to_path_buf(),
        20_000,
        Arc::clone(&stats),
        WriterHooks::default(),
    )
    .unwrap();
    // 10 000 one-byte reads a millisecond apart, as a COM port hands a long answer over.
    let bytes = Rng::new(11).bytes(10_000);
    for (n, byte) in (0u64..).zip(&bytes) {
        recorder.offer(read(4, n, Dir::D2c, at(n), &[*byte]));
    }
    assert!(writer.finish(DEADLINE), "the writer stops");
    let lines = spool_lines(place.path());
    // Three full-or-less runs of 4096; a few more only if the writer saw the queue quiet for
    // 20 ms while the reads were being offered.
    assert!((3..50).contains(&lines.len()), "{} lines", lines.len());
    assert_eq!(stats.snapshot().records_written, lines.len() as u64);
    assert_eq!(stats.snapshot().records_dropped, 0);
    assert!(reassemble(&lines, 4, "d2c") == bytes);
    // Every read is in exactly one line, numbered on without a hole, no line over the cap.
    let mut sorted: Vec<&Value> = lines.iter().collect();
    sorted.sort_by_key(|l| l["n"].as_u64().unwrap());
    let mut next = 0;
    for l in sorted {
        assert_eq!(l["n"], next);
        next += l.get("reads").map_or(1, |k| k.as_u64().unwrap());
        assert!(l["hex"].as_str().unwrap().len() / 2 <= MERGE_MAX_BYTES);
    }
    assert_eq!(next, 10_000);
}

#[test]
fn a_run_held_back_reaches_the_disk_soon_without_another_record() {
    let place = tempfile::tempdir().unwrap();
    let stats = Arc::new(Stats::default());
    let (recorder, writer) = spool::start(
        place.path().to_path_buf(),
        16,
        Arc::clone(&stats),
        WriterHooks::default(),
    )
    .unwrap();
    for n in 0..3 {
        recorder.offer(read(4, n, Dir::C2d, at(n), b"z"));
    }
    // No further record, no stop, the queue still open: the writer writes the run out once the
    // queue has been quiet for 20 ms.
    wait_until("the reads are on disk", Duration::from_secs(2), || {
        reassemble(&spool_lines(place.path()), 4, "c2d") == b"zzz"
    });
    drop(recorder);
    assert!(writer.finish(DEADLINE));
}

#[test]
fn a_writer_that_panics_counts_the_run_it_held_back_as_lost() {
    let place = tempfile::tempdir().unwrap();
    let stats = Arc::new(Stats::default());
    let hooks = WriterHooks {
        panic_on_item: Some(3),
        ..WriterHooks::default()
    };
    let (recorder, writer) =
        spool::start(place.path().to_path_buf(), 16, Arc::clone(&stats), hooks).unwrap();
    for n in 0..3 {
        recorder.offer(read(4, n, Dir::C2d, at(n), b"z"));
    }
    wait_until("the panic is recorded", DEADLINE, || {
        stats
            .snapshot()
            .errors
            .iter()
            .any(|e| e.kind == "writer_panicked")
    });
    assert!(writer.finish(DEADLINE));
    let on_disk = reads_on_disk(&spool_lines(place.path()));
    let dropped = stats.snapshot().records_dropped;
    // The third record is lost in hand. The first two are on disk — or held back in the run
    // when the writer died, and then that line is counted lost too.
    assert_eq!(
        dropped,
        if on_disk < 2 { 2 } else { 1 },
        "on disk: {on_disk}"
    );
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
            ..WriterHooks::default()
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
fn a_writer_hung_at_its_disk_write_holds_nothing_that_forwarding_needs() {
    // The writer blocks AT its file write — holding whatever it holds while writing — until
    // the gate opens. If it ever shared a lock with the forwarding threads, the admission of a
    // client or the heartbeat, this scenario would stall.
    let spool = tempfile::tempdir().unwrap();
    let device = FakeDevice::start();
    let gate = maria304_tap::stop::Stop::new();
    let hooks = Hooks {
        writer: WriterHooks {
            gate: Some(gate.clone()),
            ..WriterHooks::default()
        },
        ..Hooks::default()
    };
    let (tap, addr) = start_tap(&device.addr.to_string(), spool.path(), hooks);
    for round in 0..2u8 {
        let mut one_c = client(addr);
        let mut dev = device.accept();
        wait_until("the heartbeat follows the client", DEADLINE, || {
            heartbeat(spool.path()).is_some_and(|h| h["connected"] == true)
        });
        let mut second = client(addr);
        assert_closed(&mut second);
        for i in 0..20u8 {
            one_c.write_all(&[b'R', round, i]).unwrap();
            assert_eq!(read_exact(&mut dev, 3), [b'R', round, i]);
            dev.write_all(&[b'D', round, i]).unwrap();
            assert_eq!(read_exact(&mut one_c, 3), [b'D', round, i]);
        }
        drop(one_c);
        drop(dev);
        assert!(tap.wait_idle(DEADLINE));
        wait_until("the heartbeat sees the client go", DEADLINE, || {
            heartbeat(spool.path()).is_some_and(|h| h["connected"] == false)
        });
    }
    let stats = tap.stats();
    assert_eq!(
        stats.records_written, 0,
        "the writer was not hung after all"
    );
    assert_eq!(stats.connections, 2);
    assert_eq!(stats.refused_second_client, 2);
    assert_eq!(stats.records_dropped, 0);
    gate.request();
    wait_until("the writer catches up", DEADLINE, || {
        tap.stats().records_written > 0
    });
    let report = tap.stop();
    assert!(report.spool_flushed);
}

#[test]
fn a_writer_that_panics_ends_recording_not_forwarding() {
    let spool = tempfile::tempdir().unwrap();
    let device = FakeDevice::start();
    // Record 1 is the tap's `start` event; the writer dies on the next one.
    let hooks = Hooks {
        writer: WriterHooks {
            panic_on_item: Some(2),
            ..WriterHooks::default()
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
    assert_eq!(beat["version"], maria304_tap::BUILD_IDENTITY);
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
    // The spool says which build recorded it.
    let lines = spool_lines(spool.path());
    assert_eq!(
        events(&lines, "start")[0]["detail"]["version"],
        maria304_tap::BUILD_IDENTITY
    );
    // No temporary file is left behind.
    let leftovers: Vec<_> = std::fs::read_dir(spool.path())
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
        .collect();
    assert!(leftovers.is_empty());
}
