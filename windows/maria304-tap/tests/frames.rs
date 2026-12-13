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
