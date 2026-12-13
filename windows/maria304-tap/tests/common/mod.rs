//! Helpers shared by the tests: a fake device, a tap on a free port, spool reading, and a
//! tiny random generator (no dependency for it).
#![allow(dead_code)]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use maria304_tap::tap::{Config, Hooks, Tap};
use serde_json::Value;

/// The longest any single wait in a test may take before it fails.
pub const DEADLINE: Duration = Duration::from_secs(20);

/// Wait until `condition` holds; fail the test at `deadline`. Polls a condition — it does
/// not sleep in place of synchronisation.
pub fn wait_until(what: &str, deadline: Duration, mut condition: impl FnMut() -> bool) {
    let until = Instant::now() + deadline;
    while !condition() {
        assert!(Instant::now() < until, "timed out waiting until {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The real device's stand-in: a listener; each connection the tap makes is handed to the
/// test through [`FakeDevice::accept`].
pub struct FakeDevice {
    pub addr: SocketAddr,
    rx: mpsc::Receiver<TcpStream>,
}

impl FakeDevice {
    pub fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind the fake device");
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                if tx.send(stream).is_err() {
                    break;
                }
            }
        });
        Self { addr, rx }
    }

    /// The next connection the tap made to the device.
    pub fn accept(&self) -> TcpStream {
        let stream = self
            .rx
            .recv_timeout(DEADLINE)
            .expect("the tap did not connect to the device");
        stream.set_read_timeout(Some(DEADLINE)).unwrap();
        stream.set_nodelay(true).unwrap();
        stream
    }

    /// A connection made within `wait`, if any.
    pub fn try_accept(&self, wait: Duration) -> Option<TcpStream> {
        self.rx.recv_timeout(wait).ok()
    }
}

/// An address nothing listens on.
pub fn dead_address() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    addr
}

pub fn config(device: &str, spool: &Path, hooks: Hooks) -> Config {
    let mut config = Config::new(device, spool);
    config.listen = "127.0.0.1:0".to_owned();
    config.hooks = hooks;
    config
}

/// A tap on a free loopback port in front of `device`.
pub fn start_tap(device: &str, spool: &Path, hooks: Hooks) -> (Tap, SocketAddr) {
    let tap = Tap::start(config(device, spool, hooks)).expect("start the tap");
    let addr = tap.local_addr(DEADLINE).expect("the tap listens");
    (tap, addr)
}

/// 1C's stand-in: a client connection to the tap.
pub fn client(tap: SocketAddr) -> TcpStream {
    let stream = TcpStream::connect(tap).expect("connect to the tap");
    stream.set_read_timeout(Some(DEADLINE)).unwrap();
    stream.set_nodelay(true).unwrap();
    stream
}

/// Read exactly `count` bytes.
pub fn read_exact(stream: &mut TcpStream, count: usize) -> Vec<u8> {
    let mut buffer = vec![0u8; count];
    stream
        .read_exact(&mut buffer)
        .expect("read the expected bytes");
    buffer
}

/// Read until the peer's end-of-stream.
pub fn read_to_end(stream: &mut TcpStream) -> Vec<u8> {
    let mut buffer = Vec::new();
    stream
        .read_to_end(&mut buffer)
        .expect("read until end of stream");
    buffer
}

/// The connection was ended by the tap: a read returns end-of-stream or a reset, in time.
pub fn assert_closed(stream: &mut TcpStream) {
    let mut byte = [0u8; 1];
    match stream.read(&mut byte) {
        Ok(0) => {}
        Ok(_) => panic!("expected the connection to be closed, got a byte"),
        Err(e) => assert!(
            !matches!(
                e.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ),
            "the connection was not closed in time: {e}"
        ),
    }
}

/// Write `data` in pieces of 1..=`max_piece` bytes.
pub fn write_in_pieces(stream: &mut TcpStream, data: &[u8], rng: &mut Rng, max_piece: usize) {
    let mut at = 0;
    while at < data.len() {
        let piece = (1 + rng.below(max_piece)).min(data.len() - at);
        stream.write_all(&data[at..at + piece]).expect("write");
        at += piece;
    }
}

