//! What the tap has done, and the small JSON file that says so.
//!
//! The file is `<spool folder>\maria304-tap.heartbeat.json`, rewritten WHOLE (a temporary file
//! in the same folder, then a rename over the old one) by a thread of its own: at start, every
//! [`EVERY`], at once when a client connects or leaves, and a last time on a clean stop with
//! `counters.stopped = 1`. A killed tap simply stops updating it. Its shape follows the
//! companions' contract (`docs/operations/companion-heartbeat.md`: `schema_version`,
//! `component`, `version`, `pid`, `started_at`, `updated_at`, `rss_bytes`, `host`,
//! `counters`, `last_errors`) plus the tap's own fields (`listen`, `listening`, `device`,
//! `spool`, `connected`, `current_conn`), which a reader of that contract ignores.
//!
//! With `--heartbeat-dir DIR` every write also goes to `DIR\maria304-tap.heartbeat.json` (the
//! companions folder the gateway reads): the same bytes, written the same way (a temporary file
//! in DIR, then a rename), after the spool folder's copy, on the same thread. DIR is created
//! when missing.
//!
//! A heartbeat that cannot be written never touches forwarding: the failure is counted
//! (`heartbeat_writes_failed`; for the second copy `heartbeat_copy_writes_failed`, and a
//! `heartbeat_copy_failed` error once per run of failures) and the next write tries again. A
//! second copy that cannot be written does not stop the first.

use std::collections::VecDeque;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, PoisonError};
use std::time::Duration;

use serde_json::{json, Value};

/// The file's name, in the spool folder.
pub const FILE_NAME: &str = "maria304-tap.heartbeat.json";
/// The component's name (companions' contract).
pub const COMPONENT: &str = "maria304-tap";
/// Version of the file's shape.
pub const SCHEMA_VERSION: u32 = 1;
/// How often the file is rewritten while nothing happens.
pub const EVERY: Duration = Duration::from_secs(10);
/// How many errors the file keeps (the newest).
pub const ERRORS_KEPT: usize = 20;
/// An error's text is cut to this many characters.
pub const TEXT_MAX_CHARS: usize = 500;

/// The error kinds the tap records — a fixed set; the README lists them.
pub mod kind {
    /// The listening address could not be bound (retried every 2 s).
    pub const LISTEN_FAILED: &str = "listen_failed";
    /// `accept` failed (retried; recorded once per run of failures).
    pub const ACCEPT_FAILED: &str = "accept_failed";
    /// `accept` failed so many times in a row that the listening socket was closed and is
    /// bound again (`listening` is `null` until it is).
    pub const LISTENER_RESET: &str = "listener_reset";
    /// The device could not be reached when a client connected; the client was closed.
    pub const DEVICE_UNREACHABLE: &str = "device_unreachable";
    /// A line could not be appended to the spool (recorded once per run of failures).
    pub const SPOOL_WRITE_FAILED: &str = "spool_write_failed";
    /// The open spool file disappeared from its folder; it is opened again.
    pub const SPOOL_FILE_VANISHED: &str = "spool_file_vanished";
    /// The spool writer panicked: recording stopped, forwarding goes on.
    pub const WRITER_PANICKED: &str = "writer_panicked";
    /// Recording one direction of a connection panicked: that direction is no longer
    /// recorded, its bytes still pass.
    pub const RECORDER_PANICKED: &str = "recorder_panicked";
    /// A connection's own thread could not start or panicked; both sockets were closed.
    pub const SESSION_FAILED: &str = "session_failed";
    /// The heartbeat's second copy (`--heartbeat-dir`) could not be written (recorded once per
    /// run of failures, counted every time); the first copy and forwarding go on.
    pub const HEARTBEAT_COPY_FAILED: &str = "heartbeat_copy_failed";
}

/// One entry of `last_errors`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErrorEntry {
    pub at: String,
    pub kind: String,
    pub text: String,
}

/// Every counter, updated by the forwarding threads with relaxed atomics (they only ever add).
#[derive(Default)]
pub struct Stats {
    /// Clients served (a device connection was attempted for them).
    pub connections: AtomicU64,
    pub refused_second_client: AtomicU64,
    pub device_unreachable: AtomicU64,
    /// Bytes passed from 1C to the device.
    pub bytes_c2d: AtomicU64,
    /// Bytes passed from the device to 1C.
    pub bytes_d2c: AtomicU64,
    /// Spool lines written (frames and events).
    pub records_written: AtomicU64,
    /// Spool lines lost: queue full, writer dead, disk failing.
    pub records_dropped: AtomicU64,
    pub heartbeat_writes_failed: AtomicU64,
    /// Failed writes of the second copy (`--heartbeat-dir`).
    pub heartbeat_copy_writes_failed: AtomicU64,
    connected: AtomicBool,
    current_conn: AtomicU64,
    listening: Mutex<Option<String>>,
    errors: Mutex<VecDeque<ErrorEntry>>,
}

