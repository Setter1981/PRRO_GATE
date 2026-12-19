//! The serial mode, against the in-memory port (every system): bytes and control lines relayed
//! both ways at once and unchanged, the lines copied before any byte moves, ports that cannot
//! be opened or vanish, recording that cannot slow anything, a bounded stop.

mod common;

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::*;
use maria304_tap::serial::mem::{Logged, MemOpener, Wire};
use maria304_tap::serial::{LineErrors, LineSettings, Lines, Opener, Outputs, SerialConfig};
use maria304_tap::spool::WriterHooks;
use maria304_tap::tap::{Config, Hooks, Tap};
use serde_json::Value;

/// The tap's end of the virtual pair: the far end of it is the vendor's library.
const LISTEN: &str = "COM11";
/// The register's port.
const DEVICE: &str = "COM1";

/// The library holds its end open with DTR and RTS on: the tap's end sees DSR, DCD and CTS.
const LIBRARY_ON: Lines = Lines {
    cts: true,
    dsr: true,
    dcd: true,
    ring: false,
};
/// The register shows CTS and DSR.
const DEVICE_ON: Lines = Lines {
    cts: true,
    dsr: true,
    dcd: false,
    ring: false,
};
const BOTH: Outputs = Outputs {
    dtr: true,
    rts: true,
};

struct Bench {
    tap: Tap,
    /// The library, behind the virtual pair.
    library: Arc<Wire>,
    /// The register.
    device: Arc<Wire>,
}

fn serial_config(spool: &Path, opener: &Arc<MemOpener>, hooks: Hooks) -> Config {
    let mut config = Config::serial(
        SerialConfig {
            listen_port: LISTEN.to_owned(),
            device_port: DEVICE.to_owned(),
            settings: LineSettings::default(),
        },
        spool,
    );
    let opener: Arc<dyn Opener> = Arc::clone(opener) as Arc<dyn Opener>;
    config.hooks = Hooks {
        serial_opener: Some(opener),
        bind_retry: Some(Duration::from_millis(50)),
        ..hooks
    };
    config
}

fn start_with(spool: &Path, opener: &Arc<MemOpener>, hooks: Hooks) -> Bench {
    let tap = Tap::start(serial_config(spool, opener, hooks)).expect("start the tap");
    Bench {
        tap,
        library: opener.wire(LISTEN),
        device: opener.wire(DEVICE),
    }
}

fn start(spool: &Path) -> Bench {
    start_with(spool, &MemOpener::new(), Hooks::default())
}

impl Bench {
    /// Both ports open and the link up: the lines were copied (`lines` is set at the link's
    /// start, after what arrived before it was thrown away).
    fn wait_link(&self) {
        wait_until("the link is up", DEADLINE, || {
            let serial = self.tap.stats().serial;
            serial.client.lines.is_some() && serial.device.lines.is_some()
        });
    }

    /// One request from the library and the register's answer, each seen arriving.
    fn round_trip(&self, tag: u8) {
        let request = [b'Q', tag];
        let before = self.device.received().len();
        self.library.send(&request);
        wait_until("the request reaches the register", DEADLINE, || {
            self.device.received().len() >= before + 2
        });
        assert_eq!(self.device.received()[before..], request);
        let answer = [b'A', tag];
        let before = self.library.received().len();
        self.device.send(&answer);
        wait_until("the answer reaches the library", DEADLINE, || {
            self.library.received().len() >= before + 2
        });
        assert_eq!(self.library.received()[before..], answer);
    }
}

/// Send `data` in pieces of 1..=`max_piece` bytes.
fn send_in_pieces(wire: &Wire, data: &[u8], rng: &mut Rng, max_piece: usize) {
    let mut at = 0;
    while at < data.len() {
        let piece = (1 + rng.below(max_piece)).min(data.len() - at);
        wire.send(&data[at..at + piece]);
        at += piece;
    }
}

fn wait_received(wire: &Wire, len: usize) {
    wait_until("the bytes arrive", DEADLINE, || {
        wire.received().len() >= len
    });
}

/// The link's `conn` (the first one with a `ports_open` event).
fn link_conns(lines: &[Value]) -> Vec<u64> {
    events(lines, "ports_open")
        .iter()
        .map(|l| l["conn"].as_u64().unwrap())
        .collect()
}

fn position(log: &[Logged], what: impl Fn(&Logged) -> bool) -> Option<usize> {
    log.iter().position(what)
}

