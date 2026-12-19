//! The offline reader puts frames back together from a spool: split across reads, several in
//! one read, CRC good / bad / absent / hidden password, junk, a cut-off end, a hole.

mod common;

use std::path::Path;
use std::process::Command;

use common::frame;
use maria304_tap::frames::{read_files, Crc, Entry};
use maria304_tap::redact::Redactor;
use maria304_tap::spool::{hex, Dir};
use serde_json::Value;

fn read_line(conn: u64, n: u64, dir: &str, bytes: &[u8]) -> String {
    format!(
        "{{\"v\":1,\"ts\":\"2026-12-13T10:00:{:02}.000+02:00\",\"conn\":{conn},\"n\":{n},\"dir\":\"{dir}\",\"hex\":\"{}\"}}\n",
        n % 60,
        hex(bytes)
    )
}

fn event_line(conn: u64, ev: &str) -> String {
    format!(
        "{{\"v\":1,\"ts\":\"2026-12-13T10:00:00.000+02:00\",\"conn\":{conn},\"ev\":\"{ev}\",\"detail\":{{}}}}\n"
    )
}

/// A day as the tap would have written it.
fn write_spool(path: &Path) {
    let csin = frame(b"CSIN1", false);
    let mut upas = frame(b"UPAS0123456789\x8A\xA0\xE1\xA8\xE0", true);
    Redactor::new().redact(&mut upas);
    let mut bad_done = frame(b"DONE", true);
    let last = bad_done.len() - 1;
    bad_done[last] ^= 0x01;
    let fisc = frame(b"FISC0000001000\x8F\xA0\xAB\xEF\xAD\xA8\xE6\xEF", true);
    let mut text = String::new();
    text += &event_line(0, "start");
    text += &event_line(7, "open");
    text += &read_line(7, 0, "c2d", &csin[..3]);
    text += &read_line(7, 1, "c2d", &csin[3..]);
    text += &read_line(7, 2, "d2c", &frame(b"DONE", true));
    text += &read_line(7, 3, "c2d", &upas);
    text += &read_line(
        7,
        4,
        "d2c",
        &[frame(b"DONE", true), frame(b"SOFTBLOCK", true)].concat(),
    );
    text += &read_line(
        7,
        5,
        "c2d",
        &[frame(b"PREP1", true), fisc[..3].to_vec()].concat(),
    );
    text += &read_line(7, 6, "c2d", &fisc[3..]);
    text += &read_line(7, 7, "d2c", &bad_done);
    text += &read_line(
        7,
        8,
        "d2c",
        &[vec![0x55, 0x55], frame(b"READY", true)].concat(),
    );
    text += &read_line(7, 9, "c2d", &[0xFD, b'C', b'O', b'M']);
    text += &event_line(7, "close");
    // A connection with a hole: read 1 was dropped.
    text += &read_line(8, 0, "c2d", &frame(b"CSIN1", false));
    text += &read_line(8, 2, "c2d", &frame(b"NREP", true));
    text += "{\"v\":1,\"ts\":\"2026-12-13T10:01"; // torn by a power loss
    std::fs::write(path, text).unwrap();
}

fn frame_of(entry: &Entry) -> Option<(Dir, String, Crc)> {
    match entry {
        Entry::Frame { dir, payload, crc } => {
            Some((*dir, maria304_tap::frames::cp866(payload), *crc))
        }
        _ => None,
    }
}

#[test]
fn frames_come_back_whole_in_order_with_their_crc_verdict() {
    let place = tempfile::tempdir().unwrap();
    let path = place.path().join("frames-20261213.jsonl");
    write_spool(&path);
    let report = read_files(&[path]).unwrap();
    assert_eq!(report.unreadable_lines, 1);

    let conn7: Vec<_> = report.lines.iter().filter(|l| l.conn == 7).collect();
    let summary: Vec<String> = conn7
        .iter()
        .map(|line| match &line.entry {
            Entry::Event { ev, .. } => format!("event {ev}"),
            Entry::Junk { dir, bytes } => format!("{} junk {}", dir.as_str(), hex(bytes)),
            Entry::Truncated { dir, bytes } => {
                format!("{} truncated {}", dir.as_str(), hex(bytes))
            }
            Entry::Gap { missing } => format!("gap {missing}"),
            entry => {
                let (dir, text, crc) = frame_of(entry).unwrap();
                format!("{} {text} {}", dir.as_str(), crc.as_str())
            }
        })
        .collect();
    assert_eq!(
        summary,
        [
            "event open",
            "c2d CSIN1 none",
            "d2c DONE ok",
            "c2d UPAS**********Касир redacted",
            "d2c DONE ok",
            "d2c SOFTBLOCK ok",
            "c2d PREP1 ok",
            "c2d FISC0000001000Паляниця ok",
            "d2c DONE bad",
            "d2c junk 5555",
            "d2c READY ok",
            "c2d truncated fd434f4d",
            "event close",
        ]
    );
    // Each frame carries the read that completed it: CSIN1 ended in read 1, FISC in read 6.
    let n_of = |text: &str| {
        conn7
            .iter()
            .find(|l| frame_of(&l.entry).is_some_and(|(_, t, _)| t == text))
            .and_then(|l| l.n)
    };
    assert_eq!(n_of("CSIN1"), Some(1));
    assert_eq!(n_of("FISC0000001000Паляниця"), Some(6));

    let conn8: Vec<_> = report.lines.iter().filter(|l| l.conn == 8).collect();
    assert_eq!(conn8.len(), 3);
    assert_eq!(conn8[1].entry, Entry::Gap { missing: 1 });
    assert_eq!(frame_of(&conn8[2].entry).unwrap().1, "NREP");
}

