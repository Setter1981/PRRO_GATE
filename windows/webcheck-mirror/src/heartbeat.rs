//! The mirror's heartbeat: a small JSON file in a companions folder that says this process is
//! alive, what it has done and what went wrong. The gateway's telemetry reads it.
//!
//! The contract — folder, name, shape, atomicity, staleness — is
//! `docs/operations/companion-heartbeat.md`. In short: `webcheck-mirror.heartbeat.json`,
//! rewritten WHOLE (a temporary file in the same folder, then a rename over the old one) every
//! [`EVERY`] by a thread of its own, at once after an error, and a last time on a clean stop
//! with `stopped: 1`. A killed mirror simply stops updating it.
//!
//! A heartbeat that cannot be written never stops the mirror: the failure is counted
//! (`heartbeat_writes_failed`) and the next write tries again.
//!
//! The counters survive a restart when they are kept in the state folder
//! ([`Heartbeat::keep_counters_in`], [`COUNTERS_FILE`]): loaded at start, written WHOLE (a
//! temporary file, then a rename) with every heartbeat and BEFORE it — a heartbeat never shows
//! more than the file holds — so they count since the installation, not since this start; the
//! heartbeat then says `"counters_since": "install"`. A missing or unreadable file is a start
//! from zero, and what was found is said in the log. The current values (`spool_lines_pending`,
//! `stopped`) are not carried over.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex, MutexGuard, OnceLock, PoisonError, TryLockError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// Version of the file's shape.
pub const SCHEMA_VERSION: u32 = 1;
/// The component's name: in the file, and in the file's name.
pub const COMPONENT: &str = "webcheck-mirror";
/// The name of the program's other work, `answer` (`answer_service`): a component of its own,
/// with counters of its own.
pub const ANSWER_COMPONENT: &str = "webcheck-answer";
/// How many errors the file keeps (the newest).
pub const ERRORS_KEPT: usize = 20;
/// An error's text is cut to this many characters.
pub const TEXT_MAX_CHARS: usize = 500;
/// How many private words ([`Heartbeat::keep_out`]) are remembered.
pub const PRIVATE_KEPT: usize = 2000;
/// How often the file is rewritten while the mirror runs — half the contract's 60 s, so one
/// late write is not yet a missed one.
pub const EVERY: Duration = Duration::from_secs(30);
/// The file in the state folder the counters are kept in across restarts.
pub const COUNTERS_FILE: &str = "webcheck-mirror.counters.json";
/// The heartbeat's `counters_since` when the counters are kept: since the installation.
pub const COUNTERS_SINCE_INSTALL: &str = "install";

/// What the counters file held at start ([`Heartbeat::keep_counters_in`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CountersFrom {
    /// Read: the counters go on from it (how many counters it held).
    Kept(usize),
    /// None yet (the first start since the installation): from zero.
    NoFile,
    /// It could not be read, or it is damaged (why): from zero.
    Unreadable(String),
}

impl CountersFrom {
    /// The words for the log.
    pub fn words(&self, path: &Path) -> String {
        match self {
            Self::Kept(n) => format!(
                "counters since installation: {n} kept in {}",
                path.display()
            ),
            Self::NoFile => format!(
                "counters since installation: no {} yet, they start from zero",
                path.display()
            ),
            Self::Unreadable(why) => format!(
                "counters since installation: {} could not be read ({why}), they start from zero",
                path.display()
            ),
        }
    }
}

/// The counters file beside the state file `state` (`--state`): in the state folder.
pub fn counters_path(state: &Path) -> PathBuf {
    state.with_file_name(COUNTERS_FILE)
}

/// The counters file as written.
#[derive(Serialize, Deserialize)]
struct CountersDocument {
    schema_version: u32,
    component: String,
    updated_at: String,
    counters: BTreeMap<String, u64>,
}

/// Where the counters are kept, and its temporary file.
struct CountersFile {
    path: PathBuf,
    temporary: PathBuf,
}

