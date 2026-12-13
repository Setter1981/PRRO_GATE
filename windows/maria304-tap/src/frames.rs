//! The OFFLINE reader: a spool back into Maria frames (`maria304-tap frames`).
//!
//! It puts each connection's two byte streams back together from the spool's reads (in `n`
//! order) and cuts them into frames: `0xFD <payload 4..=252 bytes> <len = payload + 1> 0xFE
//! [crc16, little-endian]`. That layout, the CRC and the CP866 table are re-implemented here
//! from `rust/maria304_driver/src/wire/{codec,crc,cp866}.rs` (the tap depends on nothing of
//! the driver's); the first `0xFE` with a consistent length byte ends a frame, as there.
//!
//! Whether a frame carries a CRC is not in the frame: CRC is on after `CSIN1` (both ways).
//! The reader decides per frame: when the two bytes after `0xFE` make the CRC check out, they
//! are its CRC (`ok`) and that direction is known to use CRC from then on (1C's direction
//! also from the frame after its `CSIN1`); in a direction known to use CRC a frame whose two
//! bytes do not check out is `bad`; otherwise the frame has none (`none`). A `UPAS` or `SVSL`
//! frame whose password (and CRC) the tap hid cannot check out — it is shown as `redacted`,
//! not `bad` (see [`crate::redact`]). Bytes outside any frame are shown as `junk`, a frame cut by the
//! end of the connection as `truncated`. When reads of a connection are missing from the
//! spool (records dropped), both streams restart after the hole and a `gap` line says so.

use std::collections::{HashMap, VecDeque};
use std::io::{self, BufRead};
use std::path::PathBuf;

use serde_json::{json, Value};

use crate::spool::{hex, unhex, Dir};

/// Frame start marker.
pub const START: u8 = 0xFD;
/// Frame end marker.
pub const END: u8 = 0xFE;
pub const MIN_PAYLOAD: usize = 4;
pub const MAX_PAYLOAD: usize = 252;

/// The Maria CRC-16 (port of `Resonance.EKKR.Message.ComputeCRC`, as `wire/crc.rs`).
/// A frame followed by its own CRC bytes (little-endian) gives 0.
pub fn crc16(data: &[u8]) -> u16 {
    let mut crc: u16 = 0;
    for &b in data {
        crc ^= u16::from(b);
        let a = (crc ^ (crc << 4)) & 0x00FF;
        crc = (crc >> 8) ^ (a << 8) ^ (a << 3) ^ (a >> 4);
    }
    crc
}

/// CP866 with the Ukrainian letters, as `wire/cp866.rs` decodes it; unknown bytes are `?`.
pub fn cp866(bytes: &[u8]) -> String {
    bytes.iter().map(|&b| cp866_char(b)).collect()
}

fn cp866_char(b: u8) -> char {
    const UPPER_A: [char; 16] = [
        'А', 'Б', 'В', 'Г', 'Д', 'Е', 'Ж', 'З', 'И', 'Й', 'К', 'Л', 'М', 'Н', 'О', 'П',
    ];
    const UPPER_R: [char; 16] = [
        'Р', 'С', 'Т', 'У', 'Ф', 'Х', 'Ц', 'Ч', 'Ш', 'Щ', 'Ъ', 'Ы', 'Ь', 'Э', 'Ю', 'Я',
    ];
    const LOWER_A: [char; 16] = [
        'а', 'б', 'в', 'г', 'д', 'е', 'ж', 'з', 'и', 'й', 'к', 'л', 'м', 'н', 'о', 'п',
    ];
    const LOWER_R: [char; 16] = [
        'р', 'с', 'т', 'у', 'ф', 'х', 'ц', 'ч', 'ш', 'щ', 'ъ', 'ы', 'ь', 'э', 'ю', 'я',
    ];
    match b {
        0x00..=0x7F => char::from(b),
        0x80..=0x8F => UPPER_A[usize::from(b - 0x80)],
        0x90..=0x9F => UPPER_R[usize::from(b - 0x90)],
        0xA0..=0xAF => LOWER_A[usize::from(b - 0xA0)],
        0xE0..=0xEF => LOWER_R[usize::from(b - 0xE0)],
        0xF0 => 'Ё',
        0xF1 => 'ё',
        0xF2 => 'Є',
        0xF3 => 'є',
        0xF4 => 'Ї',
        0xF5 => 'ї',
        0xF6 => 'Ў',
        0xF7 => 'ў',
        0xB8 => 'І',
        0xB9 => 'і',
        0xBA => 'Ґ',
        0xBB => 'ґ',
        _ => '?',
    }
}

