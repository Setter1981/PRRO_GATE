//! The mirror's heartbeat: a small JSON file in a companions folder that says this process is
//! alive, what it has done and what went wrong. The gateway's telemetry reads it.
//!
//! The contract — folder, name, shape, atomicity, staleness — is
//! `docs/operations/companion-heartbeat.md`; the behaviour and the field shapes are those of
//! `windows/webcheck-mirror`'s heartbeat (written again here: the two packages share no code).
//! In short: `maria304-mirror.heartbeat.json`, rewritten WHOLE (a temporary file in the same
//! folder, then a rename over the old one) every [`EVERY`] by a thread of its own, at once after
//! an error, and a last time on a clean stop with `stopped: 1`. A killed mirror simply stops
//! updating it.
//!
//! What it never holds: tax numbers, cashier names or ids, goods, card data, passwords. Counter
//! names are fixed or a translator's / the gateway's code (checked: `[A-Z0-9_]`, at most
//! [`CODE_MAX_CHARS`]); an error's text is the operation's key, what the device and the gateway
//! answered, with the gateway's message cleaned ([`clean_gateway_message`]).
//!
//! A heartbeat that cannot be written never stops the mirror: the failure is counted
//! (`heartbeat_writes_failed`) and the next write tries again.

use std::collections::{BTreeMap, VecDeque};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex, MutexGuard, PoisonError, TryLockError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Serialize;

/// Version of the file's shape.
pub const SCHEMA_VERSION: u32 = 1;
/// The component's name: in the file, and in the file's name.
pub const COMPONENT: &str = "maria304-mirror";
/// How many errors the file keeps (the newest).
pub const ERRORS_KEPT: usize = 20;
/// An error's text is cut to this many characters.
pub const TEXT_MAX_CHARS: usize = 500;
/// How often the file is rewritten while the mirror runs — half the contract's 60 s, so one
/// late write is not yet a missed one.
pub const EVERY: Duration = Duration::from_secs(30);
/// Distinct codes counted by name per family (`not_mirrored.<CODE>`, `diverged.<CODE>`); the
/// rest go to `<family>.other`. With the fixed counters the file stays within the 64 names the
/// gateway's reader keeps (it keeps the first 64 in name order).
pub const CODES_KEPT: usize = 20;
/// A code longer than this, or with any character but `A-Z`, `0-9`, `_`, is counted as `other`.
pub const CODE_MAX_CHARS: usize = 40;

/// The error kinds this component writes — a fixed set; the README lists them with meanings.
pub mod kind {
    /// An operation the device accepted that the gateway refused, or whose sums (a receipt's,
    /// a shift's before a Z) differ from the device's. The run goes on.
    pub const DIVERGED: &str = "diverged";
    /// The gateway did not answer after every retry, or kept saying "come back" for
    /// `run::BUSY_WAIT_CAP` (the run stopped there).
    pub const GATEWAY_UNREACHABLE: &str = "gateway_unreachable";
    /// The gateway does not say the register is a test one (the run stopped; nothing was sent
    /// to it).
    pub const NOT_TEST_REGISTER: &str = "not_test_register";
    /// A spool line of a newer format (the run stopped there).
    pub const SPOOL_NEWER_FORMAT: &str = "spool_newer_format";
    /// The spool folder or a spool file could not be read (the run stopped).
    pub const SPOOL_READ_FAILED: &str = "spool_read_failed";
    /// The state file could not be read, or is damaged (the run stopped).
    pub const STATE_READ_FAILED: &str = "state_read_failed";
    /// The state file could not be written (the run stopped).
    pub const STATE_WRITE_FAILED: &str = "state_write_failed";
    /// The journal could not be appended to (the run stopped).
    pub const JOURNAL_WRITE_FAILED: &str = "journal_write_failed";
    /// Lines are missing from a serial link's recording (the text names them). The run goes on.
    pub const SPOOL_GAP: &str = "spool_gap";
    /// The mirror panicked; the text says where.
    pub const PANIC: &str = "panic";

    /// Every kind above.
    pub const ALL: [&str; 10] = [
        DIVERGED,
        GATEWAY_UNREACHABLE,
        NOT_TEST_REGISTER,
        SPOOL_NEWER_FORMAT,
        SPOOL_READ_FAILED,
        STATE_READ_FAILED,
        STATE_WRITE_FAILED,
        JOURNAL_WRITE_FAILED,
        SPOOL_GAP,
        PANIC,
    ];
}

