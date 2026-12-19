//! The spool: what the forwarding threads hand over, and the one thread that writes it.
//!
//! A forwarding thread never waits on the disk. It offers each record to a bounded queue with
//! `try_send` ([`Recorder::offer`]); a full queue or a writer that is gone costs the RECORD
//! (counted in `records_dropped`), never the bytes, which were already forwarded.
//!
//! The writer appends one JSON line per record to `frames-YYYYMMDD.jsonl` (the LOCAL date of
//! the record's own timestamp), each line in a single write — no buffering in the process, so
//! a crash loses at most the line being written — and `fsync`s at most once a second (a power
//! loss can lose what the OS had not written out yet: at most about a second). A line that
//! cannot be written is dropped and counted; after a failure the file is tried again at most
//! once a second. If the open file disappears from its folder it is opened again (folder
//! re-created). A panic in the writer ends recording, not the process: the queue's receiver
//! goes with it and every later offer counts as dropped.
//!
//! Lines (`v` = 1):
//!
//! ```text
//! {"v":1,"ts":"2026-12-13T10:30:15.123+02:00","conn":5,"n":17,"dir":"c2d","hex":"fd55504153…"}
//! {"v":1,"ts":"2026-12-13T10:30:15.120+02:00","conn":5,"ev":"open","detail":{…}}
//! ```
//!
//! `hex` is the bytes of ONE read, as forwarded, except the cashier's password (see
//! [`crate::redact`]). `n` counts the reads of one connection, both directions together, from
//! 0, in the order they were read: a request's reads always have smaller `n` than the answer's.
//! Lines of one connection can stand a few places out of `n` order in the file (the two
//! directions' threads race to the queue); `n` is the order. `conn` numbers the clients that
//! connected, refused ones included, and continues from the spool's newest file after a
//! restart. Events: `start` and `stop` (conn 0, the tap's own), `open`, `close`,
//! `device_unreachable`, `refused_second_client`.
//!
//! In the serial mode the line changes, breaks and line errors are part of the wire: those
//! events, and every other event of a serial link, carry an `n` from the same counter as the
//! reads, so they stand in order among them:
//!
//! ```text
//! {"v":1,"ts":"…","conn":3,"n":42,"ev":"lines","detail":{"side":"client",…}}
//! ```

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use chrono::{DateTime, Datelike, Local, SecondsFormat};
use serde_json::Value;

use crate::heartbeat::{kind, Stats};

/// Version of the line format.
pub const LINE_VERSION: u32 = 1;
/// Records the queue holds before new ones are dropped. A record is one read (at most
/// [`crate::tap::READ_BUFFER`] bytes; a Maria frame is at most 257), so the worst case held in
/// memory is bounded and the usual one is a few hundred kilobytes.
pub const QUEUE_CAPACITY: usize = 4096;
/// Spool files are `<FILE_PREFIX>YYYYMMDD<FILE_SUFFIX>`.
pub const FILE_PREFIX: &str = "frames-";
pub const FILE_SUFFIX: &str = ".jsonl";
/// `fsync` at most this often.
const SYNC_EVERY: Duration = Duration::from_secs(1);
/// After a failed write, the next attempt waits this long (records in between are dropped).
const RETRY_EVERY: Duration = Duration::from_secs(1);
/// How often the writer wakes up when idle (sync, stop, vanished-file check).
const TICK: Duration = Duration::from_millis(200);

/// Which way the bytes went.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Dir {
    /// From 1C (the client) to the device.
    C2d,
    /// From the device to 1C.
    D2c,
}

impl Dir {
    pub fn as_str(self) -> &'static str {
        match self {
            Dir::C2d => "c2d",
            Dir::D2c => "d2c",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "c2d" => Some(Dir::C2d),
            "d2c" => Some(Dir::D2c),
            _ => None,
        }
    }
}

/// One spool line, before it is written.
#[derive(Debug)]
pub enum Item {
    Bytes {
        conn: u64,
        n: u64,
        dir: Dir,
        at: SystemTime,
        bytes: Vec<u8>,
    },
    Event {
        conn: u64,
        /// Serial mode: its place among the connection's reads (see the module's notes).
        n: Option<u64>,
        at: SystemTime,
        ev: &'static str,
        detail: Value,
    },
}

/// The spool file a record taken at `at` belongs in.
pub fn file_name(at: SystemTime) -> String {
    let local: DateTime<Local> = at.into();
    format!(
        "{FILE_PREFIX}{:04}{:02}{:02}{FILE_SUFFIX}",
        local.year(),
        local.month(),
        local.day()
    )
}

/// `at` as the spool writes it: local wall clock, milliseconds, offset.
pub fn timestamp(at: SystemTime) -> String {
    let local: DateTime<Local> = at.into();
    local.to_rfc3339_opts(SecondsFormat::Millis, false)
}