#[test]
fn every_byte_passes_unchanged_both_ways_and_the_spool_holds_exactly_them() {
    let spool = tempfile::tempdir().unwrap();
    let bench = start(spool.path());
    bench.wait_link();
    let mut rng = Rng::new(11);
    let mut up = vec![0x00, 0x55, 0xFF, 0x55, 0x55, 0x00, 0x00, 0xFF, 0x11, 0x13];
    up.extend(0..=255u8);
    up.extend(rng.bytes(20_000));
    let mut down = vec![0xFF, 0x00, 0x55, 0xFE, 0xFD];
    down.extend((0..=255u8).rev());
    down.extend(rng.bytes(20_000));
    // Both ways at once, in random pieces.
    let library = Arc::clone(&bench.library);
    let sender = {
        let up = up.clone();
        std::thread::spawn(move || send_in_pieces(&library, &up, &mut Rng::new(1), 64))
    };
    send_in_pieces(&bench.device, &down, &mut Rng::new(2), 64);
    sender.join().unwrap();
    wait_received(&bench.device, up.len());
    wait_received(&bench.library, down.len());
    assert!(bench.device.received() == up, "1C -> register changed");
    assert!(bench.library.received() == down, "register -> 1C changed");
    // Bytes pass whatever the library's lines say (here: its end shows nothing).
    assert_eq!(bench.tap.stats().connections, 0);
    let stats = bench.tap.stats();
    assert_eq!(stats.bytes_c2d, up.len() as u64);
    assert_eq!(stats.bytes_d2c, down.len() as u64);
    let report = bench.tap.stop();
    assert!(report.session_closed && report.spool_flushed);

    let lines = spool_lines(spool.path());
    let conn = link_conns(&lines)[0];
    assert!(reassemble(&lines, conn, "c2d") == up);
    assert!(reassemble(&lines, conn, "d2c") == down);
    assert_eq!(stats.records_dropped, 0);
}

#[test]
fn a_single_byte_is_passed_on_at_once_without_waiting_for_more() {
    let spool = tempfile::tempdir().unwrap();
    let bench = start(spool.path());
    // A read returns when a byte is there; were it to wait for its time-out, or the relay
    // for a fuller buffer, this byte would not arrive within the deadline.
    bench.library.set_read_wait(Duration::from_secs(600));
    bench.device.set_read_wait(Duration::from_secs(600));
    bench.wait_link();
    bench.library.send(&[0x55]);
    wait_until("the probe byte reaches the register", DEADLINE, || {
        bench.device.received() == [0x55]
    });
    bench.device.send(&[0x06]);
    wait_until("the one-byte answer reaches the library", DEADLINE, || {
        bench.library.received() == [0x06]
    });
    let report = bench.tap.stop();
    assert!(report.session_closed);
}