#[test]
fn the_frames_command_prints_one_line_per_frame() {
    let place = tempfile::tempdir().unwrap();
    let path = place.path().join("frames-20261213.jsonl");
    write_spool(&path);
    let output = Command::new(env!("CARGO_BIN_EXE_maria304-tap"))
        .args(["frames", "--spool"])
        .arg(&path)
        .output()
        .unwrap();
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).unwrap();
    for expected in [
        " #7 c2d CSIN crc=none \"1\" 31",
        " #7 c2d UPAS crc=redacted \"**********Касир\" ",
        " #7 d2c DONE crc=bad \"\" ",
        " #7 d2c junk 5555",
        " #7 c2d truncated fd434f4d",
        " #7 event open {}",
        " #8 gap: 1 read(s) missing",
    ] {
        assert!(text.contains(expected), "{expected:?} not in:\n{text}");
    }
    assert!(String::from_utf8_lossy(&output.stderr).contains("1 spool line(s) could not be read"));

    let output = Command::new(env!("CARGO_BIN_EXE_maria304-tap"))
        .args(["frames", "--json", "--spool"])
        .arg(&path)
        .output()
        .unwrap();
    assert!(output.status.success());
    let lines: Vec<Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let fisc = lines
        .iter()
        .find(|l| l["cmd"] == "FISC")
        .expect("the FISC frame");
    assert_eq!(fisc["dir"], "c2d");
    assert_eq!(fisc["crc"], "ok");
    assert_eq!(fisc["text"], "0000001000Паляниця");
    assert_eq!(
        fisc["hex"],
        hex(b"0000001000\x8F\xA0\xAB\xEF\xAD\xA8\xE6\xEF")
    );
    assert_eq!(fisc["n"], 6);
    assert_eq!(fisc["conn"], 7);
}

#[test]
fn a_recording_made_by_the_tap_reads_back_as_the_frames_that_were_sent() {
    use std::io::Write;

    use common::*;
    use maria304_tap::tap::Hooks;

    let spool = tempfile::tempdir().unwrap();
    let device = FakeDevice::start();
    let (tap, addr) = start_tap(&device.addr.to_string(), spool.path(), Hooks::default());
    let mut one_c = client(addr);
    let mut dev = device.accept();
    let requests = [
        frame(b"CSIN1", false),
        frame(b"UPAS1111111111Cashier", true),
        frame(b"SVSL1QzXw", true),
        frame(b"PREP1", true),
        frame(b"COMP0000002500", true),
    ];
    for request in &requests {
        // Each request in two writes, to split it across reads.
        let (a, b) = request.split_at(request.len() / 2);
        one_c.write_all(a).unwrap();
        one_c.write_all(b).unwrap();
        assert!(read_exact(&mut dev, request.len()) == *request);
        let answer = frame(b"DONE", true);
        dev.write_all(&answer).unwrap();
        assert!(read_exact(&mut one_c, answer.len()) == answer);
    }
    drop(one_c);
    drop(dev);
    assert!(tap.wait_idle(DEADLINE));
    tap.stop();

    let files: Vec<_> = std::fs::read_dir(spool.path())
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
        .collect();
    let report = read_files(&files).unwrap();
    let frames: Vec<(Dir, String, Crc)> = report
        .lines
        .iter()
        .filter_map(|l| frame_of(&l.entry))
        .collect();
    let expected: Vec<(Dir, String, Crc)> = vec![
        (Dir::C2d, "CSIN1".into(), Crc::None),
        (Dir::D2c, "DONE".into(), Crc::Ok),
        (Dir::C2d, "UPAS**********Cashier".into(), Crc::Redacted),
        (Dir::D2c, "DONE".into(), Crc::Ok),
        (Dir::C2d, "SVSL*****".into(), Crc::Redacted),
        (Dir::D2c, "DONE".into(), Crc::Ok),
        (Dir::C2d, "PREP1".into(), Crc::Ok),
        (Dir::D2c, "DONE".into(), Crc::Ok),
        (Dir::C2d, "COMP0000002500".into(), Crc::Ok),
        (Dir::D2c, "DONE".into(), Crc::Ok),
    ];
    assert_eq!(frames, expected);
}