/// The counters this component writes. Every counter counts since `started_at`, except
/// `spool_lines_pending` and `stopped`, which are current values.
pub mod counter {
    /// Passes over the spool (one a second with `--follow`).
    pub const PASSES: &str = "passes";
    /// Operations sent to the gateway and answered: `match` + `diverged` + `unverified`.
    pub const OPERATIONS_POSTED: &str = "operations_posted";
    /// Every POST to the gateway: repeats, and the mirror's own (the X before a Z, a shift
    /// open), included.
    pub const COMMANDS_POSTED: &str = "commands_posted";
    /// POSTs that repeated an unanswered or still-in-progress command (same command, same key).
    pub const RETRIES: &str = "retries";
    /// Answers with HTTP status 500..=599.
    pub const GATEWAY_5XX: &str = "gateway_5xx";
    /// Times the gateway said "come back" (HTTP 503 `GATEWAY_UPDATING` / `GATEWAY_STARTING`: it
    /// installs a new version of itself, or is starting) and the mirror waited to send the same
    /// request again. Such an answer is not an answer: not a divergence, not a `gateway_5xx`.
    pub const GATEWAY_BUSY_WAITS: &str = "gateway_busy_waits";
    /// Journal results, as in the journal (see the README).
    pub const MATCH: &str = "match";
    pub const DIVERGED: &str = "diverged";
    pub const UNVERIFIED: &str = "unverified";
    pub const NOT_MIRRORED: &str = "not_mirrored";
    /// Client frames of no fiscal meaning, and zero receipts on a shift already open.
    pub const IGNORED: &str = "ignored";
    /// Complete spool lines that are not valid spool lines.
    pub const UNREADABLE_LINES: &str = "unreadable_lines";
    /// Shifts the mirror opened itself (the gateway had none for an operation).
    pub const SHIFT_OPENED: &str = "shift_opened";
    /// Complete spool lines (reads) not dealt with yet: how far the mirror is behind the tap.
    pub const SPOOL_LINES_PENDING: &str = "spool_lines_pending";
    /// Holes in a serial link's recording: lines the tap could not write, or a file cut.
    pub const SPOOL_GAPS: &str = "spool_gaps";
    pub const STATE_WRITES_FAILED: &str = "state_writes_failed";
    pub const JOURNAL_WRITES_FAILED: &str = "journal_writes_failed";
    pub const HEARTBEAT_WRITES_FAILED: &str = "heartbeat_writes_failed";
    /// 0 while running; 1 in the last heartbeat of a mirror that stopped on its own.
    pub const STOPPED: &str = "stopped";

    /// Every fixed name above.
    pub const ALL: [&str; 19] = [
        PASSES,
        OPERATIONS_POSTED,
        COMMANDS_POSTED,
        RETRIES,
        GATEWAY_5XX,
        GATEWAY_BUSY_WAITS,
        MATCH,
        DIVERGED,
        UNVERIFIED,
        NOT_MIRRORED,
        IGNORED,
        UNREADABLE_LINES,
        SHIFT_OPENED,
        SPOOL_LINES_PENDING,
        SPOOL_GAPS,
        STATE_WRITES_FAILED,
        JOURNAL_WRITES_FAILED,
        HEARTBEAT_WRITES_FAILED,
        STOPPED,
    ];

    /// `not_mirrored.<CODE>`: `not_mirrored` by the code in the journal.
    pub const NOT_MIRRORED_BY: &str = "not_mirrored";
    /// `diverged.<CODE>`: `diverged` by the gateway's error code, or `SUMS_DIFFER` (a receipt
    /// both accepted, with other sums), `SHIFT_DIFFERS` (the shift before a Z), `HTTP_<status>`
    /// (a refusal without a code).
    pub const DIVERGED_BY: &str = "diverged";
}

/// One entry of `last_errors`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ErrorEntry {
    pub at: String,
    pub kind: String,
    pub text: String,
}

/// Where the mirror runs. Every field is optional.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Host {
    /// `windows`, `linux`, … (Rust's `std::env::consts::OS`).
    pub os_family: &'static str,
    /// Windows: the version `ver` prints (`6.0.6002`); Linux: the kernel release.
    pub os_version: Option<String>,
    /// `x86`, `x86_64`, … (Rust's `std::env::consts::ARCH`).
    pub arch: &'static str,
}

impl Host {
    /// Gathered once, at start. Nothing here can fail the mirror: what cannot be found is `None`.
    pub fn gather() -> Self {
        Self {
            os_family: std::env::consts::OS,
            os_version: os_version(),
            arch: std::env::consts::ARCH,
        }
    }
}

