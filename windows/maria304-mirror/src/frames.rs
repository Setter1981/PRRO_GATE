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

use maria304_driver::wire::codec::START;
use maria304_driver::wire::{decode_frame, FrameError};

use crate::spool::{Connection, Dir, Read};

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
}

pub fn assemble(connection: &Connection) -> Assembled {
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
    cutter.frames.sort_by_key(|(n, seq, _)| (*n, *seq));
    cutter.out.frames = cutter.frames.into_iter().map(|(_, _, f)| f).collect();
    cutter.out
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
        while let Some(&first) = stream.bytes.first() {
            if first != START {
                let count = stream
                    .bytes
                    .iter()
                    .position(|&b| b == START)
                    .unwrap_or(stream.bytes.len());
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
            let (n, ts) = stream.take(consume);
            if dir == Dir::C2d && frame.text.starts_with("CSIN") {
                match frame.text.chars().nth(4) {
                    Some('1') => self.crc_on[0] = true,
                    Some('0') => self.crc_on[0] = false,
                    _ => {}
                }
            }
            let seq = self.frames.len() as u64;
            self.frames.push((
                n,
                seq,
                WireFrame {
                    dir,
                    text: frame.text,
                    n,
                    ts,
                    crc,
                },
            ));
        }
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