/// What the CRC of a frame says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Crc {
    Ok,
    Bad,
    /// The frame carries none.
    None,
    /// A login frame whose password the tap hid: its CRC cannot check out.
    Redacted,
}

impl Crc {
    pub fn as_str(self) -> &'static str {
        match self {
            Crc::Ok => "ok",
            Crc::Bad => "bad",
            Crc::None => "none",
            Crc::Redacted => "redacted",
        }
    }
}

/// One line of the reader's output.
#[derive(Debug, Clone, PartialEq)]
pub enum Entry {
    Frame {
        dir: Dir,
        payload: Vec<u8>,
        crc: Crc,
    },
    /// Bytes outside any frame.
    Junk { dir: Dir, bytes: Vec<u8> },
    /// The connection (or a gap) ended inside a frame.
    Truncated { dir: Dir, bytes: Vec<u8> },
    /// Reads of this connection missing from the spool; the streams restart after it.
    Gap { missing: u64 },
    /// A spool event (`open`, `close`, …).
    Event { ev: String, detail: Value },
}

#[derive(Debug, Clone, PartialEq)]
pub struct Line {
    /// The spool timestamp of the read that completed it (events: their own).
    pub ts: String,
    pub conn: u64,
    /// The read (`n`) that completed it; none for events.
    pub n: Option<u64>,
    pub entry: Entry,
}

impl Line {
    /// The command: the first four characters of a frame's payload.
    pub fn command(&self) -> Option<String> {
        match &self.entry {
            Entry::Frame { payload, .. } => Some(cp866(&payload[..MIN_PAYLOAD.min(payload.len())])),
            _ => None,
        }
    }

    /// One human-readable line.
    pub fn render_text(&self) -> String {
        let conn = self.conn;
        match &self.entry {
            Entry::Frame { dir, payload, crc } => {
                let body = &payload[MIN_PAYLOAD.min(payload.len())..];
                format!(
                    "{} #{conn} {} {} crc={} {:?} {}",
                    self.ts,
                    dir.as_str(),
                    self.command().unwrap_or_default().escape_debug(),
                    crc.as_str(),
                    cp866(body),
                    hex(body)
                )
            }
            Entry::Junk { dir, bytes } => {
                format!("{} #{conn} {} junk {}", self.ts, dir.as_str(), hex(bytes))
            }
            Entry::Truncated { dir, bytes } => {
                format!("{} #{conn} {} truncated {}", self.ts, dir.as_str(), hex(bytes))
            }
            Entry::Gap { missing } => format!(
                "{} #{conn} gap: {missing} read(s) missing from the spool; both streams restart here",
                self.ts
            ),
            Entry::Event { ev, detail } => format!("{} #{conn} event {ev} {detail}", self.ts),
        }
    }

