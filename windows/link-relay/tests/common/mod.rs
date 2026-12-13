//! Helpers shared by the tests: a fake upstream server, a relay on free loopback ports in
//! front of it, the control port, reading `status`, and a tiny random generator. Loopback
//! only; every wait is for a condition, with a deadline.
#![allow(dead_code)]

use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use link_relay::relay::{Config, Relay};

/// The longest any single wait in a test may take before it fails.
pub const DEADLINE: Duration = Duration::from_secs(15);
/// How long a "nothing more arrives" check looks, AFTER the relay's counters have shown that
/// the bytes in question were dropped (the counters are the synchronisation, not this).
pub const QUIET: Duration = Duration::from_millis(150);
/// The name the in-process relay reports as its upstream.
pub const UPSTREAM_NAME: &str = "fake-server.test:9443";

/// Wait until `condition` holds; fail the test at [`DEADLINE`]. Polls a condition — it does
/// not sleep in place of synchronisation.
pub fn wait_until(what: &str, mut condition: impl FnMut() -> bool) {
    let until = Instant::now() + DEADLINE;
    while !condition() {
        assert!(Instant::now() < until, "timed out waiting until {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The tax service's stand-in: a listener; each connection the relay makes is handed to the
/// test through [`FakeServer::accept`].
pub struct FakeServer {
    pub addr: SocketAddr,
    rx: mpsc::Receiver<TcpStream>,
}

impl FakeServer {
    pub fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind the fake server");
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

    /// The next connection the relay made upstream.
    pub fn accept(&self) -> TcpStream {
        let stream = self
            .rx
            .recv_timeout(DEADLINE)
            .expect("the relay did not connect upstream");
        prepare(&stream);
        stream
    }

    /// A connection made upstream within `wait`, if any.
    pub fn try_accept(&self, wait: Duration) -> Option<TcpStream> {
        self.rx.recv_timeout(wait).ok()
    }
}

fn prepare(stream: &TcpStream) {
    stream.set_read_timeout(Some(DEADLINE)).unwrap();
    stream.set_nodelay(true).unwrap();
}

/// A relay on free loopback ports in front of `server`, in mode `pass`.
pub fn start_relay(server: &FakeServer) -> Relay {
    start_relay_with(server, |_| {})
}

/// As [`start_relay`], with the configuration adjusted first (test hooks).
pub fn start_relay_with(server: &FakeServer, adjust: impl FnOnce(&mut Config)) -> Relay {
    let mut config = Config::new(
        "127.0.0.1:0".parse().unwrap(),
        "127.0.0.1:0".parse().unwrap(),
        UPSTREAM_NAME,
        vec![server.addr],
    );
    adjust(&mut config);
    Relay::start(config).expect("start the relay")
}

/// The gateway's stand-in: a client connection to the relay.
pub fn client(relay: &Relay) -> TcpStream {
    let stream = TcpStream::connect(relay.listen_addr()).expect("connect to the relay");
    prepare(&stream);
    stream
}

/// A client connection and the upstream connection the relay made for it.
pub fn connect(relay: &Relay, server: &FakeServer) -> (TcpStream, TcpStream) {
    let client = client(relay);
    let upstream = server.accept();
    (client, upstream)
}

/// One command through the control port (the real path, as `ctl` uses it).
pub fn ctl(relay: &Relay, command: &str) -> String {
    link_relay::control::send(relay.control_addr(), command, DEADLINE).expect("control answer")
}

/// A mode command that must succeed; its answer.
pub fn set(relay: &Relay, command: &str) -> String {
    let answer = ctl(relay, command);
    assert!(
        link_relay::control::answer_is_ok(&answer),
        "{command}: {answer}"
    );
    answer
}

pub fn status(relay: &Relay) -> String {
    ctl(relay, "status")
}

/// A number field of a flat JSON answer (`None`: missing or `null`).
pub fn num(json: &str, key: &str) -> Option<u64> {
    let pattern = format!("\"{key}\":");
    let start = json.find(&pattern)? + pattern.len();
    let rest = &json[start..];
    let end = rest.find([',', '}']).unwrap_or(rest.len());
    rest[..end].parse().ok()
}

/// A string field of a flat JSON answer.
pub fn text(json: &str, key: &str) -> Option<String> {
    let pattern = format!("\"{key}\":\"");
    let start = json.find(&pattern)? + pattern.len();
    let rest = &json[start..];
    Some(rest[..rest.find('"')?].to_owned())
}

/// A `status` counter.
pub fn counter(relay: &Relay, key: &str) -> u64 {
    let json = status(relay);
    num(&json, key).unwrap_or_else(|| panic!("no {key} in {json}"))
}

/// Wait until a `status` counter reaches `value` exactly.
pub fn wait_counter(relay: &Relay, key: &str, value: u64) {
    let mut last = 0;
    wait_until(&format!("{key} == {value}"), || {
        last = counter(relay, key);
        assert!(last <= value, "{key} went past {value}: {last}");
        last == value
    });
}

/// Read exactly `count` bytes.
pub fn read_exact(stream: &mut TcpStream, count: usize) -> Vec<u8> {
    let mut buffer = vec![0u8; count];
    stream
        .read_exact(&mut buffer)
        .expect("read the expected bytes");
    buffer
}

/// The relay ended the connection: a read gives end-of-stream or a reset, in time.
pub fn assert_closed(stream: &mut TcpStream, what: &str) {
    let mut byte = [0u8; 1];
    match stream.read(&mut byte) {
        Ok(0) => {}
        Ok(_) => panic!("{what}: expected the connection to be closed, got a byte"),
        Err(e) => assert!(
            !matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut),
            "{what}: the connection was not closed in time: {e}"
        ),
    }
}

/// Nothing has arrived and the connection is still open. Looks without blocking after
/// [`QUIET`]; call it once the counters say the bytes in question were dropped.
pub fn assert_silent(stream: &mut TcpStream, what: &str) {
    std::thread::sleep(QUIET);
    stream.set_nonblocking(true).unwrap();
    let mut byte = [0u8; 1];
    let seen = stream.peek(&mut byte);
    stream.set_nonblocking(false).unwrap();
    match seen {
        Ok(0) => panic!("{what}: the connection was closed"),
        Ok(_) => panic!("{what}: a byte arrived"),
        Err(e) => assert_eq!(e.kind(), ErrorKind::WouldBlock, "{what}: {e}"),
    }
}

/// Two byte streams are equal; on failure say where they part (not a megabyte of debug).
pub fn assert_same(got: &[u8], want: &[u8], what: &str) {
    if got != want {
        let first = got.iter().zip(want).position(|(a, b)| a != b);
        panic!(
            "{what}: {} bytes received, {} expected; first difference at {first:?}",
            got.len(),
            want.len()
        );
    }
}

/// A short exchange both ways (4 bytes each), checked.
pub fn ping(client: &mut TcpStream, upstream: &mut TcpStream) {
    client.write_all(b"ping").unwrap();
    assert_eq!(read_exact(upstream, 4), b"ping");
    upstream.write_all(b"pong").unwrap();
    assert_eq!(read_exact(client, 4), b"pong");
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

/// `2026-12-13T10:15:02.345Z`
pub fn is_utc_millis(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() == 24
        && bytes.iter().enumerate().all(|(i, &b)| match i {
            4 | 7 => b == b'-',
            10 => b == b'T',
            13 | 16 => b == b':',
            19 => b == b'.',
            23 => b == b'Z',
            _ => b.is_ascii_digit(),
        })
}
