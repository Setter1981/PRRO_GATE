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
//! spool (records dropped), both streams restart after the hole and a `gap` line says so. A
//! merged line (`reads` K: the writer joined reads `n` .. `n + K - 1` into one) counts as those
//! K reads, and what it completes is dated by its last read (`ts_last`): which of its reads
//! completed a frame inside it is not recorded.
//!
//! What a serial exchange has and TCP does not:
//!
//! * **probes** — the library sends single `0x55` bytes outside any frame and the register
//!   answers `READY`. In 1C's direction a `0x55` where a frame could start is a `probe` item of
//!   its own, never part of junk or of the next frame. A probe starts the library's session
//!   over, CRC off until its `CSIN1` ("CONNECTED (CRC disabled)"): both directions forget that
//!   they used CRC. The register's `READY` after a probe has no CRC: when its next two bytes do
//!   not check out as one, they are left for what follows (never taken as a `bad` CRC). Nor is
//!   a probe right after one of 1C's frames taken as that frame's CRC.
//! * **an empty packet** — `0xFD 0x01 0xFE`, a frame's layout with nothing in it: `empty`. A
//!   CRC after it is taken only when it checks out.
//! * **a short packet** — a `0xFE` one to five bytes after `0xFD` comes too early for any frame
//!   (a payload is 4..=252 bytes and a length byte 5..=253, neither ever `0xFE`), so it ends
//!   the packet there. Its layout is not known: `unparsed`, with its offset in the direction's
//!   stream, never glued to the frame after it.
//! * **binary data** — after the register answers with an `LBMP` or `LFNT` frame (a logo, a
//!   font) the library sends raw data: 1C's bytes from then up to the register's next bytes
//!   are one `binary` item of N bytes, never read as frames. Where that data ends is not known
//!   from the frames; the register's next bytes are taken as its end.
//!
//! In a serial spool events carry an `n` (line changes, the library opening its end …): they
//! stand among the frames by it, and count in the hole detection.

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
/// The library's probe byte (serial).
pub const PROBE: u8 = 0x55;
/// The commands whose answer is followed by raw data from the library.
pub const BINARY_AFTER: [&[u8; 4]; 2] = [b"LBMP", b"LFNT"];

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
    /// The library's probe byte, outside any frame.
    Probe { dir: Dir },
    /// `0xFD 0x01 0xFE`: a packet with nothing in it.
    Empty { dir: Dir, crc: Crc },
    /// `0xFD` .. a `0xFE` too early for a frame: layout not known, shown as it is. `offset`:
    /// the bytes of this direction (in this connection's spool) before it.
    Unparsed {
        dir: Dir,
        offset: u64,
        bytes: Vec<u8>,
    },
    /// Raw data the library sent after an `LBMP` / `LFNT` answer, up to the register's next
    /// bytes.
    Binary {
        dir: Dir,
        offset: u64,
        bytes: Vec<u8>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct Line {
    /// The spool timestamp of the read that completed it (events: their own; a merged spool
    /// line: its last read's).
    pub ts: String,
    pub conn: u64,
    /// The read (`n`) that completed it (a merged spool line: its last read); none for events.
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
            Entry::Probe { dir } => format!("{} #{conn} {} probe 55", self.ts, dir.as_str()),
            Entry::Empty { dir, crc } => {
                format!("{} #{conn} {} empty crc={}", self.ts, dir.as_str(), crc.as_str())
            }
            Entry::Unparsed { dir, offset, bytes } => format!(
                "{} #{conn} {} unparsed at {offset}: {}",
                self.ts,
                dir.as_str(),
                hex(bytes)
            ),
            Entry::Binary { dir, offset, bytes } => format!(
                "{} #{conn} {} binary {} bytes at {offset}",
                self.ts,
                dir.as_str(),
                bytes.len()
            ),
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
            Entry::Probe { dir } => {
                line["kind"] = json!("probe");
                line["dir"] = json!(dir.as_str());
                line["hex"] = json!("55");
            }
            Entry::Empty { dir, crc } => {
                line["kind"] = json!("empty");
                line["dir"] = json!(dir.as_str());
                line["crc"] = json!(crc.as_str());
            }
            Entry::Unparsed { dir, offset, bytes } | Entry::Binary { dir, offset, bytes } => {
                let kind = if matches!(self.entry, Entry::Binary { .. }) {
                    "binary"
                } else {
                    "unparsed"
                };
                line["kind"] = json!(kind);
                line["dir"] = json!(dir.as_str());
                line["offset"] = json!(offset);
                line["len"] = json!(bytes.len());
                line["hex"] = json!(hex(bytes));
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
    /// The last read the line holds: `n` itself, or more for a merged line.
    last_n: u64,
    dir: Dir,
    ts: String,
    /// The last read's time (`ts_last` of a merged line).
    last_ts: String,
    bytes: Vec<u8>,
}

#[derive(Default)]
struct Conn {
    reads: Vec<Chunk>,
    /// (ts, ev, detail), in file order: events without an `n`.
    events: Vec<(String, String, Value)>,
    /// (n, ts, ev, detail): events that are part of the wire (serial).
    wire_events: Vec<(u64, String, String, Value)>,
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
                        Parsed::Event(ts, ev, detail, None) => entry.events.push((ts, ev, detail)),
                        Parsed::Event(ts, ev, detail, Some(n)) => {
                            entry.wire_events.push((n, ts, ev, detail));
                        }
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
    Event(String, String, Value, Option<u64>),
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
        let n = value.get("n").and_then(Value::as_u64);
        return Some((conn, Parsed::Event(ts, ev.to_owned(), detail, n)));
    }
    let n = value.get("n")?.as_u64()?;
    // A merged line holds reads `n` .. `n + reads - 1`, the last one read at `ts_last`.
    let reads = value
        .get("reads")
        .and_then(Value::as_u64)
        .unwrap_or(1)
        .max(1);
    let last_ts = value
        .get("ts_last")
        .and_then(Value::as_str)
        .map_or_else(|| ts.clone(), str::to_owned);
    Some((
        conn,
        Parsed::Read(Chunk {
            n,
            last_n: n.saturating_add(reads - 1),
            dir: Dir::parse(value.get("dir")?.as_str()?)?,
            ts,
            last_ts,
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
    /// Bytes taken so far (the offset of `bytes[0]` in the direction's stream).
    taken: u64,
}

impl Stream {
    fn push(&mut self, read: &Chunk) {
        if read.bytes.is_empty() {
            return;
        }
        self.bytes.extend_from_slice(&read.bytes);
        self.segments.push_back(Segment {
            len: read.bytes.len(),
            n: read.last_n,
            ts: read.last_ts.clone(),
        });
    }

    /// Take the first `count` bytes; with the read their last byte came in.
    fn take(&mut self, count: usize) -> (Vec<u8>, u64, String) {
        let taken: Vec<u8> = self.bytes.drain(..count).collect();
        self.taken += taken.len() as u64;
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

/// A packet that `0xFD` starts and a `0xFE` ends too early for a frame.
enum Short {
    /// `0xFD 0x01 0xFE`.
    Empty,
    /// Ends with the `0xFE` at this index.
    Other(usize),
}

/// A `0xFE` at index 1..=5: before the earliest end of a frame (index 6: four payload bytes and
/// the length byte), and neither a payload byte nor a length byte is ever `0xFE`.
fn short_packet(bytes: &[u8]) -> Option<Short> {
    let end = 1 + bytes
        .iter()
        .take(1 + MIN_PAYLOAD + 1)
        .skip(1)
        .position(|&b| b == END)?;
    Some(if end == 2 && bytes[1] == 1 {
        Short::Empty
    } else {
        Short::Other(end)
    })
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
    /// A probe went out since the register's last frame: its `READY` carries no CRC.
    probe_pending: bool,
    /// 1C's bytes are raw data now (after an `LBMP` / `LFNT` answer) until the register speaks.
    binary: bool,
    /// The register's stream offset of the `LBMP` / `LFNT` frame that asked for that (once
    /// per frame: the frame may be looked at again while its CRC bytes are awaited).
    binary_armed_at: Option<u64>,
    /// Just armed: the caller starts the raw data with 1C's next bytes.
    arm: bool,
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
        if dir == Dir::C2d && self.binary {
            // Raw data: held until its end (the register's next bytes, or the end).
            if at_end {
                self.binary = false;
                if !stream.bytes.is_empty() {
                    let offset = stream.taken;
                    let (bytes, n, ts) = stream.take(stream.bytes.len());
                    self.emit(n, ts, Entry::Binary { dir, offset, bytes });
                }
            }
            return;
        }
        while !stream.bytes.is_empty() {
            if dir == Dir::C2d && stream.bytes[0] == PROBE {
                let (_, n, ts) = stream.take(1);
                // The library starts over: no CRC either way until its `CSIN1`.
                self.crc_on = [false; 2];
                self.probe_pending = true;
                self.emit(n, ts, Entry::Probe { dir });
                continue;
            }
            if stream.bytes[0] != START {
                let count = stream
                    .bytes
                    .iter()
                    .position(|&b| b == START || (dir == Dir::C2d && b == PROBE))
                    .unwrap_or(stream.bytes.len());
                let (bytes, n, ts) = stream.take(count);
                self.emit(n, ts, Entry::Junk { dir, bytes });
                continue;
            }
            match short_packet(&stream.bytes) {
                Some(Short::Empty) => {
                    let have_crc_bytes = stream.bytes.len() >= 5;
                    if !have_crc_bytes && !at_end {
                        return;
                    }
                    // A CRC only when it checks out: whether an empty packet has one is not
                    // known, and the bytes after it are never taken on a guess.
                    let crc = if have_crc_bytes && crc16(&stream.bytes[..5]) == 0 {
                        Crc::Ok
                    } else {
                        Crc::None
                    };
                    let (_, n, ts) = stream.take(if crc == Crc::Ok { 5 } else { 3 });
                    self.emit(n, ts, Entry::Empty { dir, crc });
                    continue;
                }
                Some(Short::Other(end)) => {
                    let offset = stream.taken;
                    let (bytes, n, ts) = stream.take(end + 1);
                    self.emit(n, ts, Entry::Unparsed { dir, offset, bytes });
                    continue;
                }
                None => {}
            }
            match find_frame(&stream.bytes) {
                Found::Frame(end) => {
                    let payload = &stream.bytes[1..end - 1];
                    if dir == Dir::D2c
                        && BINARY_AFTER
                            .iter()
                            .any(|command| payload.starts_with(*command))
                        && self.binary_armed_at != Some(stream.taken)
                    {
                        self.binary_armed_at = Some(stream.taken);
                        self.arm = true;
                    }
                    let ready_after_probe =
                        dir == Dir::D2c && self.probe_pending && payload == b"READY";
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
                    } else if ready_after_probe {
                        // The answer to a probe carries no CRC: what follows is not taken.
                        (end + 1, Crc::None)
                    } else if dir == Dir::C2d && have_crc_bytes && stream.bytes[end + 1] == PROBE {
                        // A probe right after the frame: the library started over, this frame
                        // carried no CRC — the probe is not taken as one.
                        (end + 1, Crc::None)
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
                    if dir == Dir::D2c {
                        self.probe_pending = false;
                    }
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

/// A read or a numbered event, in `n` order.
enum Numbered<'a> {
    Read(&'a Chunk),
    Event(&'a (u64, String, String, Value)),
}

impl Numbered<'_> {
    fn n(&self) -> u64 {
        match self {
            Numbered::Read(read) => read.n,
            Numbered::Event(event) => event.0,
        }
    }

    /// The last number it stands for (a merged read: its last read).
    fn last_n(&self) -> u64 {
        match self {
            Numbered::Read(read) => read.last_n,
            Numbered::Event(event) => event.0,
        }
    }

    fn ts(&self) -> &str {
        match self {
            Numbered::Read(read) => &read.ts,
            Numbered::Event(event) => &event.1,
        }
    }
}

fn assemble(conn: u64, data: Conn) -> Vec<Line> {
    let mut numbered: Vec<Numbered<'_>> = data
        .reads
        .iter()
        .map(Numbered::Read)
        .chain(data.wire_events.iter().map(Numbered::Event))
        .collect();
    numbered.sort_by_key(Numbered::n);
    let mut assembler = Assembler {
        conn,
        crc_on: [false; 2],
        out: Vec::new(),
        emitted: 0,
        probe_pending: false,
        binary: false,
        binary_armed_at: None,
        arm: false,
    };
    let mut c2d = Stream::default();
    let mut d2c = Stream::default();
    let mut expected: u64 = 0;
    for item in &numbered {
        let n = item.n();
        if n > expected {
            assembler.drain(Dir::C2d, &mut c2d, true);
            assembler.drain(Dir::D2c, &mut d2c, true);
            assembler.emit(
                n,
                item.ts().to_owned(),
                Entry::Gap {
                    missing: n - expected,
                },
            );
        }
        expected = expected.max(item.last_n().saturating_add(1));
        let read = match item {
            Numbered::Event((n, ts, ev, detail)) => {
                assembler.emit(
                    *n,
                    ts.clone(),
                    Entry::Event {
                        ev: ev.clone(),
                        detail: detail.clone(),
                    },
                );
                continue;
            }
            Numbered::Read(read) => read,
        };
        match read.dir {
            Dir::C2d => {
                c2d.push(read);
                assembler.drain(Dir::C2d, &mut c2d, false);
            }
            Dir::D2c => {
                if assembler.binary && !c2d.bytes.is_empty() {
                    // The register speaks: the raw data before it is complete.
                    assembler.drain(Dir::C2d, &mut c2d, true);
                }
                d2c.push(read);
                assembler.drain(Dir::D2c, &mut d2c, false);
                if std::mem::take(&mut assembler.arm) {
                    // What 1C sent before the LBMP / LFNT answer is done with; its next bytes
                    // are the raw data.
                    assembler.drain(Dir::C2d, &mut c2d, true);
                    assembler.binary = true;
                }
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