    /// One JSON object.
    pub fn render_json(&self) -> Value {
        let mut line = json!({"ts": self.ts, "conn": self.conn, "n": self.n});
        match &self.entry {
            Entry::Frame { dir, payload, crc } => {
                let body = &payload[MIN_PAYLOAD.min(payload.len())..];
                line["kind"] = json!("frame");
                line["dir"] = json!(dir.as_str());
                line["cmd"] = json!(self.command());
                line["text"] = json!(cp866(body));
                line["hex"] = json!(hex(body));
                line["crc"] = json!(crc.as_str());
            }
            Entry::Junk { dir, bytes } | Entry::Truncated { dir, bytes } => {
                let kind = if matches!(self.entry, Entry::Junk { .. }) {
                    "junk"
                } else {
                    "truncated"
                };
                line["kind"] = json!(kind);
                line["dir"] = json!(dir.as_str());
                line["hex"] = json!(hex(bytes));
            }
            Entry::Gap { missing } => {
                line["kind"] = json!("gap");
                line["missing"] = json!(missing);
            }
            Entry::Event { ev, detail } => {
                line["kind"] = json!("event");
                line["ev"] = json!(ev);
                line["detail"] = detail.clone();
            }
        }
        line
    }
}

/// What the reader found.
#[derive(Debug, Default)]
pub struct Report {
    pub lines: Vec<Line>,
    /// Spool lines that are not valid spool lines (a torn last line, say) — skipped.
    pub unreadable_lines: u64,
}

struct Chunk {
    n: u64,
    dir: Dir,
    ts: String,
    bytes: Vec<u8>,
}

#[derive(Default)]
struct Conn {
    reads: Vec<Chunk>,
    /// (ts, ev, detail), in file order.
    events: Vec<(String, String, Value)>,
}

/// Read spool files, in the order given (a connection may run past midnight into the next
/// day's file).
pub fn read_files(paths: &[PathBuf]) -> io::Result<Report> {
    let mut order: Vec<u64> = Vec::new();
    let mut conns: HashMap<u64, Conn> = HashMap::new();
    let mut unreadable = 0;
    for path in paths {
        let file = std::fs::File::open(path)
            .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", path.display())))?;
        for line in io::BufReader::new(file).split(b'\n') {
            let line = line?;
            if line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            match parse_line(&line) {
                Some((conn, item)) => {
                    let entry = conns.entry(conn).or_insert_with(|| {
                        order.push(conn);
                        Conn::default()
                    });
                    match item {
                        Parsed::Read(read) => entry.reads.push(read),
                        Parsed::Event(ts, ev, detail) => entry.events.push((ts, ev, detail)),
                    }
                }
                None => unreadable += 1,
            }
        }
    }
    let mut report = Report {
        lines: Vec::new(),
        unreadable_lines: unreadable,
    };
    for conn in order {
        let data = conns.remove(&conn).unwrap_or_default();
        report.lines.extend(assemble(conn, data));
    }
    Ok(report)
}

enum Parsed {
    Read(Chunk),
    Event(String, String, Value),
}

fn parse_line(raw: &[u8]) -> Option<(u64, Parsed)> {
    let value: Value = serde_json::from_slice(raw).ok()?;
    if value.get("v")?.as_u64()? != 1 {
        return None;
    }
    let ts = value.get("ts")?.as_str()?.to_owned();
    let conn = value.get("conn")?.as_u64()?;
    if let Some(ev) = value.get("ev").and_then(Value::as_str) {
        let detail = value.get("detail").cloned().unwrap_or(Value::Null);
        return Some((conn, Parsed::Event(ts, ev.to_owned(), detail)));
    }
    Some((
        conn,
        Parsed::Read(Chunk {
            n: value.get("n")?.as_u64()?,
            dir: Dir::parse(value.get("dir")?.as_str()?)?,
            ts,
            bytes: unhex(value.get("hex")?.as_str()?)?,
        }),
    ))
}

/// A part of a stream and the read it came from.
struct Segment {
    len: usize,
    n: u64,
    ts: String,
}

#[derive(Default)]
struct Stream {
    bytes: Vec<u8>,
    segments: VecDeque<Segment>,
}