fn wire_event_line(conn: u64, n: u64, ev: &str) -> String {
    format!(
        "{{\"v\":1,\"ts\":\"2026-12-13T10:00:{:02}.000+02:00\",\"conn\":{conn},\"n\":{n},\"ev\":\"{ev}\",\"detail\":{{}}}}\n",
        n % 60
    )
}

/// A serial link's spool: reads numbered from 0 in the order given, with numbered events.
struct SerialSpool {
    text: String,
    n: u64,
    /// Bytes of 1C's direction so far.
    c2d: u64,
}

impl SerialSpool {
    const CONN: u64 = 3;

    fn new() -> Self {
        Self {
            text: String::new(),
            n: 0,
            c2d: 0,
        }
    }

    fn read(&mut self, dir: &str, bytes: &[u8]) -> &mut Self {
        self.text += &read_line(Self::CONN, self.n, dir, bytes);
        self.n += 1;
        if dir == "c2d" {
            self.c2d += bytes.len() as u64;
        }
        self
    }

    fn event(&mut self, ev: &str) -> &mut Self {
        self.text += &wire_event_line(Self::CONN, self.n, ev);
        self.n += 1;
        self
    }

    fn summary(&self) -> Vec<String> {
        let place = tempfile::tempdir().unwrap();
        let path = place.path().join("frames-20261213.jsonl");
        std::fs::write(&path, &self.text).unwrap();
        let report = read_files(&[path]).unwrap();
        assert_eq!(report.unreadable_lines, 0);
        report
            .lines
            .iter()
            .map(|line| match &line.entry {
                Entry::Event { ev, .. } => format!("event {ev}"),
                Entry::Junk { dir, bytes } => format!("{} junk {}", dir.as_str(), hex(bytes)),
                Entry::Truncated { dir, bytes } => {
                    format!("{} truncated {}", dir.as_str(), hex(bytes))
                }
                Entry::Gap { missing } => format!("gap {missing}"),
                Entry::Probe { dir } => format!("{} probe", dir.as_str()),
                Entry::Empty { dir, crc } => format!("{} empty {}", dir.as_str(), crc.as_str()),
                Entry::Unparsed { dir, offset, bytes } => {
                    format!("{} unparsed at {offset} {}", dir.as_str(), hex(bytes))
                }
                Entry::Binary { dir, offset, bytes } => {
                    format!("{} binary {} at {offset}", dir.as_str(), bytes.len())
                }
                entry => {
                    let (dir, text, crc) = frame_of(entry).unwrap();
                    format!("{} {text} {}", dir.as_str(), crc.as_str())
                }
            })
            .collect()
    }
}

/// A session with CRC on both ways, as after `CSIN1`.
fn session_with_crc(spool: &mut SerialSpool) {
    spool
        .read("c2d", &frame(b"CSIN1", false))
        .read("d2c", &frame(b"DONE", true))
        .read("c2d", &frame(b"SYNC", true))
        .read("d2c", &frame(b"DONE", true));
}

const SESSION: [&str; 4] = [
    "c2d CSIN1 none",
    "d2c DONE ok",
    "c2d SYNC ok",
    "d2c DONE ok",
];

#[test]
fn a_probe_is_its_own_item_and_the_ready_that_answers_it_has_no_crc() {
    let mut spool = SerialSpool::new();
    session_with_crc(&mut spool);
    // The library starts over: a probe, the register's READY without a CRC, CSIN1 again.
    spool
        .read("c2d", &[0x55])
        .read("d2c", &frame(b"READY", false))
        .read("c2d", &frame(b"CSIN1", false))
        .read("d2c", &frame(b"DONE", true))
        // Two probes and a frame in one read: never glued together.
        .read("c2d", &[&[0x55, 0x55][..], &frame(b"SYNC", true)].concat())
        .read("d2c", &frame(b"READY", false))
        .read("d2c", &frame(b"DONE", true));
    let mut expected: Vec<&str> = SESSION.to_vec();
    expected.extend([
        "c2d probe",
        "d2c READY none",
        "c2d CSIN1 none",
        "d2c DONE ok",
        "c2d probe",
        "c2d probe",
        "c2d SYNC ok",
        "d2c READY none",
        "d2c DONE ok",
    ]);
    assert_eq!(spool.summary(), expected);
}