#[test]
fn reads_are_numbered_in_causal_order_an_answer_after_its_request() {
    let spool = tempfile::tempdir().unwrap();
    let bench = start(spool.path());
    bench.wait_link();
    for tag in 0..20u8 {
        bench.round_trip(tag);
    }
    bench.tap.stop();
    let lines = spool_lines(spool.path());
    let conn = link_conns(&lines)[0];
    let mut reads: Vec<(u64, String)> = lines
        .iter()
        .filter(|l| l["conn"].as_u64() == Some(conn) && l.get("hex").is_some())
        .map(|l| {
            (
                l["n"].as_u64().unwrap(),
                l["hex"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    reads.sort();
    let order: Vec<String> = reads.into_iter().map(|(_, hex)| hex).collect();
    let mut expected = Vec::new();
    for tag in 0..20u8 {
        expected.push(maria304_tap::spool::hex(&[b'Q', tag]));
        expected.push(maria304_tap::spool::hex(&[b'A', tag]));
    }
    assert_eq!(order, expected);
}

#[test]
fn the_lines_are_copied_both_ways_before_any_byte_moves() {
    let spool = tempfile::tempdir().unwrap();
    let opener = MemOpener::new();
    opener.wire(LISTEN).set_lines(LIBRARY_ON);
    opener.wire(DEVICE).set_lines(DEVICE_ON);
    let bench = start_with(spool.path(), &opener, Hooks::default());
    // Bytes from both sides from the first moment the ports are open.
    wait_until("a byte reaches the register", DEADLINE, || {
        bench.library.send(b"U");
        !bench.device.received().is_empty()
    });
    wait_until("a byte reaches the library", DEADLINE, || {
        bench.device.send(b"R");
        !bench.library.received().is_empty()
    });
    for (wire, expected) in [(&bench.device, BOTH), (&bench.library, BOTH)] {
        let log = wire.log();
        let set = position(&log, |l| *l == Logged::Outputs(expected))
            .unwrap_or_else(|| panic!("{}: lines never set: {log:?}", wire.name()));
        let wrote = position(&log, |l| matches!(l, Logged::Wrote(_))).unwrap();
        assert!(
            set < wrote,
            "{}: a byte before the lines: {log:?}",
            wire.name()
        );
        assert_eq!(wire.outputs(), expected, "{}", wire.name());
    }
    // The library's end was open from the start: connected, and said so.
    assert!(bench.tap.stats().connected);
    assert_eq!(bench.tap.stats().connections, 1);
    bench.tap.stop();
    let lines = spool_lines(spool.path());
    let open = events(&lines, "ports_open")[0];
    assert_eq!(open["n"], 0);
    assert_eq!(open["detail"]["client"]["dsr"], true);
    assert_eq!(open["detail"]["device"]["cts"], true);
    assert_eq!(
        open["detail"]["set"]["device"],
        serde_json::json!({"dtr": true, "rts": true})
    );
    let session = events(&lines, "open")[0];
    assert_eq!(session["detail"]["device"], DEVICE);
    assert_eq!(session["detail"]["peer"], LISTEN);
    assert!(session["n"].as_u64().is_some());
}

#[test]
fn line_changes_are_relayed_both_ways_at_once_and_recorded() {
    let spool = tempfile::tempdir().unwrap();
    // A watcher that only looked every tick would take ten minutes: the deadline is far shorter.
    let hooks = Hooks {
        serial_watch_tick: Some(Duration::from_secs(600)),
        ..Hooks::default()
    };
    let bench = start_with(spool.path(), &MemOpener::new(), hooks);
    bench.wait_link();
    assert_eq!(bench.device.outputs(), Outputs::LOW);
    assert_eq!(bench.library.outputs(), Outputs::LOW);
    let steps: [(&Wire, Lines, &Wire, Outputs); 6] = [
        // The library turns DTR on (its end of the pair: DSR and DCD at the tap's) …
        (
            &bench.library,
            Lines {
                dsr: true,
                dcd: true,
                ..Lines::default()
            },
            &bench.device,
            Outputs {
                dtr: true,
                rts: false,
            },
        ),
        // … then RTS (CTS at the tap's end).
        (&bench.library, LIBRARY_ON, &bench.device, BOTH),
        // The register raises CTS: the library must see it as its CTS (our RTS).
        (
            &bench.device,
            Lines {
                cts: true,
                ..Lines::default()
            },
            &bench.library,
            Outputs {
                dtr: false,
                rts: true,
            },
        ),
        (&bench.device, DEVICE_ON, &bench.library, BOTH),
        // DCD alone: recorded, nothing to relay it on.
        (
            &bench.device,
            Lines {
                dcd: true,
                ..DEVICE_ON
            },
            &bench.library,
            BOTH,
        ),
        // The library drops DTR and RTS.
        (
            &bench.library,
            Lines::default(),
            &bench.device,
            Outputs::LOW,
        ),
    ];
    for (count, (from, lines, to, expected)) in steps.into_iter().enumerate() {
        from.set_lines(lines);
        wait_until("the change is seen", DEADLINE, || {
            bench.tap.stats().line_changes == count as u64 + 1
        });
        wait_until("the change is relayed", DEADLINE, || {
            to.outputs() == expected
        });
    }
    assert!(!bench.tap.stats().connected);
    assert_eq!(bench.tap.stats().connections, 1);
    bench.tap.stop();

    let lines = spool_lines(spool.path());
    let changes = events(&lines, "lines");
    assert_eq!(changes.len(), 6);
    let sides: Vec<&str> = changes
        .iter()
        .map(|c| c["detail"]["side"].as_str().unwrap())
        .collect();
    assert_eq!(
        sides,
        ["client", "client", "device", "device", "device", "client"]
    );
    assert_eq!(changes[0]["detail"]["port"], LISTEN);
    assert_eq!(
        changes[0]["detail"]["set"],
        serde_json::json!({"port": DEVICE, "dtr": true, "rts": false})
    );
    assert_eq!(changes[4]["detail"]["set"], Value::Null, "DCD only");
    // Numbered among the reads, in the order they happened.
    let numbers: Vec<u64> = changes.iter().map(|c| c["n"].as_u64().unwrap()).collect();
    assert!(numbers.windows(2).all(|w| w[0] < w[1]), "{numbers:?}");
    // The library's end opened and closed: `open` and `close`.
    assert_eq!(events(&lines, "open").len(), 1);
    let close = events(&lines, "close");
    assert_eq!(close.len(), 1);
    assert_eq!(close[0]["detail"]["reason"], "client_closed");
}

#[test]
fn connected_follows_the_library_opening_its_end_and_nothing_depends_on_it() {
    let spool = tempfile::tempdir().unwrap();
    let bench = start(spool.path());
    bench.wait_link();
    // Not connected: bytes pass all the same.
    bench.round_trip(1);
    assert!(!bench.tap.stats().connected);
    bench.library.set_lines(LIBRARY_ON);
    wait_until("1C connected", DEADLINE, || {
        heartbeat(spool.path()).is_some_and(|h| h["connected"] == true)
    });
    let beat = heartbeat(spool.path()).unwrap();
    let conn = beat["current_conn"].as_u64().expect("a connection number");
    bench.round_trip(2);
    bench.library.set_lines(Lines::default());
    wait_until("1C gone", DEADLINE, || {
        heartbeat(spool.path()).is_some_and(|h| h["connected"] == false)
    });
    bench.round_trip(3);
    bench.tap.stop();
    let lines = spool_lines(spool.path());
    assert_eq!(link_conns(&lines), [conn]);
    let close = events(&lines, "close");
    // The bytes of the session: one round trip, two bytes each way.
    assert_eq!(close[0]["detail"]["c2d_bytes"], 2);
    assert_eq!(close[0]["detail"]["d2c_bytes"], 2);
}

#[test]
fn breaks_and_line_errors_are_counted_and_recorded_and_the_relay_goes_on() {
    let spool = tempfile::tempdir().unwrap();
    let bench = start(spool.path());
    bench.wait_link();
    bench.device.inject_errors(LineErrors {
        parity: 1,
        framing: 1,
        ..LineErrors::default()
    });
    bench.library.inject_errors(LineErrors {
        breaks: 1,
        overrun: 2,
        ..LineErrors::default()
    });
    wait_until("the errors are counted", DEADLINE, || {
        let s = bench.tap.stats();
        s.parity_errors == 1 && s.framing_errors == 1 && s.breaks == 1 && s.overruns == 2
    });
    for tag in 0..5 {
        bench.round_trip(tag);
    }
    wait_until("the heartbeat counts them", DEADLINE, || {
        heartbeat(spool.path()).is_some_and(|h| h["counters"]["parity_errors"] == 1)
    });
    let beat = heartbeat(spool.path()).unwrap();
    assert_eq!(beat["counters"]["breaks"], 1);
    assert_eq!(beat["counters"]["framing_errors"], 1);
    assert_eq!(beat["counters"]["overruns"], 2);
    assert_eq!(bench.tap.stats().ports_lost, 0);
    bench.tap.stop();
    let lines = spool_lines(spool.path());
    let errors = events(&lines, "line_error");
    assert_eq!(errors.len(), 2);
    let device = errors
        .iter()
        .find(|e| e["detail"]["side"] == "device")
        .unwrap();
    assert_eq!(device["detail"]["parity"], 1);
    assert_eq!(device["detail"]["framing"], 1);
    assert!(device["n"].as_u64().is_some());
}

#[test]
fn a_register_port_that_cannot_be_opened_is_retried_and_the_heartbeat_says_why() {
    let spool = tempfile::tempdir().unwrap();
    let opener = MemOpener::new();
    opener.wire(DEVICE).unplug();
    let bench = start_with(spool.path(), &opener, Hooks::default());
    wait_until("several attempts", DEADLINE, || {
        bench.tap.stats().port_open_failures >= 3
    });
    wait_until("the heartbeat shows it", DEADLINE, || {
        heartbeat(spool.path()).is_some_and(|h| {
            h["serial"]["device"]["open"] == false && h["serial"]["client"]["open"] == true
        })
    });
    let beat = heartbeat(spool.path()).unwrap();
    assert_eq!(beat["mode"], "serial");
    assert_eq!(beat["listening"], LISTEN);
    let why = beat["serial"]["device"]["error"].as_str().unwrap();
    assert!(
        why.contains(DEVICE) && why.contains("no such port"),
        "{why}"
    );
    // Recorded once per run of failures, not at every attempt.
    let unavailable = bench
        .tap
        .stats()
        .errors
        .iter()
        .filter(|e| e.kind == "port_unavailable")
        .count();
    assert_eq!(unavailable, 1);
    // The virtual port was opened once and kept.
    assert_eq!(bench.library.opens(), 1);

    bench.device.plug();
    bench.wait_link();
    bench.round_trip(7);
    wait_until("the heartbeat shows the port open", DEADLINE, || {
        heartbeat(spool.path()).is_some_and(|h| h["serial"]["device"]["open"] == true)
    });
    assert_eq!(
        heartbeat(spool.path()).unwrap()["serial"]["device"]["error"],
        Value::Null
    );
    assert_eq!(bench.library.opens(), 1);
    bench.tap.stop();
}

#[test]
fn a_port_that_vanishes_is_counted_recorded_and_opened_again_and_the_other_is_kept() {
    let spool = tempfile::tempdir().unwrap();
    let opener = MemOpener::new();
    opener.wire(LISTEN).set_lines(LIBRARY_ON);
    let bench = start_with(spool.path(), &opener, Hooks::default());
    bench.wait_link();
    bench.round_trip(1);

    // The register's USB adapter is pulled.
    bench.device.unplug();
    wait_until("the loss is counted", DEADLINE, || {
        bench.tap.stats().ports_lost == 1
    });
    // The library's end stays open; the register's lines it showed are gone.
    wait_until("the kept port's outputs go low", DEADLINE, || {
        bench.library.outputs() == Outputs::LOW
    });
    assert!(bench.library.is_open());
    assert!(!bench.tap.stats().connected);
    bench.device.plug();
    wait_until("the register's port is opened again", DEADLINE, || {
        bench.device.opens() == 2
    });
    bench.wait_link();
    bench.round_trip(2);
    // The library's DTR/RTS are copied again to the reopened port.
    assert_eq!(bench.device.outputs(), BOTH);
    assert!(bench.tap.stats().connected);

    // The virtual port likewise; the register's port is kept.
    bench.library.unplug();
    wait_until("the second loss is counted", DEADLINE, || {
        bench.tap.stats().ports_lost == 2
    });
    wait_until("the register's DTR/RTS go low", DEADLINE, || {
        bench.device.outputs() == Outputs::LOW
    });
    bench.library.plug();
    wait_until("the virtual port is opened again", DEADLINE, || {
        bench.library.opens() == 2
    });
    bench.wait_link();
    bench.round_trip(3);
    assert_eq!(bench.device.opens(), 2, "the register's port was kept");
    assert!(bench.device.is_open());
    let kinds: Vec<String> = bench
        .tap
        .stats()
        .errors
        .iter()
        .map(|e| e.kind.clone())
        .collect();
    assert_eq!(kinds.iter().filter(|k| *k == "port_lost").count(), 2);
    bench.tap.stop();

    let lines = spool_lines(spool.path());
    let closed = events(&lines, "ports_closed");
    let reasons: Vec<&str> = closed
        .iter()
        .map(|c| c["detail"]["reason"].as_str().unwrap())
        .collect();
    assert_eq!(reasons, ["device_error", "client_error", "stop"]);
    let conns = link_conns(&lines);
    assert_eq!(conns.len(), 3);
    assert!(conns.windows(2).all(|w| w[0] < w[1]), "{conns:?}");
    assert_eq!(events(&lines, "port_lost").len(), 2);
}

fn slow_writer_hooks() -> Hooks {
    // Every record takes the writer a full second and the queue holds one: were recording in
    // the path, each round trip would take seconds.
    Hooks {
        writer: WriterHooks {
            delay_per_item: Some(Duration::from_secs(1)),
            ..WriterHooks::default()
        },
        queue_capacity: Some(1),
        ..Hooks::default()
    }
}

#[test]
fn a_slow_spool_does_not_delay_a_byte() {
    let spool = tempfile::tempdir().unwrap();
    let bench = start_with(spool.path(), &MemOpener::new(), slow_writer_hooks());
    bench.wait_link();
    let started = Instant::now();
    let mut slowest = Duration::ZERO;
    for tag in 0..30u8 {
        let at = Instant::now();
        bench.round_trip(tag);
        slowest = slowest.max(at.elapsed());
    }
    let total = started.elapsed();
    // Generous bounds: an in-memory round trip takes microseconds; a blocking recorder would
    // need at least 30 s here.
    assert!(
        slowest < Duration::from_millis(500),
        "slowest round trip {slowest:?}"
    );
    assert!(
        total < Duration::from_secs(5),
        "30 round trips took {total:?}"
    );
    assert!(bench.tap.stats().records_dropped > 0);
    bench.tap.stop();
}

#[test]
fn a_writer_hung_at_its_disk_write_holds_nothing_the_relay_needs() {
    let spool = tempfile::tempdir().unwrap();
    let gate = maria304_tap::stop::Stop::new();
    let hooks = Hooks {
        writer: WriterHooks {
            gate: Some(gate.clone()),
            ..WriterHooks::default()
        },
        ..Hooks::default()
    };
    let bench = start_with(spool.path(), &MemOpener::new(), hooks);
    bench.wait_link();
    for tag in 0..20u8 {
        bench.round_trip(tag);
    }
    bench.library.set_lines(LIBRARY_ON);
    wait_until("a line change is relayed", DEADLINE, || {
        bench.device.outputs() == BOTH
    });
    let stats = bench.tap.stats();
    assert_eq!(
        stats.records_written, 0,
        "the writer was not hung after all"
    );
    assert_eq!(stats.records_dropped, 0);
    gate.request();
    wait_until("the writer catches up", DEADLINE, || {
        bench.tap.stats().records_written > 0
    });
    let report = bench.tap.stop();
    assert!(report.spool_flushed);
}

#[test]
fn a_writer_that_panics_ends_recording_not_the_relay() {
    let spool = tempfile::tempdir().unwrap();
    let hooks = Hooks {
        writer: WriterHooks {
            panic_on_item: Some(2),
            ..WriterHooks::default()
        },
        ..Hooks::default()
    };
    let bench = start_with(spool.path(), &MemOpener::new(), hooks);
    bench.wait_link();
    for tag in 0..10u8 {
        bench.round_trip(tag);
    }
    wait_until("the panic is recorded", DEADLINE, || {
        bench
            .tap
            .stats()
            .errors
            .iter()
            .any(|e| e.kind == "writer_panicked")
    });
    for tag in 10..20u8 {
        bench.round_trip(tag);
    }
    let stats = bench.tap.stats();
    assert_eq!(stats.records_written, 1);
    assert!(stats.records_dropped >= 20, "{stats:?}");
    let report = bench.tap.stop();
    assert!(report.session_closed && report.accept_ended);
}

#[test]
fn a_stop_leaves_both_ports_closed_with_dtr_and_rts_low_and_says_so() {
    let spool = tempfile::tempdir().unwrap();
    let opener = MemOpener::new();
    opener.wire(LISTEN).set_lines(LIBRARY_ON);
    opener.wire(DEVICE).set_lines(DEVICE_ON);
    let bench = start_with(spool.path(), &opener, Hooks::default());
    bench.wait_link();
    wait_until("the register's DTR/RTS are up", DEADLINE, || {
        bench.device.outputs() == BOTH
    });
    bench.round_trip(1);
    let started = Instant::now();
    let report = bench.tap.stop();
    assert!(started.elapsed() < Duration::from_secs(10));
    assert!(report.session_closed && report.accept_ended && report.spool_flushed);
    for wire in [&bench.device, &bench.library] {
        assert!(!wire.is_open(), "{}", wire.name());
        assert_eq!(wire.outputs(), Outputs::LOW, "{}", wire.name());
        // Lowered by the tap before the close.
        let log = wire.log();
        let lowered = log
            .iter()
            .rposition(|l| *l == Logged::Outputs(Outputs::LOW))
            .expect("DTR/RTS set low");
        let closed = log.iter().rposition(|l| *l == Logged::Closed).unwrap();
        assert!(lowered < closed, "{}: {log:?}", wire.name());
    }
    let lines = spool_lines(spool.path());
    assert_eq!(events(&lines, "close")[0]["detail"]["reason"], "stop");
    assert_eq!(
        events(&lines, "ports_closed")[0]["detail"]["reason"],
        "stop"
    );
    assert_eq!(lines.last().unwrap()["ev"], "stop");
    let beat = heartbeat(spool.path()).unwrap();
    assert_eq!(beat["counters"]["stopped"], 1);
    assert_eq!(beat["listening"], Value::Null);
    assert_eq!(beat["connected"], false);
}

#[test]
fn a_stop_does_not_wait_for_a_port_whose_driver_never_returns() {
    let spool = tempfile::tempdir().unwrap();
    let bench = start(spool.path());
    bench.wait_link();
    bench.round_trip(1);
    // The register's driver hangs: its read and its wait for a line change never come back,
    // a cancel or not.
    bench.device.hang(true);
    wait_until("both calls on the register's port hang", DEADLINE, || {
        bench.device.hung_calls() >= 2
    });
    let started = Instant::now();
    let report = bench.tap.stop();
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "{:?}",
        started.elapsed()
    );
    assert!(!report.session_closed, "the hung threads were left behind");
    assert!(report.accept_ended && report.spool_flushed);
    // The driver comes back: the threads left behind end, the port closes.
    bench.device.hang(false);
    wait_until("the port is closed", DEADLINE, || !bench.device.is_open());
    let lines = spool_lines(spool.path());
    assert_eq!(
        events(&lines, "ports_closed")[0]["detail"]["detached"],
        true
    );
}

#[test]
fn the_heartbeat_names_the_mode_the_ports_and_their_lines() {
    let spool = tempfile::tempdir().unwrap();
    let opener = MemOpener::new();
    opener.wire(DEVICE).set_lines(DEVICE_ON);
    let bench = start_with(spool.path(), &opener, Hooks::default());
    bench.wait_link();
    wait_until("the heartbeat shows the link", DEADLINE, || {
        heartbeat(spool.path()).is_some_and(|h| {
            h["serial"]["device"]["open"] == true
                && h["serial"]["client"]["open"] == true
                && h["serial"]["device"]["lines"].is_object()
        })
    });
    let beat = heartbeat(spool.path()).unwrap();
    assert_eq!(beat["mode"], "serial");
    assert_eq!(beat["listen"], LISTEN);
    assert_eq!(beat["listening"], LISTEN);
    assert_eq!(beat["device"], DEVICE);
    assert_eq!(beat["serial"]["settings"], "115200 8E2");
    assert_eq!(beat["serial"]["client"]["port"], LISTEN);
    assert_eq!(beat["serial"]["device"]["port"], DEVICE);
    assert_eq!(beat["serial"]["device"]["lines"]["cts"], true);
    assert_eq!(
        beat["serial"]["client"]["outputs"],
        serde_json::json!({"dtr": true, "rts": true})
    );
    for counter in [
        "breaks",
        "parity_errors",
        "ports_lost",
        "port_open_failures",
    ] {
        assert_eq!(beat["counters"][counter], 0, "{counter}");
    }
    // Both ports were opened with the line format asked for.
    assert_eq!(bench.device.settings(), Some(LineSettings::default()));
    assert_eq!(bench.library.settings(), Some(LineSettings::default()));

    let output = std::process::Command::new(env!("CARGO_BIN_EXE_maria304-tap"))
        .args(["status", "--spool"])
        .arg(spool.path())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0));
    let text = String::from_utf8_lossy(&output.stdout);
    for expected in [
        "mode:          serial, 115200 8E2",
        "ports:         COM11 open; COM1 open",
        "device (COM1): CTS on DSR on DCD off",
        "line errors:   0 breaks",
    ] {
        assert!(text.contains(expected), "{expected:?} not in:\n{text}");
    }
    bench.tap.stop();
    let lines = spool_lines(spool.path());
    let start = events(&lines, "start")[0];
    assert_eq!(start["detail"]["mode"], "serial");
    assert_eq!(start["detail"]["settings"], "115200 8E2");
}

#[test]
fn the_cashiers_password_reaches_the_register_but_not_the_spool() {
    let spool = tempfile::tempdir().unwrap();
    let bench = start(spool.path());
    bench.wait_link();
    let login = [
        frame(b"CSIN1", false),
        frame(b"UPAS7391046285Cashier", true),
        frame(b"SVSL8QzXw", true),
    ];
    for part in &login {
        let before = bench.device.received().len();
        // One byte at a time: the scanner sees the frame cut at every byte.
        for byte in part {
            bench.library.send(std::slice::from_ref(byte));
        }
        wait_received(&bench.device, before + part.len());
    }
    assert!(bench.device.received() == login.concat());
    bench.tap.stop();
    let lines = spool_lines(spool.path());
    let conn = link_conns(&lines)[0];
    let c2d = reassemble(&lines, conn, "c2d");
    for secret in [&b"7391046285"[..], b"QzXw"] {
        assert!(!c2d.windows(secret.len()).any(|w| w == secret));
    }
    assert!(c2d == spool_view(&login));
}

#[test]
fn a_serial_exchange_reads_back_as_probes_and_frames() {
    use maria304_tap::frames::{read_files, Crc, Entry};

    let spool = tempfile::tempdir().unwrap();
    let bench = start(spool.path());
    bench.wait_link();
    let exchange: [(&Wire, &Wire, Vec<u8>); 6] = [
        (&bench.library, &bench.device, vec![0x55]),
        // The answer to a probe: READY without a CRC.
        (&bench.device, &bench.library, frame(b"READY", false)),
        (&bench.library, &bench.device, frame(b"CSIN1", false)),
        (&bench.device, &bench.library, frame(b"DONE", true)),
        (&bench.library, &bench.device, frame(b"SYNC", true)),
        (&bench.device, &bench.library, frame(b"DONE", true)),
    ];
    for (from, to, bytes) in &exchange {
        let before = to.received().len();
        from.send(bytes);
        wait_received(to, before + bytes.len());
    }
    bench.library.set_lines(LIBRARY_ON);
    wait_until("1C connected", DEADLINE, || bench.tap.stats().connected);
    bench.tap.stop();
    let files: Vec<_> = std::fs::read_dir(spool.path())
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
        .collect();
    let report = read_files(&files).unwrap();
    let conn = link_conns(&spool_lines(spool.path()))[0];
    let summary: Vec<String> = report
        .lines
        .iter()
        .filter(|l| l.conn == conn)
        .map(|l| match &l.entry {
            Entry::Probe { dir } => format!("{} probe", dir.as_str()),
            Entry::Frame { dir, payload, crc } => format!(
                "{} {} {}",
                dir.as_str(),
                maria304_tap::frames::cp866(payload),
                crc.as_str()
            ),
            Entry::Event { ev, .. } => format!("event {ev}"),
            other => format!("{other:?}"),
        })
        .collect();
    assert_eq!(
        summary,
        [
            "event ports_open",
            "c2d probe",
            "d2c READY none",
            "c2d CSIN1 none",
            "d2c DONE ok",
            "c2d SYNC ok",
            "d2c DONE ok",
            "event lines",
            "event open",
            "event close",
            "event ports_closed",
        ]
    );
    // Nothing of a frame is lost to a probe: every frame came back with a verdict.
    assert!(report
        .lines
        .iter()
        .all(|l| !matches!(l.entry, Entry::Frame { crc: Crc::Bad, .. })));
}

#[test]
fn the_heartbeat_says_whether_the_service_manager_runs_the_tap() {
    for service in [None, Some("PrroMaria304Tap")] {
        let spool = tempfile::tempdir().unwrap();
        let opener = MemOpener::new();
        let mut config = serial_config(spool.path(), &opener, Hooks::default());
        config.service_name = service.map(str::to_owned);
        let tap = Tap::start(config).expect("start the tap");
        wait_until("a heartbeat", DEADLINE, || {
            heartbeat(spool.path()).is_some()
        });
        let beat = heartbeat(spool.path()).unwrap();
        assert_eq!(beat["service"], service.map_or(Value::Null, Value::from));
        tap.stop();
    }
}

/// The real ports (Windows CI only): a COM port that does not exist is an error with the
/// reason — and the serial tap keeps trying, saying why.
#[cfg(windows)]
#[test]
fn on_windows_a_missing_com_port_is_reported_not_a_panic() {
    use maria304_tap::serial::system_opener;

    let opened = system_opener().open("COM250", &LineSettings::default(), Outputs::LOW);
    let error = opened.err().expect("no COM250 on a build machine");
    // What Windows says is not pinned here (not seen yet); that it says something is.
    assert!(!error.to_string().is_empty());
    println!("COM250: {error}");

    let spool = tempfile::tempdir().unwrap();
    let mut config = Config::serial(
        SerialConfig {
            listen_port: "COM249".to_owned(),
            device_port: "COM250".to_owned(),
            settings: LineSettings::default(),
        },
        spool.path(),
    );
    config.hooks.bind_retry = Some(Duration::from_millis(50));
    let tap = Tap::start(config).unwrap();
    wait_until("both ports are shown missing", DEADLINE, || {
        heartbeat(spool.path()).is_some_and(|h| {
            h["serial"]["client"]["error"].is_string() && h["serial"]["device"]["error"].is_string()
        })
    });
    let report = tap.stop();
    assert!(report.accept_ended && report.spool_flushed);
}