impl Stream {
    fn push(&mut self, read: &Chunk) {
        if read.bytes.is_empty() {
            return;
        }
        self.bytes.extend_from_slice(&read.bytes);
        self.segments.push_back(Segment {
            len: read.bytes.len(),
            n: read.n,
            ts: read.ts.clone(),
        });
    }

    /// Take the first `count` bytes; with the read their last byte came in.
    fn take(&mut self, count: usize) -> (Vec<u8>, u64, String) {
        let taken: Vec<u8> = self.bytes.drain(..count).collect();
        let mut left = count;
        let mut last = (0, String::new());
        while left > 0 {
            let Some(segment) = self.segments.front_mut() else {
                break;
            };
            last = (segment.n, segment.ts.clone());
            if segment.len <= left {
                left -= segment.len;
                self.segments.pop_front();
            } else {
                segment.len -= left;
                left = 0;
            }
        }
        (taken, last.0, last.1)
    }
}

enum Found {
    /// A frame whose `0xFE` is at this index.
    Frame(usize),
    NeedMore,
    /// No frame can start at the first byte.
    NoFrame,
}

/// As `wire::codec::decode_frame`'s search: the first `0xFE` whose preceding byte equals its
/// index - 1 (payload length + 1), with the payload 4..=252 bytes.
fn find_frame(bytes: &[u8]) -> Found {
    let limit = bytes.len().min(1 + MAX_PAYLOAD + 2);
    for end in (1 + MIN_PAYLOAD + 1)..limit {
        if bytes[end] == END && usize::from(bytes[end - 1]) == end - 1 {
            return Found::Frame(end);
        }
    }
    if bytes.len() < 1 + MAX_PAYLOAD + 2 {
        Found::NeedMore
    } else {
        Found::NoFrame
    }
}

struct Assembler {
    conn: u64,
    /// Per direction (`[c2d, d2c]`): its frames are known to carry CRCs. Learned from that
    /// direction's own stream only — a frame waiting for its two next bytes must be judged by
    /// what its own direction said before it, not by what the other direction said since.
    crc_on: [bool; 2],
    out: Vec<(u64, u64, Line)>,
    emitted: u64,
}

fn index(dir: Dir) -> usize {
    match dir {
        Dir::C2d => 0,
        Dir::D2c => 1,
    }
}

impl Assembler {
    fn emit(&mut self, n: u64, ts: String, entry: Entry) {
        self.emitted += 1;
        self.out.push((
            n,
            self.emitted,
            Line {
                ts,
                conn: self.conn,
                n: Some(n),
                entry,
            },
        ));
    }

    /// Cut what can be cut from `stream`; `at_end`: nothing more will come.
    fn drain(&mut self, dir: Dir, stream: &mut Stream, at_end: bool) {
        while !stream.bytes.is_empty() {
            if stream.bytes[0] != START {
                let count = stream
                    .bytes
                    .iter()
                    .position(|&b| b == START)
                    .unwrap_or(stream.bytes.len());
                let (bytes, n, ts) = stream.take(count);
                self.emit(n, ts, Entry::Junk { dir, bytes });
                continue;
            }
            match find_frame(&stream.bytes) {
                Found::Frame(end) => {
                    let have_crc_bytes = stream.bytes.len() >= end + 3;
                    if !have_crc_bytes && !at_end {
                        // Two more bytes decide whether this frame has a CRC.
                        return;
                    }
                    let crc_on = self.crc_on[index(dir)];
                    let crc_checks = have_crc_bytes && crc16(&stream.bytes[..end + 3]) == 0;
                    let (frame_len, crc) = if crc_checks {
                        self.crc_on[index(dir)] = true;
                        (end + 3, Crc::Ok)
                    } else if crc_on && have_crc_bytes {
                        let payload = &stream.bytes[1..];
                        let redacted =
                            payload.starts_with(b"UPAS*") || payload.starts_with(b"SVSL*");
                        (end + 3, if redacted { Crc::Redacted } else { Crc::Bad })
                    } else if crc_on {
                        // The end came before the CRC did.
                        let (bytes, n, ts) = stream.take(stream.bytes.len());
                        self.emit(n, ts, Entry::Truncated { dir, bytes });
                        return;
                    } else {
                        (end + 1, Crc::None)
                    };
                    let (frame, n, ts) = stream.take(frame_len);
                    let payload = frame[1..end - 1].to_vec();
                    if dir == Dir::C2d && payload.starts_with(b"CSIN") {
                        // 1C's frames carry a CRC from the next one on (`CSIN1`) or not
                        // (`CSIN0`). The device's side learns it from its first good CRC.
                        match payload.get(4) {
                            Some(b'1') => self.crc_on[0] = true,
                            Some(b'0') => self.crc_on[0] = false,
                            _ => {}
                        }
                    }
                    self.emit(n, ts, Entry::Frame { dir, payload, crc });
                }
                Found::NeedMore => {
                    if at_end {
                        let (bytes, n, ts) = stream.take(stream.bytes.len());
                        self.emit(n, ts, Entry::Truncated { dir, bytes });
                    }
                    return;
                }
                Found::NoFrame => {
                    let (bytes, n, ts) = stream.take(1);
                    self.emit(n, ts, Entry::Junk { dir, bytes });
                }
            }
        }
    }
}