/// The line for `item`, newline included.
pub fn line(item: &Item) -> String {
    match item {
        Item::Bytes {
            conn,
            n,
            dir,
            at,
            bytes,
        } => format!(
            "{{\"v\":{LINE_VERSION},\"ts\":\"{}\",\"conn\":{conn},\"n\":{n},\"dir\":\"{}\",\"hex\":\"{}\"}}\n",
            timestamp(*at),
            dir.as_str(),
            hex(bytes)
        ),
        Item::Event {
            conn,
            n,
            at,
            ev,
            detail,
        } => format!(
            "{{\"v\":{LINE_VERSION},\"ts\":\"{}\",\"conn\":{conn},{}\"ev\":\"{ev}\",\"detail\":{}}}\n",
            timestamp(*at),
            n.map_or_else(String::new, |n| format!("\"n\":{n},")),
            detail
        ),
    }
}

fn item_time(item: &Item) -> SystemTime {
    match item {
        Item::Bytes { at, .. } | Item::Event { at, .. } => *at,
    }
}

/// Lower-case hex.
pub fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(DIGITS[usize::from(b >> 4)] as char);
        out.push(DIGITS[usize::from(b & 0x0F)] as char);
    }
    out
}

/// The bytes of a hex string; `None` if it is not one.
pub fn unhex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    let digit = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    };
    text.as_bytes()
        .chunks(2)
        .map(|pair| Some((digit(pair[0])? << 4) | digit(pair[1])?))
        .collect()
}

/// The forwarding threads' side of the queue. Clones share it.
#[derive(Clone)]
pub struct Recorder {
    tx: SyncSender<Item>,
    stats: Arc<Stats>,
    /// The writer is gone (it panicked): every record is dropped at once.
    writer_dead: Arc<AtomicBool>,
}

impl Recorder {
    /// Hand `item` to the writer, or count it as dropped. Never blocks.
    pub fn offer(&self, item: Item) {
        if self.writer_dead.load(Ordering::SeqCst) {
            Stats::add(&self.stats.records_dropped, 1);
            return;
        }
        match self.tx.try_send(item) {
            Ok(()) => {}
            Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) => {
                Stats::add(&self.stats.records_dropped, 1);
            }
        }
    }

    pub fn event(&self, conn: u64, ev: &'static str, detail: Value) {
        self.offer(Item::Event {
            conn,
            n: None,
            at: SystemTime::now(),
            ev,
            detail,
        });
    }

    /// An event that is part of the wire (serial mode): numbered `n` among the reads, timed
    /// `at` when it was seen.
    pub fn wire_event(&self, conn: u64, n: u64, at: SystemTime, ev: &'static str, detail: Value) {
        self.offer(Item::Event {
            conn,
            n: Some(n),
            at,
            ev,
            detail,
        });
    }

    /// Count a record that was never offered (its direction stopped being recorded).
    pub fn dropped(&self) {
        Stats::add(&self.stats.records_dropped, 1);
    }
}

/// Test hooks for the writer; all off in the program.
#[derive(Debug, Clone, Default)]
pub struct WriterHooks {
    /// Wait this long at each write to the file — at the very point of the write, with
    /// everything the writer holds while writing (a slow disk).
    pub delay_per_item: Option<Duration>,
    /// Block at each write to the file until this is requested (a hung disk).
    pub gate: Option<crate::stop::Stop>,
    /// Panic when handling the record with this number (1 = the first).
    pub panic_on_item: Option<u64>,
}

/// The writer thread.
pub struct Writer {
    stop: Arc<AtomicBool>,
    done: Receiver<()>,
}

/// Start the writer for `dir`; returns the queue's sending side and the thread's handle.
pub fn start(
    dir: PathBuf,
    capacity: usize,
    stats: Arc<Stats>,
    hooks: WriterHooks,
) -> std::io::Result<(Recorder, Writer)> {
    let (tx, rx) = mpsc::sync_channel::<Item>(capacity);
    let stop = Arc::new(AtomicBool::new(false));
    let writer_dead = Arc::new(AtomicBool::new(false));
    let (done_tx, done) = mpsc::channel::<()>();
    let thread_stop = Arc::clone(&stop);
    let thread_stats = Arc::clone(&stats);
    let thread_dead = Arc::clone(&writer_dead);
    std::thread::Builder::new()
        .name("spool-writer".to_owned())
        .spawn(move || {
            let stats = thread_stats;
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                write_loop(&rx, &dir, &stats, &thread_stop, &hooks);
            }));
            if let Err(payload) = result {
                // Recording ends here; forwarding does not notice. The record in hand and
                // whatever is still queued are lost — counted, as every later offer is.
                thread_dead.store(true, Ordering::SeqCst);
                let mut lost: u64 = 1;
                while rx.try_recv().is_ok() {
                    lost += 1;
                }
                Stats::add(&stats.records_dropped, lost);
                stats.error(kind::WRITER_PANICKED, &panic_text(payload.as_ref()));
            }
            drop(rx);
            let _ = done_tx.send(());
        })?;
    Ok((
        Recorder {
            tx,
            stats,
            writer_dead,
        },
        Writer { stop, done },
    ))
}