#[test]
fn a_probe_right_after_a_frame_is_not_taken_for_its_crc() {
    let mut spool = SerialSpool::new();
    session_with_crc(&mut spool);
    // CRC is on in 1C's direction, but this frame carries none: a probe follows it at once.
    spool
        .read("c2d", &[frame(b"PREP1", false), vec![0x55]].concat())
        .read("d2c", &frame(b"READY", false))
        .read("c2d", &frame(b"CSIN1", false));
    let mut expected: Vec<&str> = SESSION.to_vec();
    expected.extend([
        "c2d PREP1 none",
        "c2d probe",
        "d2c READY none",
        "c2d CSIN1 none",
    ]);
    assert_eq!(spool.summary(), expected);
}

#[test]
fn an_empty_packet_and_a_short_one_stand_alone() {
    let mut spool = SerialSpool::new();
    session_with_crc(&mut spool);
    let offset = spool.c2d;
    spool
        // After a time-out: an empty packet, then an answer, in one read.
        .read(
            "d2c",
            &[&[0xFD, 0x01, 0xFE][..], &frame(b"DONE", true)].concat(),
        )
        // A packet whose 0xFE comes too early for a frame: layout unknown.
        .read(
            "c2d",
            &[&[0xFD, 0x41, 0x42, 0xFE][..], &frame(b"PREP1", true)].concat(),
        )
        .read("d2c", &frame(b"DONE", true));
    let unparsed = format!("c2d unparsed at {offset} fd4142fe");
    let mut expected: Vec<&str> = SESSION.to_vec();
    expected.extend([
        "d2c empty none",
        "d2c DONE ok",
        unparsed.as_str(),
        "c2d PREP1 ok",
        "d2c DONE ok",
    ]);
    assert_eq!(spool.summary(), expected);
}

#[test]
fn the_data_after_an_lbmp_answer_is_one_binary_item_never_frames() {
    let mut spool = SerialSpool::new();
    session_with_crc(&mut spool);
    spool
        .read("c2d", &frame(b"LBMP0001", true))
        .read("d2c", &frame(b"LBMP", true));
    let offset = spool.c2d;
    // A logo: bytes that look like frames, probes and frame ends, over three reads.
    let mut logo = frame(b"DONE", true);
    logo.extend([0x55, 0x55, 0xFD, 0x01, 0xFE, 0x00, 0xFF]);
    logo.extend((0..=255u8).cycle().take(300));
    let (a, rest) = logo.split_at(7);
    let (b, c) = rest.split_at(100);
    spool
        .read("c2d", a)
        .read("c2d", b)
        .read("c2d", c)
        // The register answers: the data is over, 1C's frames are frames again.
        .read("d2c", &frame(b"DONE", true))
        .read("c2d", &frame(b"LFNT01", true))
        .read("d2c", &frame(b"LFNT", true))
        .read("c2d", &[0xFD; 40])
        .read("d2c", &frame(b"DONE", true))
        .read("c2d", &frame(b"PREP1", true));
    let binary = format!("c2d binary {} at {offset}", logo.len());
    let font = format!(
        "c2d binary 40 at {}",
        offset + logo.len() as u64 + frame(b"LFNT01", true).len() as u64
    );
    let mut expected: Vec<&str> = SESSION.to_vec();
    expected.extend([
        "c2d LBMP0001 ok",
        "d2c LBMP ok",
        binary.as_str(),
        "d2c DONE ok",
        "c2d LFNT01 ok",
        "d2c LFNT ok",
        font.as_str(),
        "d2c DONE ok",
        "c2d PREP1 ok",
    ]);
    assert_eq!(spool.summary(), expected);
}

#[test]
fn numbered_events_stand_among_the_frames_and_are_no_hole() {
    let mut spool = SerialSpool::new();
    spool
        .event("ports_open")
        .read("c2d", &[0x55])
        .event("lines")
        .read("d2c", &frame(b"READY", false))
        .event("open");
    // A record lost between two numbered events: one hole.
    spool.n += 1;
    spool.event("close").read("c2d", &frame(b"CSIN1", false));
    assert_eq!(
        spool.summary(),
        [
            "event ports_open",
            "c2d probe",
            "event lines",
            "d2c READY none",
            "event open",
            "gap 1",
            "event close",
            "c2d CSIN1 none",
        ]
    );
}