fn assemble(conn: u64, mut data: Conn) -> Vec<Line> {
    data.reads.sort_by_key(|read| read.n);
    let mut assembler = Assembler {
        conn,
        crc_on: [false; 2],
        out: Vec::new(),
        emitted: 0,
    };
    let mut c2d = Stream::default();
    let mut d2c = Stream::default();
    let mut expected: u64 = 0;
    for read in &data.reads {
        if read.n > expected {
            assembler.drain(Dir::C2d, &mut c2d, true);
            assembler.drain(Dir::D2c, &mut d2c, true);
            assembler.emit(
                read.n,
                read.ts.clone(),
                Entry::Gap {
                    missing: read.n - expected,
                },
            );
        }
        expected = expected.max(read.n + 1);
        match read.dir {
            Dir::C2d => {
                c2d.push(read);
                assembler.drain(Dir::C2d, &mut c2d, false);
            }
            Dir::D2c => {
                d2c.push(read);
                assembler.drain(Dir::D2c, &mut d2c, false);
            }
        }
    }
    assembler.drain(Dir::C2d, &mut c2d, true);
    assembler.drain(Dir::D2c, &mut d2c, true);
    assembler.out.sort_by_key(|(n, emitted, _)| (*n, *emitted));

    let event = |(ts, ev, detail): (String, String, Value)| Line {
        ts,
        conn,
        n: None,
        entry: Entry::Event { ev, detail },
    };
    let (opens, others): (Vec<_>, Vec<_>) =
        data.events.into_iter().partition(|(_, ev, _)| ev == "open");
    let mut lines: Vec<Line> = opens.into_iter().map(event).collect();
    lines.extend(assembler.out.into_iter().map(|(_, _, line)| line));
    lines.extend(others.into_iter().map(event));
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc_matches_the_drivers_hand_traced_vectors() {
        // rust/maria304_driver/src/wire/crc.rs
        assert_eq!(crc16(&[]), 0);
        assert_eq!(crc16(&[0xFF]), 0x0F78);
        assert_eq!(crc16(b"ABC"), 0x59E3);
    }

    #[test]
    fn cp866_matches_the_drivers_table() {
        // "Ґроно ягід" — rust/maria304_driver/src/wire/cp866.rs
        let bytes = [0xBA, 0xE0, 0xAE, 0xAD, 0xAE, 0x20, 0xEF, 0xA3, 0xB9, 0xA4];
        assert_eq!(cp866(&bytes), "Ґроно ягід");
        assert_eq!(cp866(b"PREP1"), "PREP1");
    }
}