impl Writer {
    /// Write what is queued, sync, end the thread — waiting up to `wait` (a hung disk must
    /// not hang the stop).
    pub fn finish(self, wait: Duration) -> bool {
        self.stop.store(true, Ordering::SeqCst);
        self.done.recv_timeout(wait).is_ok()
    }
}

/// A panic's message.
pub fn panic_text(payload: &(dyn std::any::Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|s| (*s).to_owned())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "(no message)".to_owned())
}

fn write_loop(
    rx: &Receiver<Item>,
    dir: &Path,
    stats: &Stats,
    stop: &AtomicBool,
    hooks: &WriterHooks,
) {
    let mut out = DayFile::new(dir.to_path_buf(), hooks.clone());
    let mut handled: u64 = 0;
    let mut handle = |item: Item, out: &mut DayFile| {
        handled += 1;
        if hooks.panic_on_item == Some(handled) {
            panic!("test hook: writer panics on record {handled}");
        }
        out.append(&file_name(item_time(&item)), line(&item).as_bytes(), stats);
    };
    loop {
        match rx.recv_timeout(TICK) {
            Ok(item) => handle(item, &mut out),
            Err(RecvTimeoutError::Timeout) => out.tick(stats),
            Err(RecvTimeoutError::Disconnected) => break,
        }
        if stop.load(Ordering::SeqCst) {
            while let Ok(item) = rx.try_recv() {
                handle(item, &mut out);
            }
            break;
        }
    }
    out.close();
}

/// The open spool file and what the writer knows about it. Owned by the writer thread alone:
/// the writer holds no lock that a forwarding thread takes — it meets them only through the
/// bounded channel and atomic counters (`tests/recording.rs` pins this with a writer blocked at
/// its file write).
struct DayFile {
    dir: PathBuf,
    hooks: WriterHooks,
    open: Option<(String, File)>,
    /// After a failure: no attempt before this instant.
    retry_at: Option<Instant>,
    /// Inside a run of failures (the error is recorded once per run).
    failing: bool,
    /// Lines written since the last sync.
    dirty: bool,
    last_sync: Instant,
    last_presence_check: Instant,
}

impl DayFile {
    fn new(dir: PathBuf, hooks: WriterHooks) -> Self {
        Self {
            dir,
            hooks,
            open: None,
            retry_at: None,
            failing: false,
            dirty: false,
            last_sync: Instant::now(),
            last_presence_check: Instant::now(),
        }
    }

    fn append(&mut self, name: &str, line: &[u8], stats: &Stats) {
        self.check_presence(stats);
        if self.retry_at.is_some_and(|at| Instant::now() < at) {
            Stats::add(&stats.records_dropped, 1);
            return;
        }
        match self.write(name, line) {
            Ok(()) => {
                self.retry_at = None;
                self.failing = false;
                self.dirty = true;
                Stats::add(&stats.records_written, 1);
                if self.last_sync.elapsed() >= SYNC_EVERY {
                    self.sync();
                }
            }
            Err(e) => {
                Stats::add(&stats.records_dropped, 1);
                self.open = None;
                self.retry_at = Some(Instant::now() + RETRY_EVERY);
                if !self.failing {
                    self.failing = true;
                    stats.error(
                        kind::SPOOL_WRITE_FAILED,
                        &format!("{}: {e}", self.dir.join(name).display()),
                    );
                }
            }
        }
    }

    fn write(&mut self, name: &str, line: &[u8]) -> std::io::Result<()> {
        if self.open.as_ref().is_some_and(|(open, _)| open != name) {
            // A new local day.
            self.close();
        }
        if self.open.is_none() {
            std::fs::create_dir_all(&self.dir)?;
            let file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(self.dir.join(name))?;
            self.open = Some((name.to_owned(), file));
        }
        if let Some(delay) = self.hooks.delay_per_item {
            std::thread::sleep(delay);
        }
        if let Some(gate) = &self.hooks.gate {
            gate.wait();
        }
        let (_, file) = self.open.as_mut().expect("opened above");
        // One write per line: nothing is held back in the process.
        file.write_all(line)
    }