/// xorshift64*: deterministic, good enough to shape test data.
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }

    pub fn next_u64(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    /// 0..n
    pub fn below(&mut self, n: usize) -> usize {
        (self.next_u64() % n as u64) as usize
    }

    pub fn bytes(&mut self, len: usize) -> Vec<u8> {
        (0..len).map(|_| self.next_u64() as u8).collect()
    }
}

/// Every spool line in `dir`, files in name order.
pub fn spool_lines(dir: &Path) -> Vec<Value> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .map(|e| e.path())
                .filter(|p| {
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with("frames-") && n.ends_with(".jsonl"))
                })
                .collect()
        })
        .unwrap_or_default();
    files.sort();
    let mut lines = Vec::new();
    for file in files {
        let text = std::fs::read_to_string(&file).unwrap();
        for line in text.lines().filter(|l| !l.trim().is_empty()) {
            lines.push(serde_json::from_str(line).expect("a valid spool line"));
        }
    }
    lines
}

/// The bytes the spool recorded for one direction of one connection, in read order.
pub fn reassemble(lines: &[Value], conn: u64, dir: &str) -> Vec<u8> {
    let mut reads: Vec<(u64, Vec<u8>)> = lines
        .iter()
        .filter(|l| l["conn"].as_u64() == Some(conn) && l["dir"] == dir)
        .map(|l| {
            (
                l["n"].as_u64().unwrap(),
                maria304_tap::spool::unhex(l["hex"].as_str().unwrap()).unwrap(),
            )
        })
        .collect();
    reads.sort_by_key(|(n, _)| *n);
    reads.into_iter().flat_map(|(_, bytes)| bytes).collect()
}

/// The event lines named `ev`.
pub fn events<'a>(lines: &'a [Value], ev: &str) -> Vec<&'a Value> {
    lines.iter().filter(|l| l["ev"] == ev).collect()
}

/// Connection numbers that carried bytes, in order of first appearance.
pub fn byte_conns(lines: &[Value]) -> Vec<u64> {
    let mut conns = Vec::new();
    for line in lines.iter().filter(|l| l.get("hex").is_some()) {
        let conn = line["conn"].as_u64().unwrap();
        if !conns.contains(&conn) {
            conns.push(conn);
        }
    }
    conns
}

/// A Maria frame, as the driver's codec builds it.
pub fn frame(payload: &[u8], with_crc: bool) -> Vec<u8> {
    let mut out = vec![0xFD];
    out.extend_from_slice(payload);
    out.push(u8::try_from(payload.len() + 1).unwrap());
    out.push(0xFE);
    if with_crc {
        let crc = maria304_tap::frames::crc16(&out);
        out.push((crc & 0xFF) as u8);
        out.push((crc >> 8) as u8);
    }
    out
}

/// What the spool must hold for a stream made of `parts` (frames built by [`frame`], or junk),
/// worked out from the frames' structure — not by the tap's scanner. For a `UPAS` frame the 10
/// bytes after the command are `*`; for a `SVSL` frame the whole payload after the command; and
/// after either, the two bytes that follow its `0xFE` in the STREAM (its CRC, or the start of
/// the next part when it has none). The length byte and `0xFE` stay.
pub fn spool_view(parts: &[Vec<u8>]) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::new();
    let mut hidden: Vec<std::ops::Range<usize>> = Vec::new();
    for part in parts {
        let start = out.len();
        out.extend_from_slice(part);
        let is_frame = part.first() == Some(&0xFD);
        let upas = is_frame && part[1..].starts_with(b"UPAS");
        let svsl = is_frame && part[1..].starts_with(b"SVSL");
        if !(upas || svsl) {
            continue;
        }
        // The first 0xFE ends the frame: payload bytes are never 0xFE.
        let end = start + part.iter().position(|&b| b == 0xFE).expect("a frame end");
        let length_byte = end - 1;
        hidden.push(if upas {
            start + 5..(start + 15).min(length_byte)
        } else {
            start + 5..length_byte
        });
        hidden.push(end + 1..end + 3);
    }
    let len = out.len();
    for range in hidden {
        out[range.start.min(len)..range.end.min(len)].fill(b'*');
    }
    out
}

/// The heartbeat file as JSON, if it can be read.
pub fn heartbeat(dir: &Path) -> Option<Value> {
    let text = std::fs::read_to_string(maria304_tap::heartbeat::path(dir)).ok()?;
    serde_json::from_str(&text).ok()
}
