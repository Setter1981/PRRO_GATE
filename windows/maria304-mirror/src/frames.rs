//! One connection's reads → its frames, with the emulator's own codec
//! (`maria304_driver::wire::decode_frame`).
//!
//! The two directions are put back together from the reads in `n` order and cut into frames
//! `0xFD <payload> <len> 0xFE [crc16 LE]`. Whether a frame carries a CRC is not in the frame:
//! CRC is on after `CSIN1`. As the tap's own reader (`maria304-tap frames`) does, a frame is
//! judged by its two next bytes: when they make the CRC check out they are its CRC and that
//! direction is known to use CRC from then on (1C's also from the frame after its `CSIN1`); in a
//! direction known to use CRC two bytes that do not check out are a BAD CRC — or, after a `UPAS`
//! or `SVSL` whose password the tap hid, a HIDDEN one (the tap also hides the two bytes after
//! such a frame). Bytes outside any frame are skipped and counted.
//!
//! A connection still open in the spool is cut only as far as its reads are complete: up to the
//! first missing `n` (a line still on its way to the file), and not into a frame whose CRC may
//! still come. A closed connection is cut whole; a hole in its reads (records the tap dropped)
//! restarts both streams after it. A line the tap merged stands for all the reads it holds
//! (`n` ..= `last_n`), and a frame it completes is dated by its last read.
//!
//! # A serial link
//!
//! The rules are those of the tap's own reader (`windows/maria304-tap/src/frames.rs`), restated
//! here because the tap and the mirror share no package; `tests/serial.rs` gives one stream to
//! both and demands the same frames:
//!
//! * a **probe** — the program's byte `0x55` where a frame could start — starts its session over:
//!   no CRC in either direction until its `CSIN1`. The register's `READY` to it has none;
//! * an **empty packet** (`FD 01 FE`) and one **too short** for a frame are no frames;
//! * after the register's `LBMP` / `LFNT` frame the program's bytes are **raw data** until the
//!   register speaks.
//!
//! `open` / `close` do not touch the CRC state, there or here: the probe that follows does.
//!
//! What the tap's reader does not need, reading a finished spool, and the mirror does:
//!
//! * the numbering counts the events too, and begins with the first line there is (a day file
//!   can begin in the middle of a link);
//! * a missing number is a line LOST — a [`Hole`], both streams restart after it — only once it
//!   cannot be on its way any more: each thread of the tap records what it numbers in that order,
//!   so once both directions have recorded [`LATER_READS`] later reads, no earlier one of theirs
//!   is to come. Until then the link is cut up to it;
//! * a whole frame with no CRC, in a direction not known to use one, is held for its two next
//!   bytes — but `open`, `close` and `ports_closed` complete it: the session it belongs to is
//!   over. A direction that uses CRC still waits: the CRC itself is on its way.

use maria304_driver::wire::codec::{END, START};
use maria304_driver::wire::{crc16, decode_frame, FrameError};

use crate::spool::{Connection, Dir, Event, Read};

/// The program's probe byte on a serial line.
const PROBE: u8 = 0x55;
/// How many reads each direction has recorded after a missing number before it is a [`Hole`]:
/// one shows that direction's thread is past it; the second leaves room for the thread that
/// records the control lines, which sets them between numbering a change and recording it.
const LATER_READS: usize = 2;

/// What the CRC of a frame says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Crc {
    Ok,
    Bad,
    /// The frame carries none.
    None,
    /// A login frame whose password the tap hid: its CRC cannot check out.
    Hidden,
}

/// One frame, in the order the connection's reads give.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WireFrame {
    pub dir: Dir,
    /// The payload, CP866-decoded: the 4-character command, then its parameters.
    pub text: String,
    /// The read that completed the frame (in a line the tap merged: its last read).
    pub n: u64,
    /// Its spool time.
    pub ts: String,
    pub crc: Crc,
}