    /// Idle: sync what was written, and look for the file.
    fn tick(&mut self, stats: &Stats) {
        if self.dirty && self.last_sync.elapsed() >= SYNC_EVERY {
            self.sync();
        }
        self.check_presence(stats);
    }

    /// At most once a second: is the open file still in its folder? If it was removed under
    /// the writer, the writes would go on succeeding (on Linux) into a file nobody can see —
    /// close it; the next line opens it again (folder re-created) or fails and is counted.
    fn check_presence(&mut self, stats: &Stats) {
        if self.last_presence_check.elapsed() < SYNC_EVERY {
            return;
        }
        self.last_presence_check = Instant::now();
        if let Some((name, _)) = &self.open {
            let path = self.dir.join(name);
            if !path.is_file() {
                stats.error(
                    kind::SPOOL_FILE_VANISHED,
                    &format!("{} is gone; opening it again", path.display()),
                );
                self.open = None;
            }
        }
    }

    fn sync(&mut self) {
        if let Some((_, file)) = &self.open {
            let _ = file.sync_data();
        }
        self.dirty = false;
        self.last_sync = Instant::now();
    }

    fn close(&mut self) {
        self.sync();
        self.open = None;
    }
}

/// The first connection number for a tap starting on `dir`: one more than the largest `conn`
/// in the tail of the newest spool file, so a restart never reuses a number a spool line
/// already carries. 1 when there is no spool yet or it cannot be read.
pub fn first_conn(dir: &Path) -> u64 {
    newest_file(dir)
        .and_then(|file| largest_conn_in_tail(&file).ok())
        .map_or(1, |largest| largest.saturating_add(1))
}

fn newest_file(dir: &Path) -> Option<PathBuf> {
    std::fs::read_dir(dir)
        .ok()?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(FILE_PREFIX) && n.ends_with(FILE_SUFFIX))
        })
        .max()
}

/// How much of the newest file's end is read for [`first_conn`]: lines of one connection
/// are consecutive, so the last complete lines carry the largest number.
const TAIL_BYTES: u64 = 64 * 1024;

fn largest_conn_in_tail(file: &Path) -> std::io::Result<u64> {
    let mut f = File::open(file)?;
    let length = f.metadata()?.len();
    let start = length.saturating_sub(TAIL_BYTES);
    f.seek(SeekFrom::Start(start))?;
    let mut tail = Vec::new();
    f.take(TAIL_BYTES).read_to_end(&mut tail)?;
    let text = String::from_utf8_lossy(&tail);
    let mut lines = text.split('\n');
    if start > 0 {
        // The first piece is probably the end of a line cut in two.
        lines.next();
    }
    Ok(lines
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter_map(|v| v.get("conn").and_then(Value::as_u64))
        .max()
        .unwrap_or(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_round_trips() {
        let bytes: Vec<u8> = (0..=255).collect();
        assert_eq!(unhex(&hex(&bytes)), Some(bytes));
        assert_eq!(unhex("0"), None);
        assert_eq!(unhex("zz"), None);
    }

    #[test]
    fn a_bytes_line_has_the_documented_shape() {
        let at = SystemTime::UNIX_EPOCH + Duration::from_millis(1_765_620_015_123);
        let text = line(&Item::Bytes {
            conn: 5,
            n: 17,
            dir: Dir::C2d,
            at,
            bytes: vec![0xFD, b'U'],
        });
        assert!(text.ends_with('\n'));
        let value: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["v"], 1);
        assert_eq!(value["conn"], 5);
        assert_eq!(value["n"], 17);
        assert_eq!(value["dir"], "c2d");
        assert_eq!(value["hex"], "fd55");
        let ts = value["ts"].as_str().unwrap();
        // Local wall clock, milliseconds, offset: parses back to the same instant.
        let parsed = DateTime::parse_from_rfc3339(ts).unwrap();
        assert_eq!(parsed.timestamp_millis(), 1_765_620_015_123);
        assert_eq!(ts.len(), "2026-12-13T10:00:15.123+02:00".len(), "{ts}");
    }

    #[test]
    fn an_event_line_carries_n_only_when_it_is_part_of_the_wire() {
        let at = SystemTime::UNIX_EPOCH + Duration::from_millis(1_765_620_015_123);
        let event = |n| Item::Event {
            conn: 3,
            n,
            at,
            ev: "lines",
            detail: serde_json::json!({"side": "client"}),
        };
        let numbered: Value = serde_json::from_str(&line(&event(Some(42)))).unwrap();
        assert_eq!(numbered["n"], 42);
        assert_eq!(numbered["ev"], "lines");
        assert_eq!(numbered["detail"]["side"], "client");
        let plain: Value = serde_json::from_str(&line(&event(None))).unwrap();
        assert!(plain.get("n").is_none());
        assert_eq!(plain["conn"], 3);
    }
}