#[cfg(target_os = "linux")]
fn os_version() -> Option<String> {
    std::fs::read_to_string("/proc/sys/kernel/osrelease")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

#[cfg(windows)]
fn os_version() -> Option<String> {
    use std::os::windows::process::CommandExt;
    // No API for it without `unsafe` (denied in this crate); `ver` prints
    // "Microsoft Windows [Version 6.0.6002]". Once, at start; no window.
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let output = std::process::Command::new("cmd")
        .args(["/C", "ver"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    let start = text.find("Version ")? + "Version ".len();
    let version: String = text[start..]
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    (!version.is_empty()).then_some(version)
}

#[cfg(not(any(windows, target_os = "linux")))]
fn os_version() -> Option<String> {
    None
}

/// The resident memory of this process, where it is cheap to know: Linux (`/proc`). On
/// Windows it needs a system call this crate cannot make without `unsafe` — `None`.
pub fn rss_bytes() -> Option<u64> {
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

/// A translator's or the gateway's code as a counter name's last part: itself when it is
/// `[A-Z0-9_]`, 1..=[`CODE_MAX_CHARS`] long; `None` otherwise (counted as `other`).
fn code_part(code: &str) -> Option<&str> {
    let plain = !code.is_empty()
        && code.len() <= CODE_MAX_CHARS
        && code
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_');
    plain.then_some(code)
}

/// The gateway's error message as an error's text may carry it: every value of `known` (the
/// operation's cashier names and ids, goods, card data — what the mirror itself sent) is
/// written `***`, and every run of 8 or more digits (a tax number, a fiscal number, a card
/// number) `#…#`. Amounts stay (owner's rule for the test period).
pub fn clean_gateway_message(message: &str, known: &[String]) -> String {
    let mut text = message.to_owned();
    let mut known: Vec<&str> = known
        .iter()
        .map(|value| value.trim())
        .filter(|value| value.chars().count() >= 3)
        .collect();
    // The longest first: a name that holds a shorter one is hidden whole.
    known.sort_by_key(|value| std::cmp::Reverse(value.len()));
    for value in known {
        text = text.replace(value, "***");
    }
    fn flush(digits: &mut String, out: &mut String) {
        if digits.len() >= 8 {
            out.extend(std::iter::repeat_n('#', digits.len()));
        } else {
            out.push_str(digits);
        }
        digits.clear();
    }
    let mut out = String::with_capacity(text.len());
    let mut digits = String::new();
    for c in text.chars() {
        if c.is_ascii_digit() {
            digits.push(c);
        } else {
            flush(&mut digits, &mut out);
            out.push(c);
        }
    }
    flush(&mut digits, &mut out);
    out
}

struct Inner {
    counters: BTreeMap<String, u64>,
    errors: VecDeque<ErrorEntry>,
}

struct Shared {
    path: PathBuf,
    temporary: PathBuf,
    pid: u32,
    started_at: String,
    host: Host,
    /// Counters and errors.
    inner: Mutex<Inner>,
    /// Held while the file is written, so two writers never share the temporary file. Always
    /// taken BEFORE `inner`, never while holding it.
    file: Mutex<()>,
}

/// The file as written.
#[derive(Serialize)]
struct Document<'a> {
    schema_version: u32,
    component: &'static str,
    version: &'static str,
    pid: u32,
    started_at: &'a str,
    updated_at: String,
    rss_bytes: Option<u64>,
    host: &'a Host,
    counters: &'a BTreeMap<String, u64>,
    last_errors: &'a VecDeque<ErrorEntry>,
}

/// A handle on the heartbeat; clones share it.
#[derive(Clone)]
pub struct Heartbeat {
    shared: Arc<Shared>,
}

impl Heartbeat {
    /// A heartbeat in `dir` (created if missing). Nothing is written yet — see [`Self::write`].
    pub fn new(dir: &Path) -> std::io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        let name = format!("{COMPONENT}.heartbeat.json");
        let pid = std::process::id();
        let counters = counter::ALL
            .iter()
            .map(|name| ((*name).to_owned(), 0))
            .collect();
        Ok(Self {
            shared: Arc::new(Shared {
                path: dir.join(&name),
                // Never matches `*.heartbeat.json`: a reader cannot mistake it for the file.
                temporary: dir.join(format!("{name}.{pid}.tmp")),
                pid,
                started_at: rfc3339_utc(SystemTime::now()),
                host: Host::gather(),
                inner: Mutex::new(Inner {
                    counters,
                    errors: VecDeque::new(),
                }),
                file: Mutex::new(()),
            }),
        })
    }

    /// The heartbeat file.
    pub fn path(&self) -> &Path {
        &self.shared.path
    }

    fn inner(&self) -> MutexGuard<'_, Inner> {
        self.shared
            .inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Add `by` to a counter.
    pub fn add(&self, name: &str, by: u64) {
        let mut inner = self.inner();
        let value = inner.counters.entry(name.to_owned()).or_default();
        *value = value.saturating_add(by);
    }

    /// Add one to `<family>.<code>` — or to `<family>.other` when the code is not a plain code,
    /// or when [`CODES_KEPT`] other codes of the family are counted already.
    pub fn add_code(&self, family: &str, code: &str) {
        let mut inner = self.inner();
        let prefix = format!("{family}.");
        let other = format!("{prefix}other");
        let name = match code_part(code) {
            Some(code) => {
                let name = format!("{prefix}{code}");
                let kept = inner
                    .counters
                    .keys()
                    .filter(|key| key.starts_with(&prefix) && **key != other)
                    .count();
                if inner.counters.contains_key(&name) || kept < CODES_KEPT {
                    name
                } else {
                    other
                }
            }
            None => other,
        };
        let value = inner.counters.entry(name).or_default();
        *value = value.saturating_add(1);
    }

    /// Set a counter that is a current value, not a count.
    pub fn set(&self, name: &str, value: u64) {
        self.inner().counters.insert(name.to_owned(), value);
    }

    /// Record an error and write the file at once.
    pub fn error(&self, kind: &str, text: &str) {
        push_error(&mut self.inner(), kind, text);
        let _ = self.write();
    }

    /// The counters as they are now.
    pub fn counters(&self) -> BTreeMap<String, u64> {
        self.inner().counters.clone()
    }

    /// The kept errors, oldest first.
    pub fn errors(&self) -> Vec<ErrorEntry> {
        self.inner().errors.iter().cloned().collect()
    }

    /// The clean stop: `stopped: 1`, and a last write.
    pub fn stop(&self) {
        self.set(counter::STOPPED, 1);
        let _ = self.write();
    }

    /// Rewrite the file now. A failure is counted (`heartbeat_writes_failed`) and returned;
    /// the caller is free to ignore it.
    pub fn write(&self) -> std::io::Result<()> {
        let _file = self
            .shared
            .file
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let bytes = self.render(&self.inner());
        self.replace_file(&bytes)
    }

    fn render(&self, inner: &Inner) -> Vec<u8> {
        let document = Document {
            schema_version: SCHEMA_VERSION,
            component: COMPONENT,
            version: crate::BUILD_IDENTITY,
            pid: self.shared.pid,
            started_at: &self.shared.started_at,
            updated_at: rfc3339_utc(SystemTime::now()),
            rss_bytes: rss_bytes(),
            host: &self.shared.host,
            counters: &inner.counters,
            last_errors: &inner.errors,
        };
        serde_json::to_vec(&document).expect("plain strings and numbers")
    }

    fn replace_file(&self, bytes: &[u8]) -> std::io::Result<()> {
        let result = replace_atomically(&self.shared.path, &self.shared.temporary, bytes);
        if result.is_err() {
            self.add(counter::HEARTBEAT_WRITES_FAILED, 1);
        }
        result
    }

    /// Rewrite the file every `every` on a thread of its own, until the returned [`Ticker`]
    /// is dropped. The mirror's own thread may wait minutes on the gateway; the heartbeat must
    /// not.
    pub fn tick_every(&self, every: Duration) -> std::io::Result<Ticker> {
        let (stop, stopped) = mpsc::channel::<()>();
        let heartbeat = self.clone();
        let thread = std::thread::Builder::new()
            .name("heartbeat".to_owned())
            .spawn(move || {
                while let Err(mpsc::RecvTimeoutError::Timeout) = stopped.recv_timeout(every) {
                    let _ = heartbeat.write();
                }
            })?;
        Ok(Ticker {
            stop: Some(stop),
            thread: Some(thread),
        })
    }

    /// Record a panic — where, and its message — as `kind: "panic"` and write the file before
    /// the process dies. Best effort: the default hook still prints the panic first.
    pub fn install_panic_hook(&self) {
        let heartbeat = self.clone();
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            previous(info);
            heartbeat.record_panic(info);
        }));
    }

    fn record_panic(&self, info: &std::panic::PanicHookInfo<'_>) {
        let location = info.location().map_or_else(
            || "unknown location".to_owned(),
            |l| format!("{}:{}:{}", l.file(), l.line(), l.column()),
        );
        let payload = info.payload();
        let message = payload
            .downcast_ref::<&str>()
            .map(|s| (*s).to_owned())
            .or_else(|| payload.downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "(no message)".to_owned());
        let text = format!("panicked at {location}: {message}");
        // The panicking thread may itself hold a lock (a panic in the middle of a write): wait
        // a little for each, never forever.
        let Some(_file) = try_lock_for_a_while(&self.shared.file) else {
            return;
        };
        let Some(mut inner) = try_lock_for_a_while(&self.shared.inner) else {
            return;
        };
        push_error(&mut inner, kind::PANIC, &text);
        let bytes = self.render(&inner);
        drop(inner);
        let _ = self.replace_file(&bytes);
    }
}