/// A connection, cut.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Assembled {
    pub frames: Vec<WireFrame>,
    /// Bytes outside any frame.
    pub junk_bytes: u64,
    /// Frames cut short by the end of the connection or by a hole.
    pub truncated: u64,
    /// Holes in a closed connection's reads.
    pub gaps: u64,
    /// A serial link's holes, in order (a TCP connection's are only counted, above).
    pub holes: Vec<Hole>,
    /// The numbers of a serial link's probes, in order.
    pub probes: Vec<u64>,
}

/// Lines of a serial link the spool does not have, and will not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hole {
    /// The first missing number.
    pub from: u64,
    /// The last one.
    pub to: u64,
}

/// A line of a serial link: a read or an event, under one numbering.
enum Numbered<'a> {
    Read(&'a Read),
    Event(&'a Event),
}

impl Numbered<'_> {
    fn n(&self) -> u64 {
        match self {
            Self::Read(read) => read.n,
            Self::Event(event) => event.n,
        }
    }

    fn last_n(&self) -> u64 {
        match self {
            Self::Read(read) => read.last_n,
            Self::Event(event) => event.n,
        }
    }
}

/// `later`: the lines after a missing number. Whether that number is lost for certain.
fn lost(later: &[Numbered<'_>]) -> bool {
    [Dir::C2d, Dir::D2c].into_iter().all(|dir| {
        later
            .iter()
            .filter(|line| matches!(line, Numbered::Read(read) if read.dir == dir))
            .count()
            >= LATER_READS
    })
}

fn assemble_serial(connection: &Connection) -> Assembled {
    let mut lines: Vec<Numbered<'_>> = connection
        .reads
        .iter()
        .map(Numbered::Read)
        .chain(connection.events.iter().map(Numbered::Event))
        .collect();
    lines.sort_by_key(Numbered::n);
    let mut cutter = Cutter {
        serial: true,
        ..Cutter::default()
    };
    let mut c2d = Stream::default();
    let mut d2c = Stream::default();
    // Where the spool given has the link begin.
    let mut expected = lines.first().map_or(0, Numbered::n);
    for (index, line) in lines.iter().enumerate() {
        if line.n() > expected {
            if !connection.closed && !lost(&lines[index..]) {
                break;
            }
            cutter.cut(Dir::C2d, &mut c2d, true);
            cutter.cut(Dir::D2c, &mut d2c, true);
            cutter.out.gaps += 1;
            cutter.out.holes.push(Hole {
                from: expected,
                to: line.n() - 1,
            });
        }
        expected = expected.max(line.last_n().saturating_add(1));
        match line {
            Numbered::Event(event) => {
                if matches!(event.ev.as_str(), "open" | "close" | "ports_closed") {
                    cutter.complete(Dir::C2d, &mut c2d);
                    cutter.complete(Dir::D2c, &mut d2c);
                }
            }
            Numbered::Read(read) => match read.dir {
                Dir::C2d => {
                    c2d.push(read);
                    cutter.cut(Dir::C2d, &mut c2d, false);
                }
                Dir::D2c => {
                    if cutter.raw_data && !c2d.bytes.is_empty() {
                        // The register speaks: the raw data before it is complete.
                        cutter.cut(Dir::C2d, &mut c2d, true);
                    }
                    d2c.push(read);
                    cutter.cut(Dir::D2c, &mut d2c, false);
                    if std::mem::take(&mut cutter.raw_data_next) {
                        // What the program sent before that answer is done with.
                        cutter.cut(Dir::C2d, &mut c2d, true);
                        cutter.raw_data = true;
                    }
                }
            },
        }
    }
    if connection.closed {
        cutter.cut(Dir::C2d, &mut c2d, true);
        cutter.cut(Dir::D2c, &mut d2c, true);
    }
    cutter.finish()
}

pub fn assemble(connection: &Connection) -> Assembled {
    if connection.serial {
        return assemble_serial(connection);
    }
    let mut reads: Vec<&Read> = connection.reads.iter().collect();
    reads.sort_by_key(|read| read.n);
    if !connection.closed {
        // Only the reads every earlier one of which is there.
        let mut next: u64 = 0;
        let complete = reads
            .iter()
            .take_while(|read| {
                let follows = read.n == next;
                if follows {
                    next = read.last_n.saturating_add(1);
                }
                follows
            })
            .count();
        reads.truncate(complete);
    }
    let mut cutter = Cutter::default();
    let mut c2d = Stream::default();
    let mut d2c = Stream::default();
    let mut expected: u64 = 0;
    for read in reads {
        if read.n > expected {
            cutter.cut(Dir::C2d, &mut c2d, true);
            cutter.cut(Dir::D2c, &mut d2c, true);
            cutter.out.gaps += 1;
        }
        expected = expected.max(read.last_n.saturating_add(1));
        match read.dir {
            Dir::C2d => {
                c2d.push(read);
                cutter.cut(Dir::C2d, &mut c2d, false);
            }
            Dir::D2c => {
                d2c.push(read);
                cutter.cut(Dir::D2c, &mut d2c, false);
            }
        }
    }
    if connection.closed {
        cutter.cut(Dir::C2d, &mut c2d, true);
        cutter.cut(Dir::D2c, &mut d2c, true);
    }
    cutter.finish()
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
    segments: std::collections::VecDeque<Segment>,
    /// Bytes taken so far: the place of `bytes[0]` in the direction's stream.
    taken: u64,
}

impl Stream {
    fn push(&mut self, read: &Read) {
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

    /// Drop the first `count` bytes; the read their last byte came in.
    fn take(&mut self, count: usize) -> (u64, String) {
        self.bytes.drain(..count);
        self.taken += count as u64;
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
        last
    }
}

#[derive(Default)]
struct Cutter {
    /// Per direction (`[c2d, d2c]`): its frames are known to carry CRCs.
    crc_on: [bool; 2],
    /// (read, emission order, frame).
    frames: Vec<(u64, u64, WireFrame)>,
    out: Assembled,
    /// A serial link: the rules of the module documentation's second part. The fields below are
    /// its only.
    serial: bool,
    /// A probe went out since the register's last frame: its `READY` carries no CRC.
    probe_pending: bool,
    /// The program's bytes are raw data now, until the register speaks.
    raw_data: bool,
    /// The place in the register's stream of the frame that asked for raw data (once per frame:
    /// it may be looked at again while its CRC is awaited).
    raw_data_asked_at: Option<u64>,
    /// Just asked for: it begins with the program's next bytes.
    raw_data_next: bool,
}

/// A packet that ends too early for a frame (a `0xFE` one to five bytes after its `0xFD`: four
/// payload bytes and the length byte come first in a frame, and neither is ever `0xFE`): the
/// place of that `0xFE`.
fn short_packet(bytes: &[u8]) -> Option<usize> {
    bytes
        .iter()
        .take(6)
        .skip(1)
        .position(|&b| b == END)
        .map(|at| at + 1)
}

fn index(dir: Dir) -> usize {
    match dir {
        Dir::C2d => 0,
        Dir::D2c => 1,
    }
}

impl Cutter {
    /// Cut what can be cut from `stream`; `at_end`: nothing more will come.
    fn cut(&mut self, dir: Dir, stream: &mut Stream, at_end: bool) {
        // Where the program's probes are looked for.
        let probes = self.serial && dir == Dir::C2d;
        if probes && self.raw_data {
            if at_end {
                self.raw_data = false;
                self.out.junk_bytes += stream.bytes.len() as u64;
                stream.take(stream.bytes.len());
            }
            return;
        }
        while let Some(&first) = stream.bytes.first() {
            if probes && first == PROBE {
                let (n, _) = stream.take(1);
                self.crc_on = [false; 2];
                self.probe_pending = true;
                self.out.probes.push(n);
                continue;
            }
            if first != START {
                let count = stream
                    .bytes
                    .iter()
                    .position(|&b| b == START || (probes && b == PROBE))
                    .unwrap_or(stream.bytes.len());
                stream.take(count);
                self.out.junk_bytes += count as u64;
                continue;
            }
            if let Some(end) = short_packet(&stream.bytes).filter(|_| self.serial) {
                let mut count = end + 1;
                if end == 2 && stream.bytes[1] == 1 {
                    // An empty packet: a CRC after it is its own only when it checks out.
                    let have_crc_bytes = stream.bytes.len() >= count + 2;
                    if !have_crc_bytes && !at_end {
                        return;
                    }
                    if have_crc_bytes && crc16(&stream.bytes[..count + 2]) == 0 {
                        count += 2;
                    }
                }
                stream.take(count);
                self.out.junk_bytes += count as u64;
                continue;
            }
            let (frame, len) = match decode_frame(&stream.bytes, false) {
                Ok(found) => found,
                Err(FrameError::Incomplete) => {
                    if at_end {
                        stream.take(stream.bytes.len());
                        self.out.truncated += 1;
                    }
                    return;
                }
                Err(_) => {
                    // No frame starts here: skip the start byte.
                    stream.take(1);
                    self.out.junk_bytes += 1;
                    continue;
                }
            };
            if self.serial
                && dir == Dir::D2c
                && (frame.text.starts_with("LBMP") || frame.text.starts_with("LFNT"))
                && self.raw_data_asked_at != Some(stream.taken)
            {
                self.raw_data_asked_at = Some(stream.taken);
                self.raw_data_next = true;
            }
            let have_crc_bytes = stream.bytes.len() >= len + 2;
            if !have_crc_bytes && !at_end {
                // Two more bytes decide whether this frame has a CRC.
                return;
            }
            let crc_on = self.crc_on[index(dir)];
            let checks = have_crc_bytes && decode_frame(&stream.bytes[..len + 2], true).is_ok();
            let (consume, crc) = if checks {
                self.crc_on[index(dir)] = true;
                (len + 2, Crc::Ok)
            } else if self.answers_probe(dir, &frame.text)
                || (probes && have_crc_bytes && stream.bytes[len] == PROBE)
            {
                // The answer to a probe has no CRC, nor has a frame with a probe right behind it:
                // what follows is not taken for one.
                (len, Crc::None)
            } else if crc_on && have_crc_bytes {
                let hidden = frame.text.starts_with("UPAS*") || frame.text.starts_with("SVSL*");
                (len + 2, if hidden { Crc::Hidden } else { Crc::Bad })
            } else if crc_on {
                // The end came before the CRC did.
                stream.take(stream.bytes.len());
                self.out.truncated += 1;
                return;
            } else {
                (len, Crc::None)
            };
            self.emit(dir, stream, frame.text, consume, crc);
        }
    }

    /// Whether the register's frame `text` is its answer to a probe.
    fn answers_probe(&self, dir: Dir, text: &str) -> bool {
        self.probe_pending && dir == Dir::D2c && text == "READY"
    }

    /// The program opened or closed its end of the port, or the link ended: a whole frame held
    /// for its two next bytes is complete without them. Not in a direction that uses CRC: there
    /// the two bytes are the CRC, still on its way.
    fn complete(&mut self, dir: Dir, stream: &mut Stream) {
        if dir == Dir::C2d && self.raw_data {
            return;
        }
        // `cut` has left at most one frame whole, the first.
        let Ok((frame, len)) = decode_frame(&stream.bytes, false) else {
            return;
        };
        if self.crc_on[index(dir)] && !self.answers_probe(dir, &frame.text) {
            return;
        }
        self.emit(dir, stream, frame.text, len, Crc::None);
        self.cut(dir, stream, false);
    }

    /// The first `consume` bytes of `stream` are the frame `text`.
    fn emit(&mut self, dir: Dir, stream: &mut Stream, text: String, consume: usize, crc: Crc) {
        let (n, ts) = stream.take(consume);
        if dir == Dir::D2c {
            self.probe_pending = false;
        }
        if dir == Dir::C2d && text.starts_with("CSIN") {
            match text.chars().nth(4) {
                Some('1') => self.crc_on[0] = true,
                Some('0') => self.crc_on[0] = false,
                _ => {}
            }
        }
        let seq = self.frames.len() as u64;
        let frame = WireFrame {
            dir,
            text,
            n,
            ts,
            crc,
        };
        self.frames.push((n, seq, frame));
    }

    /// The frames in the order of the reads that completed them.
    fn finish(mut self) -> Assembled {
        self.frames.sort_by_key(|(n, seq, _)| (*n, *seq));
        self.out.frames = self.frames.into_iter().map(|(_, _, f)| f).collect();
        self.out
    }
}

#[cfg(test)]
mod tests {
    use maria304_driver::wire::encode_frame_bytes;

    use super::*;

    fn exchange() -> Vec<(Dir, Vec<u8>)> {
        let frame = |payload: &[u8], crc| encode_frame_bytes(payload, crc).unwrap();
        vec![
            (Dir::C2d, frame(b"CSIN1", false)),
            (Dir::D2c, frame(b"DONE", true)),
            (Dir::C2d, frame(b"PREP1", true)),
            (Dir::D2c, frame(b"DONE", true)),
            (Dir::D2c, frame(b"SOFTBLOCK", true)),
        ]
    }

    /// The reads of `parts` one byte each, numbered from 0, as a COM port hands them over —
    /// or, `merged`, as the tap's writer joins them: one line per part. `hole_before`: one read
    /// lost before that part.
    fn reads(parts: &[(Dir, Vec<u8>)], merged: bool, hole_before: Option<usize>) -> Vec<Read> {
        let mut out = Vec::new();
        let mut n = 0u64;
        for (index, (dir, bytes)) in parts.iter().enumerate() {
            if hole_before == Some(index) {
                n += 1;
            }
            if merged {
                let last_n = n + bytes.len() as u64 - 1;
                out.push(Read {
                    n,
                    last_n,
                    dir: *dir,
                    ts: format!("t{n}"),
                    last_ts: format!("t{last_n}"),
                    bytes: bytes.clone(),
                });
                n = last_n + 1;
            } else {
                for &byte in bytes {
                    out.push(Read {
                        n,
                        last_n: n,
                        dir: *dir,
                        ts: format!("t{n}"),
                        last_ts: format!("t{n}"),
                        bytes: vec![byte],
                    });
                    n += 1;
                }
            }
        }
        out
    }

    fn connection(reads: Vec<Read>, closed: bool) -> Connection {
        Connection {
            conn: 3,
            file: "frames-20261219.jsonl".to_owned(),
            device: None,
            reads,
            closed,
            ..Connection::default()
        }
    }

    #[test]
    fn merged_lines_cut_exactly_as_one_line_per_read() {
        let parts = exchange();
        for closed in [true, false] {
            let one = assemble(&connection(reads(&parts, false, None), closed));
            let merged = assemble(&connection(reads(&parts, true, None), closed));
            assert_eq!(merged, one, "closed: {closed}");
            // Not a hole, and a connection still open is cut through every merged line.
            assert_eq!(merged.gaps, 0, "closed: {closed}");
            assert_eq!(merged.frames.len(), 5, "closed: {closed}");
            // Dated by the read that completed each frame: the last of its line.
            assert_eq!(
                (merged.frames[0].n, merged.frames[0].ts.as_str()),
                (7, "t7")
            );
        }
    }

    #[test]
    fn a_hole_among_merged_lines_is_still_one_hole() {
        let parts = exchange();
        let one = assemble(&connection(reads(&parts, false, Some(4)), true));
        let merged = assemble(&connection(reads(&parts, true, Some(4)), true));
        assert_eq!(merged, one);
        assert_eq!(merged.gaps, 1);
        // Still open: cut only up to the hole.
        let one = assemble(&connection(reads(&parts, false, Some(4)), false));
        let merged = assemble(&connection(reads(&parts, true, Some(4)), false));
        assert_eq!(merged, one);
        assert_eq!(merged.frames.len(), 4);
    }
}
