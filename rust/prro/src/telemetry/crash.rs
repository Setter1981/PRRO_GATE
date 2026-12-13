//! Crash capture: a panic hook that writes a crash record, synchronously, to a `crashes`
//! folder beside the main database, then hands the panic to the hook that was there before —
//! so a panic does exactly what it did before the hook (the release profile unwinds: a panic
//! in a spawned task ends that task only — the supervisor sees the task end; a panic on the
//! main thread ends the process).
//!
//! A record holds: the time, the version and commit, the thread's name, `file:line`, the
//! message (sent only at consent level 2; level 1 gets its SHA-256), and a captured backtrace
//! capped at [`MAX_FRAMES`] lines. A release build carries no line tables (`[profile.release]`
//! sets no `debug`), so its frames are symbol names only; the panic's own `file:line` is
//! always there (it is compiled into the panic site).
//!
//! The journal reads the records (at start and on every tick) into problems of class "our
//! defect"; the report carries them in `crashes[]`.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};

pub const MAX_FRAMES: usize = 64;
pub const MAX_MESSAGE_CHARS: usize = 2000;
/// Records kept in the folder (the oldest are removed beyond it).
pub const MAX_RECORDS: usize = 200;

static CRASH_DIR: OnceLock<PathBuf> = OnceLock::new();
static SEQ: AtomicU64 = AtomicU64::new(0);

/// A crash record as written.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrashRecord {
    pub at: String,
    pub version: String,
    pub git_sha: Option<String>,
    pub pid: u32,
    pub thread: Option<String>,
    pub location: Option<String>,
    pub message: String,
    pub backtrace: Vec<String>,
}

/// `<db dir>/crashes`.
pub fn crashes_dir_for(db_path: &Path) -> PathBuf {
    db_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.join("crashes"))
        .unwrap_or_else(|| PathBuf::from("crashes"))
}

/// Install the hook (first thing in `main`). Until [`set_dir`] names a folder the hook only
/// passes the panic on.
pub fn install_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if let Some(dir) = CRASH_DIR.get() {
            // Never let the record's own failure turn into a second panic.
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                write_record(dir, info);
            }));
        }
        previous(info);
    }));
}

/// Where the hook writes (set once the config is read).
pub fn set_dir(dir: PathBuf) {
    let _ = CRASH_DIR.set(dir);
}

fn write_record(dir: &Path, info: &std::panic::PanicHookInfo<'_>) {
    let payload = info.payload();
    let message = payload
        .downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "(no message)".to_string());
    let backtrace = std::backtrace::Backtrace::force_capture().to_string();
    let record = CrashRecord {
        at: super::rfc3339(chrono::Utc::now()),
        version: crate::problems::gateway_version(),
        git_sha: crate::problems::git_sha().map(str::to_string),
        pid: std::process::id(),
        thread: std::thread::current().name().map(str::to_string),
        location: info
            .location()
            .map(|l| format!("{}:{}", l.file(), l.line())),
        message: message.chars().take(MAX_MESSAGE_CHARS).collect(),
        backtrace: backtrace
            .lines()
            .map(|l| l.trim().chars().take(200).collect::<String>())
            .filter(|l| !l.is_empty())
            .take(MAX_FRAMES)
            .collect(),
    };
    let Ok(json) = serde_json::to_vec_pretty(&record) else {
        return;
    };
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    let name = format!(
        "crash-{}-{}-{}.json",
        chrono::Utc::now().timestamp_millis(),
        record.pid,
        SEQ.fetch_add(1, Ordering::Relaxed)
    );
    if let Ok(mut f) = std::fs::File::create(dir.join(name)) {
        let _ = f.write_all(&json);
        let _ = f.sync_all();
    }
}

/// The records in `dir`, oldest first (unreadable files skipped), each with its file name.
pub fn read_records(dir: &Path) -> Vec<(String, CrashRecord)> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<(String, CrashRecord)> = entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            if !(name.starts_with("crash-") && name.ends_with(".json")) {
                return None;
            }
            let text = std::fs::read(e.path()).ok()?;
            Some((name, serde_json::from_slice(&text).ok()?))
        })
        .collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    if out.len() > MAX_RECORDS {
        for (name, _) in out.drain(..out.len() - MAX_RECORDS) {
            let _ = std::fs::remove_file(dir.join(name));
        }
    }
    out
}

/// SHA-256 (hex) of a message — what level 1 carries instead of the text.
pub fn message_sha256(message: &str) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(message.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}