/// The counters at one moment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    pub connections: u64,
    pub refused_second_client: u64,
    pub device_unreachable: u64,
    pub bytes_c2d: u64,
    pub bytes_d2c: u64,
    pub records_written: u64,
    pub records_dropped: u64,
    pub heartbeat_writes_failed: u64,
    pub heartbeat_copy_writes_failed: u64,
    pub connected: bool,
    pub current_conn: Option<u64>,
    pub listening: Option<String>,
    pub errors: Vec<ErrorEntry>,
}

impl Stats {
    pub fn add(counter: &AtomicU64, by: u64) {
        counter.fetch_add(by, Ordering::Relaxed);
    }

    pub fn error(&self, kind: &str, text: &str) {
        let mut errors = self.errors.lock().unwrap_or_else(PoisonError::into_inner);
        if errors.len() == ERRORS_KEPT {
            errors.pop_front();
        }
        errors.push_back(ErrorEntry {
            at: utc_now(),
            kind: kind.to_owned(),
            text: text.chars().take(TEXT_MAX_CHARS).collect(),
        });
    }

    /// The connection being served, if any.
    pub fn current_conn(&self) -> Option<u64> {
        self.connected
            .load(Ordering::Relaxed)
            .then(|| self.current_conn.load(Ordering::Relaxed))
    }

    pub(crate) fn set_connected(&self, conn: Option<u64>) {
        self.current_conn
            .store(conn.unwrap_or(0), Ordering::Relaxed);
        self.connected.store(conn.is_some(), Ordering::Relaxed);
    }

    pub(crate) fn set_listening(&self, address: Option<String>) {
        *self
            .listening
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = address;
    }

    pub fn snapshot(&self) -> Snapshot {
        let load = |c: &AtomicU64| c.load(Ordering::Relaxed);
        let connected = self.connected.load(Ordering::Relaxed);
        Snapshot {
            connections: load(&self.connections),
            refused_second_client: load(&self.refused_second_client),
            device_unreachable: load(&self.device_unreachable),
            bytes_c2d: load(&self.bytes_c2d),
            bytes_d2c: load(&self.bytes_d2c),
            records_written: load(&self.records_written),
            records_dropped: load(&self.records_dropped),
            heartbeat_writes_failed: load(&self.heartbeat_writes_failed),
            heartbeat_copy_writes_failed: load(&self.heartbeat_copy_writes_failed),
            connected,
            current_conn: connected.then(|| load(&self.current_conn)),
            listening: self
                .listening
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone(),
            errors: self
                .errors
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .iter()
                .cloned()
                .collect(),
        }
    }
}

/// What does not change while the tap runs.
#[derive(Debug, Clone)]
pub struct Identity {
    pub pid: u32,
    pub started_at: String,
    pub listen: String,
    pub device: String,
    pub spool: String,
    /// The folder of the second copy (`--heartbeat-dir`), if any.
    pub heartbeat_copy: Option<String>,
}

/// The heartbeat document for `snapshot`.
pub fn render(identity: &Identity, snapshot: &Snapshot, stopped: bool) -> Value {
    let errors: Vec<Value> = snapshot
        .errors
        .iter()
        .map(|e| json!({"at": e.at, "kind": e.kind, "text": e.text}))
        .collect();
    json!({
        "schema_version": SCHEMA_VERSION,
        "component": COMPONENT,
        "version": crate::BUILD_IDENTITY,
        "pid": identity.pid,
        "started_at": identity.started_at,
        "updated_at": utc_now(),
        "rss_bytes": rss_bytes(),
        "host": {
            "os_family": std::env::consts::OS,
            "os_version": os_version(),
            "arch": std::env::consts::ARCH,
        },
        "listen": identity.listen,
        "listening": snapshot.listening,
        "device": identity.device,
        "spool": identity.spool,
        "heartbeat_copy": identity.heartbeat_copy,
        "connected": snapshot.connected,
        "current_conn": snapshot.current_conn,
        "counters": {
            "connections": snapshot.connections,
            "refused_second_client": snapshot.refused_second_client,
            "device_unreachable": snapshot.device_unreachable,
            "bytes_c2d": snapshot.bytes_c2d,
            "bytes_d2c": snapshot.bytes_d2c,
            "records_written": snapshot.records_written,
            "records_dropped": snapshot.records_dropped,
            "heartbeat_writes_failed": snapshot.heartbeat_writes_failed,
            "heartbeat_copy_writes_failed": snapshot.heartbeat_copy_writes_failed,
            "connected": u64::from(snapshot.connected),
            "stopped": u64::from(stopped),
        },
        "last_errors": errors,
    })
}