/// The error kinds this component writes — a fixed set; the README lists them with meanings.
pub mod kind {
    /// The gateway did not answer a command after every retry, or kept saying "come back" for
    /// `run::BUSY_WAIT_CAP` (the run stopped there).
    pub const GATEWAY_UNREACHABLE: &str = "gateway_unreachable";
    /// The gateway answered HTTP 5xx (journalled as a divergence; the run goes on).
    pub const GATEWAY_5XX: &str = "gateway_5xx";
    /// A complete spool line that is not a valid spool line (skipped, counted).
    pub const SPOOL_UNREADABLE_LINE: &str = "spool_unreadable_line";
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
    /// WebCheck accepted a call the translator could not read (a translator gap, see
    /// [`super::TRANSLATION_GAP_CODES`]); the call is journalled `not_mirrored`.
    pub const TRANSLATION_GAP: &str = "translation_gap";
    /// The mirror panicked; the text says where.
    pub const PANIC: &str = "panic";
    /// A call WebCheck accepted that the gateway refused (journalled `diverged`): the call and
    /// its key, what WebCheck answered, and the gateway's refused step — HTTP status, error code,
    /// document state, and its message with `--heartbeat-detail full` only.
    pub const DIVERGED: &str = "diverged";
    /// A shift the mirror compared by itself differs from WebCheck's Z. The text: its times and
    /// the differing lines — by name (`--heartbeat-detail names`), or with both sides' values and
    /// the difference and where WebCheck's figures came from (`full`). None with `off`.
    pub const Z_DIFFERS: &str = "z_differs";
    /// A closed shift the mirror could not compare for a reason in the data (WebCheck's Z
    /// cannot be read, the gateway has no XML of its Z, …); the text says why. None with `off`.
    pub const Z_NOT_COMPARED: &str = "z_not_compared";
    /// The mirror could not compare a closed shift by itself (the gateway did not answer the Z
    /// query, the recording or a file could not be read or written); it is tried again later
    /// and the mirroring goes on. The text names what failed, never a value.
    pub const RECONCILE_FAILED: &str = "reconcile_failed";

    /// Every kind above.
    pub const ALL: [&str; 14] = [
        GATEWAY_UNREACHABLE,
        GATEWAY_5XX,
        SPOOL_UNREADABLE_LINE,
        SPOOL_NEWER_FORMAT,
        SPOOL_READ_FAILED,
        STATE_READ_FAILED,
        STATE_WRITE_FAILED,
        JOURNAL_WRITE_FAILED,
        TRANSLATION_GAP,
        PANIC,
        DIVERGED,
        Z_DIFFERS,
        Z_NOT_COMPARED,
        RECONCILE_FAILED,
    ];
}

/// `not_mirrored` codes that mean "the call does not look like what WebCheck accepts" — for a
/// call WebCheck DID accept, the translator has a gap (README, "What is not translated").
/// Through the server variant every one of them is reported as `SERVER_FORMAT_UNKNOWN`.
pub const TRANSLATION_GAP_CODES: [&str; 12] = [
    "BAD_NUMBER",
    "BAD_LINE",
    "BAD_PAYMENT",
    "TAX_GROUP_UNKNOWN",
    "OPERATION_TYPE_UNKNOWN",
    "XML_NOT_WELL_FORMED",
    "UNEXPECTED_ROOT",
    "MISSING_FN",
    "MISSING_OPERATOR",
    "NO_ARGUMENT",
    "NO_AMOUNT",
    "SERVER_FORMAT_UNKNOWN",
];