fn try_lock_for_a_while<T>(mutex: &Mutex<T>) -> Option<MutexGuard<'_, T>> {
    for _ in 0..20 {
        match mutex.try_lock() {
            Ok(guard) => return Some(guard),
            Err(TryLockError::Poisoned(poisoned)) => return Some(poisoned.into_inner()),
            Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(10)),
        }
    }
    None
}

fn push_error(inner: &mut Inner, kind: &str, text: &str) {
    if inner.errors.len() == ERRORS_KEPT {
        inner.errors.pop_front();
    }
    inner.errors.push_back(ErrorEntry {
        at: rfc3339_utc(SystemTime::now()),
        kind: kind.to_owned(),
        text: text.chars().take(TEXT_MAX_CHARS).collect(),
    });
}

/// Replace `path` with `bytes` so that a reader sees the old file or the new one, never a part:
/// write a temporary file in the same folder, flush it, rename it over `path`.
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
    // On Windows a reader that holds the file open without delete sharing makes the rename
    // fail for as long as it reads: try a few times.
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

/// The heartbeat's own thread; dropping it stops the thread.
pub struct Ticker {
    stop: Option<mpsc::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Ticker {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// `time` as RFC 3339 in UTC, to the second: `2026-12-11T10:00:00Z`.
pub fn rfc3339_utc(time: SystemTime) -> String {
    let seconds = time.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let days = i64::try_from(seconds / 86_400).unwrap_or(0);
    let of_day = seconds % 86_400;
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        of_day / 3600,
        of_day % 3600 / 60,
        of_day % 60
    )
}

/// Days since 1970-01-01 → (year, month, day), proleptic Gregorian (H. Hinnant's algorithm).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (
        year,
        u32::try_from(month).unwrap_or(1),
        u32::try_from(day).unwrap_or(1),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_time_is_rfc3339_utc_to_the_second() {
        assert_eq!(rfc3339_utc(UNIX_EPOCH), "1970-01-01T00:00:00Z");
        let t = UNIX_EPOCH + Duration::from_secs(1_797_595_200); // 2026-12-18T12:00:00Z
        assert_eq!(rfc3339_utc(t), "2026-12-18T12:00:00Z");
        let leap = UNIX_EPOCH + Duration::from_secs(951_782_400); // 2000-02-29
        assert_eq!(rfc3339_utc(leap), "2000-02-29T00:00:00Z");
    }

    #[test]
    fn only_plain_codes_name_a_counter() {
        assert_eq!(
            code_part("TAX_GROUP_NOT_ALLOWED"),
            Some("TAX_GROUP_NOT_ALLOWED")
        );
        assert_eq!(code_part("HTTP_500"), Some("HTTP_500"));
        let long = "A".repeat(CODE_MAX_CHARS + 1);
        for bad in ["", "lower", "Касир", "A B", "A.B", long.as_str()] {
            assert_eq!(code_part(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_gateway_message_loses_known_values_and_long_numbers_but_keeps_amounts() {
        let known = [
            "Петренко".to_owned(),
            "Петренко Тест".to_owned(),
            "ab".to_owned(),
        ];
        let cleaned = clean_gateway_message(
            "cashier Петренко Тест (3123456789) at 4000000001: total 125.50 != 12550; ab",
            &known,
        );
        assert_eq!(
            cleaned,
            "cashier *** (##########) at ##########: total 125.50 != 12550; ab"
        );
    }
}