/// The heartbeat file in `spool_dir`.
pub fn path(spool_dir: &Path) -> PathBuf {
    spool_dir.join(FILE_NAME)
}

pub(crate) enum Beat {
    /// Write now (a client came or went).
    Now,
    /// The last write: `stopped = 1`; the thread ends.
    Final,
}

/// The heartbeat's own thread.
pub(crate) struct Ticker {
    tx: mpsc::Sender<Beat>,
    done: mpsc::Receiver<()>,
}

impl Ticker {
    /// The thread: the file in `spool_dir`, and — when `copy_dir` is given — the same file in
    /// it too.
    pub(crate) fn spawn(
        spool_dir: &Path,
        copy_dir: Option<&Path>,
        identity: Identity,
        stats: Arc<Stats>,
        every: Duration,
    ) -> std::io::Result<Self> {
        let (tx, rx) = mpsc::channel::<Beat>();
        let (done_tx, done) = mpsc::channel::<()>();
        let temporary_name = format!("{FILE_NAME}.{}.tmp", identity.pid);
        let target = path(spool_dir);
        let temporary = spool_dir.join(&temporary_name);
        let copy = copy_dir.map(|dir| (dir.to_path_buf(), path(dir), dir.join(&temporary_name)));
        std::thread::Builder::new()
            .name("heartbeat".to_owned())
            .spawn(move || {
                let mut copy_failing = false;
                let mut write = |stopped: bool| {
                    let bytes = serde_json::to_vec(&render(&identity, &stats.snapshot(), stopped))
                        .unwrap_or_default();
                    if replace_atomically(&target, &temporary, &bytes).is_err() {
                        Stats::add(&stats.heartbeat_writes_failed, 1);
                    }
                    // The second copy after the first, whatever became of it.
                    let Some((dir, copy_target, copy_temporary)) = &copy else {
                        return;
                    };
                    let copied = std::fs::create_dir_all(dir)
                        .and_then(|()| replace_atomically(copy_target, copy_temporary, &bytes));
                    match copied {
                        Ok(()) => copy_failing = false,
                        Err(e) => {
                            Stats::add(&stats.heartbeat_copy_writes_failed, 1);
                            if !copy_failing {
                                copy_failing = true;
                                stats.error(
                                    kind::HEARTBEAT_COPY_FAILED,
                                    &format!("{}: {e}", copy_target.display()),
                                );
                            }
                        }
                    }
                };
                write(false);
                loop {
                    match rx.recv_timeout(every) {
                        Ok(Beat::Now) | Err(mpsc::RecvTimeoutError::Timeout) => write(false),
                        Ok(Beat::Final) => {
                            write(true);
                            break;
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
                let _ = done_tx.send(());
            })?;
        Ok(Self { tx, done })
    }

    /// A sender that asks for a write now; never blocks.
    pub(crate) fn poker(&self) -> mpsc::Sender<Beat> {
        self.tx.clone()
    }

    /// The last write, waiting for it up to `wait`.
    pub(crate) fn finish(self, wait: Duration) {
        let _ = self.tx.send(Beat::Final);
        let _ = self.done.recv_timeout(wait);
    }
}

/// Replace `path` with `bytes` so that a reader sees the old file or the new one, never a
/// part: write a temporary file in the same folder, flush it, rename it over `path`.
fn replace_atomically(path: &Path, temporary: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let written = (|| {
        let mut file = std::fs::File::create(temporary)?;
        file.write_all(bytes)?;
        file.sync_all()
    })();
    if let Err(e) = written {
        let _ = std::fs::remove_file(temporary);
        return Err(e);
    }
    // On Windows a reader holding the file open without delete sharing makes the rename fail
    // for as long as it reads: try a few times.
    let mut attempt = 0;
    loop {
        match std::fs::rename(temporary, path) {
            Ok(()) => return Ok(()),
            Err(_) if attempt < 4 => {
                attempt += 1;
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(e) => {
                let _ = std::fs::remove_file(temporary);
                return Err(e);
            }
        }
    }
}

/// Now, RFC 3339 in UTC to the second (`2026-12-13T08:00:00Z`) — the companions' contract.
pub fn utc_now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

#[cfg(target_os = "linux")]
fn os_version() -> Option<String> {
    std::fs::read_to_string("/proc/sys/kernel/osrelease")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

#[cfg(not(target_os = "linux"))]
fn os_version() -> Option<String> {
    None
}

/// Resident memory where it is cheap to know (Linux); `None` elsewhere.
fn rss_bytes() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        let line = status.lines().find(|l| l.starts_with("VmRSS:"))?;
        let kilobytes: u64 = line
            .trim_start_matches("VmRSS:")
            .trim()
            .trim_end_matches("kB")
            .trim()
            .parse()
            .ok()?;
        Some(kilobytes * 1024)
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}