/// The counters this component writes. Every counter counts since `started_at`, except
/// `spool_lines_pending` and `stopped`, which are current values.
pub mod counter {
    /// Journal results, as in the journal (see the README).
    pub const MATCH: &str = "match";
    pub const DIVERGED: &str = "diverged";
    pub const REHEARSED: &str = "rehearsed";
    pub const NOT_MIRRORED: &str = "not_mirrored";
    /// `not_mirrored.<CODE>`: the same, by the translator's code.
    pub const NOT_MIRRORED_BY_CODE: &str = "not_mirrored.";
    /// `diverged.<CODE>`: `diverged` by the gateway's error code of the refused step;
    /// `diverged.no_code` — it gave none.
    pub const DIVERGED_BY_CODE: &str = "diverged.";
    /// `diverged_verb.<Verb>`: `diverged` by the WebCheck call (`FiscalReceipt`, `ReportZ`, …;
    /// through the add-in too).
    pub const DIVERGED_BY_VERB: &str = "diverged_verb.";
    /// How many distinct names one family by code (`not_mirrored.`, `diverged.`) holds; a further
    /// code — or one that is not a safe name — is counted as `<family>other`. With the fixed
    /// counters (at most 23), two code families (10 + `other` + `no_code` each) and the verbs
    /// (8 + `other`), a heartbeat has at most 56 counters: the gateway forwards the first 64.
    pub const BY_CODE_KEPT: usize = 10;
    /// The same for `diverged_verb.` (WebCheck has six fiscal calls).
    pub const BY_VERB_KEPT: usize = 8;
    /// The bucket past the cap, and for a name that is not safe.
    pub const OTHER: &str = "other";
    /// A refusal without an error code.
    pub const NO_CODE: &str = "no_code";
    /// Recorded calls that make no fiscal document.
    pub const IGNORED: &str = "ignored";
    /// Recorded calls 1C made through WebCheck's SERVER variant (its COM class or its add-in),
    /// whatever became of them. Absent until the first: the register does not use that entrance.
    pub const SERVER_CALLS: &str = "server_calls";
    /// Of those, the `not_mirrored` ones. A counter of its own because `not_mirrored.<CODE>`
    /// keeps the first [`BY_CODE_KEPT`] codes for good, and a new one may come too late.
    pub const SERVER_NOT_MIRRORED: &str = "server_not_mirrored";
    /// Complete spool lines that are not valid spool lines.
    pub const UNREADABLE_LINES: &str = "unreadable_lines";
    /// Every POST to the gateway, repeats included.
    pub const COMMANDS_POSTED: &str = "commands_posted";
    /// POSTs that repeated an unanswered or still-in-progress command (same command, same key).
    pub const RETRIES: &str = "retries";
    /// Answers with HTTP status 500..=599.
    pub const GATEWAY_5XX: &str = "gateway_5xx";
    /// Times the gateway said "come back" (HTTP 503 `GATEWAY_UPDATING` / `GATEWAY_STARTING`: it
    /// installs a new version of itself, or is starting) and the mirror waited to send the same
    /// command again. Such an answer is not an answer: not a divergence, not a `gateway_5xx`.
    pub const GATEWAY_BUSY_WAITS: &str = "gateway_busy_waits";
    /// Complete spool lines not dealt with yet: how far the mirror is behind the tee.
    pub const SPOOL_LINES_PENDING: &str = "spool_lines_pending";
    pub const STATE_WRITES_FAILED: &str = "state_writes_failed";
    pub const JOURNAL_WRITES_FAILED: &str = "journal_writes_failed";
    pub const HEARTBEAT_WRITES_FAILED: &str = "heartbeat_writes_failed";
    /// Writes of the counters file ([`super::COUNTERS_FILE`]) that failed (each tried again with
    /// the next heartbeat).
    pub const COUNTERS_WRITES_FAILED: &str = "counters_writes_failed";
    /// Passes over the spool folder (one a second with `--follow`).
    pub const PASSES: &str = "passes";
    /// Closed shifts the mirror compared by itself (`auto_reconcile`), by verdict — each shift
    /// once, in the process that compared it (a shift compared before a restart is not again).
    /// Present, at 0, from the start whenever the mirror reconciles.
    pub const SHIFTS_EQUAL: &str = "shifts_equal";
    pub const SHIFTS_DIFFER: &str = "shifts_differ";
    pub const SHIFTS_NOT_COMPARED: &str = "shifts_not_compared";
    /// Attempts to compare a closed shift that could not be carried out (each tried again).
    pub const RECONCILE_FAILED: &str = "reconcile_failed";
    /// 0 while running; 1 in the last heartbeat of a mirror that stopped on its own.
    pub const STOPPED: &str = "stopped";
}

/// How much of a discrepancy the heartbeat — which leaves the PC — carries
/// (`--heartbeat-detail`). In every mode it carries NO tax number, cashier id or name, goods,
/// receipt number or key material.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Detail {
    /// What it takes to analyse a discrepancy: a differing shift's lines with both sides'
    /// sums, the gateway's message on a diverged call. FOR THE TEST PERIOD — it sends sums of a
    /// shift's totals off the PC.
    Full,
    /// A shift's verdict and the names of its differing lines, a diverged call's codes — no
    /// sums, no message text.
    Names,
    /// Shifts: the counters only. A diverged call: its codes, no message text.
    Off,
}

/// The detail when `--heartbeat-detail` is not given — the one place to change it.
pub const DEFAULT_DETAIL: Detail = Detail::Full;

impl Detail {
    /// `full`, `names` or `off`.
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "full" => Some(Self::Full),
            "names" => Some(Self::Names),
            "off" => Some(Self::Off),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Names => "names",
            Self::Off => "off",
        }
    }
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
    /// Windows: the version `ver` prints (`10.0.22631.4602`); Linux: the kernel release.
    pub os_version: Option<String>,
    /// `x86_64`, `x86`, `aarch64`, … (Rust's `std::env::consts::ARCH`).
    pub arch: &'static str,
    /// The target triple the program was built for ([`crate::build_info::TARGET`]).
    pub target: &'static str,
}