/// An exchange read one byte at a time (as a real COM port hands it over), hidden as the
/// forwarding threads hide it, every read 1 ms after the one before; one read lost between the
/// register's last two answers; a `close` at the end.
fn one_byte_reads() -> Vec<maria304_tap::spool::Item> {
    use maria304_tap::spool::Item;
    use std::time::{Duration, SystemTime};

    let base = SystemTime::UNIX_EPOCH + Duration::from_millis(1_765_620_015_123);
    let parts = [
        (Dir::C2d, frame(b"CSIN1", false)),
        (Dir::D2c, frame(b"DONE", true)),
        (Dir::C2d, frame(b"UPAS0123456789Cashier", true)),
        (Dir::D2c, frame(b"DONE", true)),
        (Dir::C2d, frame(b"PREP1", true)),
        (Dir::D2c, frame(b"DONE", true)),
        (Dir::D2c, frame(b"SOFTBLOCK", true)),
    ];
    let mut redactors = [Redactor::new(), Redactor::new()];
    let mut items = Vec::new();
    let mut n = 0u64;
    for (index, (dir, bytes)) in parts.iter().enumerate() {
        if index == 6 {
            // A read the spool lost: the two answers around it must not join.
            n += 1;
        }
        for &byte in bytes {
            let mut copy = vec![byte];
            redactors[usize::from(*dir == Dir::D2c)].redact(&mut copy);
            items.push(Item::Bytes {
                conn: 9,
                n,
                dir: *dir,
                at: base + Duration::from_millis(n),
                bytes: copy,
            });
            n += 1;
        }
    }
    items.push(Item::Event {
        conn: 9,
        n: None,
        at: base + Duration::from_millis(n),
        ev: "close",
        detail: serde_json::json!({"reason": "client_closed"}),
    });
    items
}

#[test]
fn a_merged_spool_reads_back_exactly_as_one_line_per_read() {
    use maria304_tap::spool::{line, Merger};

    let place = tempfile::tempdir().unwrap();
    let per_read = place.path().join("per-read.jsonl");
    let merged = place.path().join("merged.jsonl");
    let per_read_text: String = one_byte_reads().iter().map(line).collect();
    let mut merger = Merger::default();
    let mut merged_text = String::new();
    for item in one_byte_reads() {
        for item in merger.push(item).iter().flatten() {
            merged_text += &line(item);
        }
    }
    merged_text.extend(merger.take().as_ref().map(line));
    std::fs::write(&per_read, &per_read_text).unwrap();
    std::fs::write(&merged, &merged_text).unwrap();
    // Each frame is one run — the two answers around the lost read too: the numbering breaks
    // there — and the event one line.
    assert_eq!(merged_text.lines().count(), 8, "{merged_text}");
    assert_eq!(per_read_text.lines().count(), 86);
    // The password, split over 26 one-byte reads, stays hidden in the merged line.
    assert!(merged_text.contains(&format!("\"hex\":\"{}", hex(b"\xFDUPAS**********"))));
    assert!(!merged_text.contains(&hex(b"0123456789")));

    // The bytes, put back together in `n` order, are the same.
    let values = |text: &str| -> Vec<Value> {
        text.lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    };
    for dir in ["c2d", "d2c"] {
        assert!(
            common::reassemble(&values(&merged_text), 9, dir)
                == common::reassemble(&values(&per_read_text), 9, dir),
            "{dir}"
        );
    }

    // The reader gives the very same lines — the frames, the one hole, the times and numbers
    // of the reads that completed them (each frame ends where its run does).
    let one = read_files(&[per_read]).unwrap();
    let joined = read_files(&[merged]).unwrap();
    assert_eq!(joined.unreadable_lines, 0);
    assert_eq!(joined.lines, one.lines);
    let summary: Vec<String> = joined
        .lines
        .iter()
        .map(|line| match &line.entry {
            Entry::Event { ev, .. } => format!("event {ev}"),
            Entry::Gap { missing } => format!("gap {missing}"),
            entry => {
                let (dir, text, crc) = frame_of(entry).expect("only frames");
                format!("{} {text} {}", dir.as_str(), crc.as_str())
            }
        })
        .collect();
    assert_eq!(
        summary,
        [
            "c2d CSIN1 none",
            "d2c DONE ok",
            "c2d UPAS**********Cashier redacted",
            "d2c DONE ok",
            "c2d PREP1 ok",
            "d2c DONE ok",
            "gap 1",
            "d2c SOFTBLOCK ok",
            "event close",
        ]
    );
}