impl Host {
    /// Gathered once, at start. Nothing here can fail the mirror: what cannot be found is `None`.
    pub fn gather() -> Self {
        Self {
            os_family: std::env::consts::OS,
            os_version: os_version(),
            arch: std::env::consts::ARCH,
            target: crate::build_info::TARGET,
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
    // No API for it without `unsafe` (forbidden in this crate); `ver` prints
    // "Microsoft Windows [Version 10.0.22631.4602]". Once, at start; no window.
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

struct Inner {
    counters: BTreeMap<String, u64>,
    errors: VecDeque<ErrorEntry>,
}

struct Shared {
    component: &'static str,
    path: PathBuf,
    temporary: PathBuf,
    pid: u32,
    started_at: String,
    host: Host,
    detail: Detail,
    /// Names, cashiers, registers and goods the mirror has read (at most [`PRIVATE_KEPT`]):
    /// taken out of the gateway's messages before they go into a text. Never held together
    /// with another lock.
    private: Mutex<BTreeSet<String>>,
    /// Counters and errors.
    inner: Mutex<Inner>,
    /// Held while the file is written, so two writers never share the temporary file. Always
    /// taken BEFORE `inner`, never while holding it.
    file: Mutex<()>,
    /// Where the counters are kept across restarts, once [`Heartbeat::keep_counters_in`] is
    /// called; written under `file` too.
    counters_file: OnceLock<CountersFile>,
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
    /// `install` when the counters are kept across restarts; absent — since `started_at`.
    #[serde(skip_serializing_if = "Option::is_none")]
    counters_since: Option<&'static str>,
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
    /// A heartbeat in `dir` (created if missing), of [`DEFAULT_DETAIL`]. Nothing is written yet
    /// — see [`Self::write`].
    pub fn new(dir: &Path) -> std::io::Result<Self> {
        Self::with_detail(dir, DEFAULT_DETAIL)
    }

    /// As [`Self::new`], carrying `detail` of a discrepancy.
    pub fn with_detail(dir: &Path, detail: Detail) -> std::io::Result<Self> {
        Self::of_component(COMPONENT, dir, detail)
    }

    /// As [`Self::with_detail`], of another component.
    pub fn of_component(
        component: &'static str,
        dir: &Path,
        detail: Detail,
    ) -> std::io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        let name = format!("{component}.heartbeat.json");
        let pid = std::process::id();
        let mut counters = BTreeMap::new();
        counters.insert(counter::STOPPED.to_owned(), 0);
        Ok(Self {
            shared: Arc::new(Shared {
                component,
                path: dir.join(&name),
                // Never matches `*.heartbeat.json`: a reader cannot mistake it for the file.
                temporary: dir.join(format!("{name}.{pid}.tmp")),
                pid,
                started_at: rfc3339_utc(SystemTime::now()),
                host: Host::gather(),
                detail,
                private: Mutex::new(BTreeSet::new()),
                inner: Mutex::new(Inner {
                    counters,
                    errors: VecDeque::new(),
                }),
                file: Mutex::new(()),
                counters_file: OnceLock::new(),
            }),
        })
    }

    /// Keep the counters in `path` (a file in the state folder, [`COUNTERS_FILE`]) from now on:
    /// load what it holds — every counter but the current values `spool_lines_pending` and
    /// `stopped` — added to the counters so far, then write it with every heartbeat, before the
    /// heartbeat. A missing or unreadable file is a start from zero; the answer says which, for
    /// the log. Called once, before the first write.
    pub fn keep_counters_in(&self, path: &Path) -> CountersFrom {
        let from = match std::fs::read(path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => CountersFrom::NoFile,
            Err(e) => CountersFrom::Unreadable(e.to_string()),
            Ok(bytes) => match serde_json::from_slice::<CountersDocument>(&bytes) {
                Err(e) => CountersFrom::Unreadable(e.to_string()),
                Ok(kept) => {
                    let mut inner = self.inner();
                    let mut n = 0;
                    for (name, value) in kept.counters {
                        if name == counter::SPOOL_LINES_PENDING || name == counter::STOPPED {
                            continue;
                        }
                        let v = inner.counters.entry(name).or_default();
                        *v = v.saturating_add(value);
                        n += 1;
                    }
                    CountersFrom::Kept(n)
                }
            },
        };
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| COUNTERS_FILE.to_owned());
        let _ = self.shared.counters_file.set(CountersFile {
            path: path.to_path_buf(),
            temporary: path.with_file_name(format!("{name}.{}.tmp", self.shared.pid)),
        });
        from
    }

    /// The counters file's bytes, when the counters are kept.
    fn counters_bytes(&self, inner: &Inner) -> Option<Vec<u8>> {
        self.shared.counters_file.get()?;
        let document = CountersDocument {
            schema_version: SCHEMA_VERSION,
            component: self.shared.component.to_owned(),
            updated_at: rfc3339_utc(SystemTime::now()),
            counters: inner.counters.clone(),
        };
        Some(serde_json::to_vec(&document).expect("plain strings and numbers"))
    }

    /// Write the counters file (when kept); whether it failed.
    fn write_counters(&self, bytes: Option<Vec<u8>>) -> bool {
        match (self.shared.counters_file.get(), bytes) {
            (Some(file), Some(bytes)) => {
                replace_atomically(&file.path, &file.temporary, &bytes).is_err()
            }
            _ => false,
        }
    }

    /// The heartbeat file.
    pub fn path(&self) -> &Path {
        &self.shared.path
    }

    /// How much of a discrepancy it carries.
    pub fn detail(&self) -> Detail {
        self.shared.detail
    }

    /// Remember `words` (a name, a cashier, a register, goods the mirror read) so that no
    /// message of the gateway's carries them into a text; ones shorter than three characters are
    /// not kept, nor any past [`PRIVATE_KEPT`].
    pub fn keep_out(&self, words: impl IntoIterator<Item = String>) {
        let mut private = self
            .shared
            .private
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        for word in words {
            let word = word.trim();
            if word.chars().count() >= 3 && private.len() < PRIVATE_KEPT {
                private.insert(word.to_owned());
            }
        }
    }

    /// What [`Self::keep_out`] remembered.
    pub fn kept_out(&self) -> Vec<String> {
        self.shared
            .private
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .cloned()
            .collect()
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

    /// Add 1 to `<family><name>`, a counter by reason: once `kept` distinct names (other than
    /// [`counter::OTHER`] and [`counter::NO_CODE`]) are held under `family`, a new name is
    /// counted as `<family>other` — the gateway forwards 64 counters.
    pub fn count_by(&self, family: &str, name: &str, kept: usize) {
        let mut inner = self.inner();
        let wanted = format!("{family}{name}");
        let fallback = |key: &str| {
            key.strip_prefix(family)
                .is_some_and(|rest| rest == counter::OTHER || rest == counter::NO_CODE)
        };
        let held = inner
            .counters
            .keys()
            .filter(|key| key.starts_with(family) && !fallback(key))
            .count();
        let key = if inner.counters.contains_key(&wanted) || fallback(&wanted) || held < kept {
            wanted
        } else {
            format!("{family}{}", counter::OTHER)
        };
        let value = inner.counters.entry(key).or_default();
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

    /// Rewrite the file now — the counters file first, when they are kept. A failure is counted
    /// (`heartbeat_writes_failed`, `counters_writes_failed`) and the heartbeat's is returned;
    /// the caller is free to ignore it.
    pub fn write(&self) -> std::io::Result<()> {
        let _file = self
            .shared
            .file
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (counters, bytes) = {
            let inner = self.inner();
            (self.counters_bytes(&inner), self.render(&inner))
        };
        if self.write_counters(counters) {
            self.add(counter::COUNTERS_WRITES_FAILED, 1);
        }
        self.replace_file(&bytes)
    }

    fn render(&self, inner: &Inner) -> Vec<u8> {
        let document = Document {
            schema_version: SCHEMA_VERSION,
            component: self.shared.component,
            version: crate::build_info::VERSION,
            pid: self.shared.pid,
            started_at: &self.shared.started_at,
            updated_at: rfc3339_utc(SystemTime::now()),
            counters_since: self
                .shared
                .counters_file
                .get()
                .map(|_| COUNTERS_SINCE_INSTALL),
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
        // The counters as far as they got, kept first (the process may end with this panic).
        if self.write_counters(self.counters_bytes(&inner)) {
            let failed = inner
                .counters
                .entry(counter::COUNTERS_WRITES_FAILED.to_owned())
                .or_default();
            *failed = failed.saturating_add(1);
        }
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
