//! `prro-webcheck-mirror answer`: the service the add-in class asks instead of WebCheck
//! (`windows/webcheck-tee`, `AddInMode` = `answer`). One call of 1C is one
//! `POST /v1/addin/call`; the reply itself is built by [`crate::answer`].
//!
//! What this half is for is a document whose outcome is not known. The principle: **the service
//! never makes a document the cashier did not ask for at that moment.** The gateway has no
//! question "what became of key K"; asking is sending the command again, and one that had never
//! reached it is issued then. Hence:
//!
//! * **Remembered before it is sent.** The command, whole and with its key, is in the state file
//!   before the gateway sees it, and is kept until its outcome is known or a person drops it.
//! * **Held by the gateway** ([`Pending::held`]): it has the document, so asking makes nothing.
//!   Every later call for the register asks with the same command and key first, and no new
//!   document is made while it is in progress.
//! * **Arrival unknown** (any other): sent again only when the cashier repeats the same document
//!   within the repeat window — either way it is one receipt — or on a person's word
//!   (`answer-pending resend`). Another document leaves it behind as an orphan and goes on.
//! * **An issued document 1C was not told of is not lost.** It answers the same document asked
//!   again within the repeat window; else it becomes an orphan: kept, listed, journalled.
//!
//! With `--print-url` an issued document is also handed to the print service
//! ([`crate::printing`]). Nothing that becomes of the paper changes the answer to 1C: a failure
//! is journalled and listed, no more.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{sync_channel, SyncSender};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::answer::{
    self, error, number, plan, redacted, register_set, same_document, text_of, wants_paper, Asked,
    Document, Fault, GatewayAnswer, Reply, Seen, SessionView, Status, METHODS,
    PREVIOUS_IN_PROGRESS, UNKNOWN_OUTCOME,
};
use crate::heartbeat::{self, kind, rfc3339_utc, Heartbeat, ANSWER_COMPONENT};
use crate::printing::{self, Paper, Printer};
use crate::run::{awaits_a_person, busy_wait, is_gateway_busy};
use crate::service::{refused as service_refused, StopSignal, EXIT_NOT_STARTED, EXIT_REFUSED};
use crate::translate::{Config, ADD_IN_CALL};

/// Where the add-in class looks for the service unless it is told another address.
pub const DEFAULT_LISTEN: &str = "127.0.0.1:18090";
/// `--answer-budget-seconds`: how long one call may keep 1C waiting, everything in it together.
pub const DEFAULT_BUDGET_SECS: u64 = 120;
/// The shortest and the longest budget. The add-in class gives a call up after
/// `AnswerClient.TimeoutMilliseconds` (330 s), and must not before the service has answered.
pub const MIN_BUDGET_SECS: u64 = 10;
pub const MAX_BUDGET_SECS: u64 = 300;
/// `--repeat-window-seconds`: how long after an outcome became unknown the same document asked
/// again is the cashier repeating it, and not a new sale.
pub const DEFAULT_REPEAT_WINDOW_SECS: u64 = 600;
pub const MAX_REPEAT_WINDOW_SECS: u64 = 3600;

/// The verb an orphan document is journalled under (no call of 1C's).
pub const ORPHAN_VERB: &str = "Answer.Orphan";
/// The verb of what a person did with `answer-pending`.
pub const PENDING_VERB: &str = "Answer.Pending";
/// The verb a document that did not get to the printer is journalled under.
pub const NOT_PRINTED_VERB: &str = "Answer.NotPrinted";

/// Version of the state file and of the call's JSON.
const VERSION: u32 = 1;
/// Add-in objects remembered; the one unused the longest goes first.
const SESSIONS_KEPT: usize = 500;
/// Orphans remembered in the state file (each is in the journal too).
const ORPHANS_KEPT: usize = 1000;
/// Documents not printed remembered for a register (each is in the journal too).
const NOT_PRINTED_KEPT: usize = 100;

/// The add-in service's settings, checked.
#[derive(Debug, Clone)]
pub struct Settings {
    /// Checked by [`loopback`].
    pub listen: SocketAddr,
    pub gateway: String,
    /// The gateway's register → its own address (`--gateway-map`).
    pub gateway_by_register: BTreeMap<String, String>,
    pub config: Config,
    pub state: PathBuf,
    /// The folder of the journal's daily files.
    pub journal_dir: PathBuf,
    pub timing: Timing,
    pub repeat_window: Duration,
    pub printing: printing::Settings,
    /// `--heartbeat-dir`: the companions folder its heartbeat is kept in.
    pub heartbeat_dir: Option<PathBuf>,
}

/// How long things are waited for: one budget, and what is taken out of it. Every wait and every
/// request of a call ends at the call's own deadline; the others only divide the time before it.
#[derive(Debug, Clone, Copy)]
pub struct Timing {
    /// The whole call.
    pub budget: Duration,
    /// Kept for what follows an issued document: the status and the paper.
    pub tail: Duration,
    /// Another call's document on the same register.
    pub lock: Duration,
    /// The one question about an earlier document (and never more than half of what is left).
    pub ask: Duration,
    /// A status, a width or a print block.
    pub read: Duration,
    /// Between two questions about a document in progress.
    pub poll: Duration,
    /// With less than this left a document is not asked about once more: an answer cut off
    /// would tell less than the one before it.
    pub least: Duration,
}

impl Timing {
    pub fn of(budget: Duration) -> Self {
        Self {
            budget,
            tail: Duration::from_secs(15).min(budget / 4),
            lock: Duration::from_secs(10).min(budget / 4),
            ask: Duration::from_secs(30),
            read: Duration::from_secs(10),
            poll: Duration::from_secs(1),
            least: Duration::from_secs(5).min(budget / 10),
        }
    }

    /// When the questions about a document end in a call that ends at `until`.
    fn questions_until(&self, until: Instant) -> Instant {
        until.checked_sub(self.tail).unwrap_or(until)
    }
}

impl Default for Timing {
    fn default() -> Self {
        Self::of(Duration::from_secs(DEFAULT_BUDGET_SECS))
    }
}

fn left(until: Instant) -> Duration {
    until.saturating_duration_since(Instant::now())
}

/// `--listen`: an address of this PC's loopback, as numbers. Anything else is refused: whoever
/// reaches this service can issue fiscal documents.
pub fn loopback(listen: &str) -> Result<SocketAddr, String> {
    let address: SocketAddr = listen
        .parse()
        .map_err(|_| format!("--listen {listen}: expected 127.0.0.1:PORT"))?;
    if address.ip().is_loopback() {
        Ok(address)
    } else {
        Err(format!(
            "--listen {listen}: only this PC's loopback (127.0.0.1:PORT) is allowed"
        ))
    }
}

// ── the state file ──────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct SessionEntry {
    register: String,
    last_call_at: String,
    /// The Windows session of the 1C process, when the add-in class tells it: on a terminal
    /// server many of them work on one PC.
    #[serde(default)]
    ts_session: Option<u32>,
}

/// A document sent to the gateway whose outcome 1C has not been told.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Pending {
    key: String,
    /// The register as 1C names it.
    register: String,
    /// The gateway's command type.
    kind: String,
    /// When it was sent; `sent` is the same, in seconds since 1970.
    at: String,
    #[serde(default)]
    sent: u64,
    /// The gateway's command, whole: asking about it is sending it again.
    command: Value,
    /// Held by the gateway: asking again makes nothing ([`Engine::settle`] says when that is
    /// known). `false`: whether it ever arrived is not known.
    #[serde(default)]
    held: bool,
    /// When its outcome became unknown (seconds since 1970): the repeat window's beginning. The
    /// sending, until a call has ended without the outcome.
    #[serde(default)]
    unknown_since: u64,
    /// The gateway has said it was issued, 1C has not heard of it yet.
    #[serde(default)]
    issued: Option<Document>,
    /// 1C wants it on paper ([`wants_paper`]); and the Windows session it is wanted in.
    #[serde(default)]
    paper: bool,
    #[serde(default)]
    ts_session: Option<u32>,
}

/// An issued document that did not get to the printer. Kept until something of its register
/// is printed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct NotPrinted {
    register: String,
    document_id: String,
    code: String,
    at: String,
}

const ISSUED: &str = "issued";
const UNKNOWN: &str = "unknown";

/// A document the cash program does not know of.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Orphan {
    key: String,
    register: String,
    kind: String,
    /// When it was sent, and when it was found.
    at: String,
    #[serde(default)]
    sent: u64,
    found_at: String,
    /// [`ISSUED`] or [`UNKNOWN`] (it needs a person's look).
    outcome: String,
    #[serde(default)]
    fiscal_id: String,
    /// What `resend` needs, while the outcome is unknown: the command, and where its paper goes.
    #[serde(default)]
    command: Option<Value>,
    #[serde(default)]
    paper: bool,
    #[serde(default)]
    ts_session: Option<u32>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct State {
    v: u32,
    #[serde(default)]
    sessions: BTreeMap<String, SessionEntry>,
    /// 1C's register → the gateway's cashier of its open shift.
    #[serde(default)]
    cashier_by_register: BTreeMap<String, String>,
    /// 1C's register → its document without a known outcome; one at most.
    #[serde(default)]
    pending: BTreeMap<String, Pending>,
    #[serde(default)]
    orphans: Vec<Orphan>,
    /// 1C's register → its documents that did not get to the printer, the oldest first.
    #[serde(default)]
    not_printed: BTreeMap<String, Vec<NotPrinted>>,
}

impl State {
    fn load(path: &Path) -> Result<Self, String> {
        let shown = path.display();
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self {
                    v: VERSION,
                    ..Self::default()
                })
            }
            Err(e) => return Err(format!("{shown}: {e}")),
        };
        // Never started over by itself: it may hold a document whose outcome is not known.
        let state: Self = serde_json::from_str(&text).map_err(|e| {
            format!("{shown}: the state file is damaged (line {}, column {}); it may name documents without a known outcome - look at it before removing it", e.line(), e.column())
        })?;
        if state.v == VERSION {
            Ok(state)
        } else {
            Err(format!(
                "{shown}: state file version {} is not supported",
                state.v
            ))
        }
    }

    /// Written beside and renamed over: a reader sees the old file or the new one. It holds
    /// receipts: only this account reads it where a file says so itself; on Windows its folder
    /// does (README).
    fn save(&self, path: &Path) -> std::io::Result<()> {
        let mut temporary = path.as_os_str().to_owned();
        temporary.push(".tmp");
        let temporary = PathBuf::from(temporary);
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&temporary)?;
        file.write_all(&serde_json::to_vec(self)?)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temporary, path)
    }

    fn add_orphan(&mut self, entry: &Pending, outcome: &str, fiscal_id: &str) -> Orphan {
        let orphan = Orphan {
            key: entry.key.clone(),
            register: entry.register.clone(),
            kind: entry.kind.clone(),
            at: entry.at.clone(),
            sent: entry.sent,
            found_at: now(),
            outcome: outcome.to_owned(),
            fiscal_id: fiscal_id.to_owned(),
            command: (outcome == UNKNOWN).then(|| entry.command.clone()),
            paper: entry.paper,
            ts_session: entry.ts_session,
        };
        if outcome == UNKNOWN {
            self.may_have_opened(entry);
        }
        self.orphans.push(orphan.clone());
        if self.orphans.len() > ORPHANS_KEPT {
            self.orphans.remove(0);
        }
        orphan
    }

    /// A shift opening left behind without an outcome: the shift may be open. Without its
    /// cashier every later receipt would be refused here; with him the gateway says whether it is.
    fn may_have_opened(&mut self, entry: &Pending) {
        if let ("SHIFT_OPEN", Some(cashier)) =
            (entry.kind.as_str(), entry.command["cashier_id"].as_str())
        {
            self.cashier_by_register
                .entry(entry.register.clone())
                .or_insert_with(|| cashier.to_owned());
        }
    }

    /// The register of the pending document or the orphan with this key.
    fn register_of_key(&self, key: &str) -> Option<String> {
        let pending = self.pending.values().find(|p| p.key == key);
        let orphan = self.orphans.iter().find(|o| o.key == key);
        pending
            .map(|p| p.register.clone())
            .or_else(|| orphan.map(|o| o.register.clone()))
    }

    /// Take the pending document or the orphan with this key out.
    fn drop_key(&mut self, key: &str) {
        self.pending.retain(|_, p| p.key != key);
        self.orphans.retain(|o| o.key != key);
    }

    /// The documents without a known outcome and those 1C does not know of, as they are shown:
    /// no receipt, no cashier.
    fn shown(&self) -> (Vec<Value>, Vec<Value>) {
        let age = |sent: u64| (sent > 0).then(|| unix_now().saturating_sub(sent));
        let pending = self
            .pending
            .values()
            .map(|p| {
                let issued = p.issued.as_ref();
                json!({
                    "key": p.key, "register": p.register, "kind": p.kind, "at": p.at,
                    "age_seconds": age(p.sent),
                    "outcome": if issued.is_some() { ISSUED } else { UNKNOWN },
                    "held": p.held,
                    "fiscal_id": issued.map(|d| &d.fiscal_id),
                })
            })
            .collect();
        let orphans = self
            .orphans
            .iter()
            .map(|o| {
                json!({
                    "key": o.key, "register": o.register, "kind": o.kind, "at": o.at,
                    "age_seconds": age(o.sent),
                    "found_at": o.found_at, "outcome": o.outcome, "fiscal_id": o.fiscal_id,
                })
            })
            .collect();
        (pending, orphans)
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

/// Where the service's lines go: the console, or a Windows service's log.
pub type Say = Arc<dyn Fn(&str) + Send + Sync>;

/// A line for whoever watches the console, printed by a thread of its own: a console may stand
/// still (somebody selects text in its window), and 1C is not to wait for it. Lines that cannot
/// be printed, or that wait behind a thousand others, are lost.
pub fn say_on_the_console(line: &str) {
    static PRINTER: OnceLock<SyncSender<String>> = OnceLock::new();
    let printer = PRINTER.get_or_init(|| {
        let (printer, lines) = sync_channel::<String>(1000);
        let _ = std::thread::Builder::new().spawn(move || {
            for line in lines {
                let _ = writeln!(std::io::stdout(), "{line}");
            }
        });
        printer
    });
    let _ = printer.try_send(line.to_owned());
}

fn now() -> String {
    rfc3339_utc(SystemTime::now())
}

// ── the gateway ─────────────────────────────────────────────────────────────

/// What became of one POST.
enum Posted {
    Answer(crate::run::Reply),
    /// The connection could not be made: nothing was sent.
    NotSent,
    /// Sent, perhaps whole; no answer that can be read.
    Lost,
}

struct Link {
    base: String,
    by_register: BTreeMap<String, String>,
    agent: ureq::Agent,
}

impl Link {
    fn new(settings: &Settings) -> Self {
        Self {
            base: settings.gateway.trim_end_matches('/').to_owned(),
            by_register: settings
                .gateway_by_register
                .iter()
                .map(|(register, base)| (register.clone(), base.trim_end_matches('/').to_owned()))
                .collect(),
            // No connection is kept: a kept one that has died in the meantime would make
            // "nothing was sent" indistinguishable from "the answer was lost".
            agent: ureq::AgentBuilder::new()
                .timeout_connect(Duration::from_secs(5))
                .max_idle_connections(0)
                .redirects(0)
                .build(),
        }
    }

    fn base_of(&self, gateway_register: &str) -> &str {
        self.by_register.get(gateway_register).unwrap_or(&self.base)
    }

    fn post(&self, command: &Value, timeout: Duration) -> Posted {
        let register = command["fiscal_number"].as_str().unwrap_or("");
        // `print=1` whether or not anything is printed: the check link and a Z's figures come
        // only with it.
        let url = format!("{}/v1/ingress/webcheck?print=1", self.base_of(register));
        let answered = self
            .agent
            .post(&url)
            .timeout(timeout)
            .set("Content-Type", "application/json")
            .send_string(&command.to_string());
        let response = match answered {
            Ok(response) | Err(ureq::Error::Status(_, response)) => response,
            Err(ureq::Error::Transport(failed)) => {
                use ureq::ErrorKind::{ConnectionFailed, Dns, InvalidUrl, UnknownScheme};
                return match failed.kind() {
                    ConnectionFailed | Dns | InvalidUrl | UnknownScheme => Posted::NotSent,
                    _ => Posted::Lost,
                };
            }
        };
        let status = response.status();
        let retry_after = response.header("Retry-After").map(str::to_owned);
        let body = response
            .into_string()
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok());
        match body {
            Some(body) => Posted::Answer(crate::run::Reply {
                status,
                body,
                retry_after,
            }),
            None => Posted::Lost,
        }
    }

    /// A read-only route, HTTP status and body. `Err`: no answer that can be read.
    fn get(&self, register: &str, path: &str, timeout: Duration) -> Result<(u16, Value), ()> {
        let url = format!("{}{path}", self.base_of(register));
        match self.agent.get(&url).timeout(timeout).call() {
            Ok(response) | Err(ureq::Error::Status(_, response)) => {
                let status = response.status();
                let text = response.into_string().map_err(|_| ())?;
                Ok((status, serde_json::from_str(&text).map_err(|_| ())?))
            }
            Err(ureq::Error::Transport(_)) => Err(()),
        }
    }
}

/// What became of a document.
enum Outcome {
    /// With its paper; `None` when it was found issued earlier (it was printed then, and the
    /// gateway gives it again by the document's id).
    Issued(Document, Option<Paper>),
    /// The gateway refused it, or never saw it.
    NotIssued(Fault),
    /// Still being worked on, or the answer was lost: it is asked about again.
    Unknown,
    /// The gateway answered, and its answer does not say whether the document was issued;
    /// asking again would bring the same. For a person to look at.
    Unclear(Fault),
}

/// Refusals the gateway makes before it looks the key up, by what may have changed since the
/// document was first sent (the drawer, the configuration), or that say its own records
/// disagree. To a document that may exist already they are no proof that it does not.
const NO_PROOF_ON_REPEAT: [&str; 4] = [
    "CASH_INSUFFICIENT",
    "IDEMPOTENCY_CONFLICT",
    "FN_FORBIDDEN",
    "INBOX_LEDGER_DRIFT",
];

// ── the heartbeat's counters ────────────────────────────────────────────────

/// What `answer`'s heartbeat counts, since `started_at` — but the last three, which are current
/// values. No register, no person and no sum is in it.
pub mod counter {
    pub const CALLS_ANSWERED: &str = "calls_answered";
    /// Of those, answered false.
    pub const CALLS_REFUSED: &str = "calls_refused";
    /// Documents issued, and 1C told.
    pub const DOCUMENTS_ISSUED: &str = "documents_issued";
    /// Times 1C was told that an outcome is not known.
    pub const OUTCOMES_UNKNOWN: &str = "outcomes_unknown";
    /// Documents that became orphans.
    pub const ORPHANED: &str = "orphaned";
    /// Documents that did not get to the printer.
    pub const PRINTS_FAILED: &str = "prints_failed";
    /// Documents without a known outcome now; orphans not looked at yet; documents listed as not
    /// printed.
    pub const DOCUMENTS_PENDING: &str = "documents_pending";
    pub const ORPHANS_KEPT: &str = "orphans_kept";
    pub const NOT_PRINTED_KEPT: &str = "not_printed_kept";
}

// ── the engine ──────────────────────────────────────────────────────────────

/// One call as the add-in class sends it.
#[derive(Debug, Clone, Deserialize)]
pub struct Call {
    pub v: u32,
    /// The add-in object (a GUID).
    pub session: String,
    #[serde(default)]
    pub pid: u32,
    /// The Windows session of the 1C process; `None`: not told.
    #[serde(default)]
    pub ts_session: Option<u32>,
    /// The call's number within the session.
    pub n: u64,
    pub method: u32,
    #[serde(default)]
    pub name: Option<String>,
    pub params: Vec<Value>,
}

impl Call {
    fn check(&self) -> Result<(), &'static str> {
        let id = &self.session;
        if self.v != VERSION {
            Err("unsupported version")
        } else if id.is_empty()
            || id.len() > 64
            || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            Err("bad session")
        } else if self.params.len() > 32
            || self.params.iter().any(|p| p.is_array() || p.is_object())
        {
            Err("bad params")
        } else {
            Ok(())
        }
    }
}

/// A call answered: the body, and the document the body tells of — should the body not arrive,
/// [`Engine::not_delivered`] takes it back.
pub struct Answered {
    pub body: Value,
    told: Option<Pending>,
}

/// What became of the register's earlier document before a new one. `Same…`: it is the very
/// document asked now, repeated.
enum Earlier {
    /// Nothing stands in the way.
    None,
    SameIssued(Document, Option<Paper>),
    /// It was not issued: this call makes it, if there is time left for that.
    SameNotIssued(Fault),
    /// The gateway cannot say.
    SameUnclear(Fault),
    /// Sent again, and again without an answer.
    SameUnknown,
    /// The gateway holds it, still in progress.
    StillHeld,
}

/// What a person asks for with `answer-pending`: `list`, `forget` or `resend`.
#[derive(Debug, Clone, Deserialize)]
pub struct Order {
    pub v: u32,
    pub action: String,
    #[serde(default)]
    pub key: String,
}

/// A document call dealt with.
struct Dealt {
    answer: GatewayAnswer,
    /// The issued document the answer tells of.
    told: Option<Pending>,
    paper: Option<Paper>,
}

impl Dealt {
    fn refused(fault: Fault) -> Self {
        Self {
            answer: GatewayAnswer::Refused(fault),
            told: None,
            paper: None,
        }
    }
}

pub struct Engine {
    config: Config,
    link: Link,
    /// `None`: nothing is printed.
    printer: Option<Printer>,
    timing: Timing,
    repeat_window: Duration,
    state_path: PathBuf,
    journal_dir: PathBuf,
    state: Mutex<State>,
    /// Add-in object → its last error. Not kept over a restart.
    errors: Mutex<BTreeMap<String, Fault>>,
    /// 1C's register → taken while a document of it is dealt with.
    registers: Mutex<BTreeMap<String, Arc<Mutex<()>>>>,
    journal: Mutex<()>,
    say: Say,
    heartbeat: Option<Heartbeat>,
}

/// A thread that panicked left no half-made change behind that would matter more than going on.
fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn try_locked(mutex: &Mutex<()>) -> Option<MutexGuard<'_, ()>> {
    match mutex.try_lock() {
        Ok(guard) => Some(guard),
        Err(std::sync::TryLockError::Poisoned(e)) => Some(e.into_inner()),
        Err(std::sync::TryLockError::WouldBlock) => None,
    }
}

impl Engine {
    /// Read the state file and check that it and the journal can be written: better refused at
    /// the start than on the first receipt.
    pub fn new(settings: &Settings) -> Result<Self, String> {
        let state = State::load(&settings.state)?;
        state
            .save(&settings.state)
            .map_err(|e| format!("{}: {e}", settings.state.display()))?;
        std::fs::create_dir_all(&settings.journal_dir)
            .map_err(|e| format!("{}: {e}", settings.journal_dir.display()))?;
        Ok(Self {
            config: settings.config.clone(),
            link: Link::new(settings),
            printer: Printer::new(&settings.printing),
            timing: settings.timing,
            repeat_window: settings.repeat_window,
            state_path: settings.state.clone(),
            journal_dir: settings.journal_dir.clone(),
            state: Mutex::new(state),
            errors: Mutex::default(),
            registers: Mutex::default(),
            journal: Mutex::default(),
            say: Arc::new(say_on_the_console),
            heartbeat: None,
        })
    }

    /// Its lines go to `say` instead of the console.
    #[must_use]
    pub fn saying(self, say: Say) -> Self {
        Self { say, ..self }
    }

    #[must_use]
    pub fn beating(self, heartbeat: Option<Heartbeat>) -> Self {
        let engine = Self { heartbeat, ..self };
        engine.beat_state(&locked(&engine.state));
        engine
    }

    fn say(&self, line: &str) {
        (self.say)(line);
    }

    fn count(&self, name: &str) {
        if let Some(heartbeat) = &self.heartbeat {
            heartbeat.add(name, 1);
        }
    }

    /// The counters that are current values.
    fn beat_state(&self, state: &State) {
        let Some(heartbeat) = &self.heartbeat else {
            return;
        };
        let not_printed = state.not_printed.values().map(Vec::len).sum();
        for (name, value) in [
            (counter::DOCUMENTS_PENDING, state.pending.len()),
            (counter::ORPHANS_KEPT, state.orphans.len()),
            (counter::NOT_PRINTED_KEPT, not_printed),
        ] {
            heartbeat.set(name, u64::try_from(value).unwrap_or(u64::MAX));
        }
    }

    /// Say, and count under `counter`, that a file could not be written.
    fn not_written(&self, counter: &str, kind: &str, path: &Path, why: &std::io::Error) {
        let text = format!("{}: {why}", path.display());
        self.say(&text);
        if let Some(heartbeat) = &self.heartbeat {
            heartbeat.add(counter, 1);
            heartbeat.error(kind, &text);
        }
    }

    /// Answer one call: the reply is in the journal, and what must outlive this process is in
    /// the state file, before it is returned.
    pub fn call(&self, call: &Call) -> Result<Answered, &'static str> {
        call.check()?;
        let started = Instant::now();
        let started_at = SystemTime::now();
        let (reply, told) = self.reply(call, started + self.timing.budget);
        if let Some(fault) = &reply.error {
            let mut errors = locked(&self.errors);
            if errors.len() >= SESSIONS_KEPT {
                errors.clear();
            }
            errors.insert(call.session.clone(), fault.clone());
        }
        let elapsed = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.journal_call(call, &reply, started_at, elapsed);
        self.count(counter::CALLS_ANSWERED);
        if let Some(fault) = &reply.error {
            self.count(counter::CALLS_REFUSED);
            if fault.text == UNKNOWN_OUTCOME {
                self.count(counter::OUTCOMES_UNKNOWN);
            }
        }
        if told.is_some() {
            self.count(counter::DOCUMENTS_ISSUED);
        }
        // Neither texts nor values: a text may name a cashier.
        self.say(
            &json!({
                "ts": now(), "session": call.session, "n": call.n, "method": call.method,
                "ok": reply.error.is_none(), "error": reply.error.as_ref().map(|e| e.code),
                "ms": elapsed,
            })
            .to_string(),
        );
        Ok(Answered {
            body: json!({
                "v": VERSION, "ret": reply.ret, "params": reply.params, "error": reply.error,
            }),
            told,
        })
    }

    /// `until`: the end of the call's budget, here and below.
    fn reply(&self, call: &Call, until: Instant) -> (Reply, Option<Pending>) {
        let last_error = if call.method == number::GET_LAST_ERROR {
            locked(&self.errors).get(&call.session).cloned()
        } else {
            locked(&self.errors).remove(&call.session);
            None
        };
        if call.method == number::SET_PARAMETER {
            if let Some(register) = register_set(&call.params) {
                self.set_register(call, register);
            }
        }
        let session = SessionView {
            register: self.register_of(call),
            last_error,
        };
        let mut told = None;
        let seen = match call.method {
            number::OPEN
            | number::DEVICE_TEST
            | number::GET_CURRENT_STATUS
            | number::GET_LINE_LENGTH => self.read(call.method, &session, until),
            number::OPEN_SHIFT
            | number::CLOSE_SHIFT
            | number::CASH_IN_OUT
            | number::PROCESS_CHECK => match self.registers_of(&session) {
                Err(fault) => refused(fault),
                Ok((register, gateway_register)) => {
                    let dealt = self.document(call, &register, until);
                    let status = matches!(dealt.answer, GatewayAnswer::Issued(_))
                        .then(|| self.status(&gateway_register, until).ok())
                        .flatten();
                    if let Some(entry) = &dealt.told {
                        self.print_document(entry, dealt.paper, until);
                    }
                    told = dealt.told;
                    Seen {
                        answer: dealt.answer,
                        status,
                        width: None,
                    }
                }
            },
            number::PRINT_X_REPORT => self.x_report(call, &session, until),
            number::PRINT_BY_CHECK_FN => self.print_again(call, &session, until),
            _ => Seen::default(),
        };
        (
            answer::reply(call.method, &call.params, &session, &seen),
            told,
        )
    }

    // ── sessions ────────────────────────────────────────────────────────────

    fn set_register(&self, call: &Call, register: String) {
        let mut state = locked(&self.state);
        let entry = SessionEntry {
            register,
            last_call_at: now(),
            ts_session: call.ts_session,
        };
        state.sessions.insert(call.session.clone(), entry);
        while state.sessions.len() > SESSIONS_KEPT {
            let oldest = state
                .sessions
                .iter()
                .min_by(|a, b| a.1.last_call_at.cmp(&b.1.last_call_at))
                .map(|(id, _)| id.clone());
            if let Some(oldest) = oldest {
                state.sessions.remove(&oldest);
            }
        }
        self.save(&state);
    }

    fn register_of(&self, call: &Call) -> Option<String> {
        let mut state = locked(&self.state);
        let entry = state.sessions.get_mut(&call.session)?;
        entry.last_call_at = now();
        entry.ts_session = call.ts_session.or(entry.ts_session);
        Some(entry.register.clone()).filter(|register| !register.is_empty())
    }

    /// The Windows session a call was made in, if it or an earlier one of its session told.
    fn ts_session_of(&self, call: &Call) -> Option<u32> {
        call.ts_session
            .or_else(|| locked(&self.state).sessions.get(&call.session)?.ts_session)
    }

    /// The session's register, 1C's number and the gateway's.
    fn registers_of(&self, session: &SessionView) -> Result<(String, String), Fault> {
        let register = session
            .register
            .clone()
            .ok_or_else(|| Fault::of_translation("MISSING_FN", ""))?;
        let gateway = self
            .config
            .fn_map
            .get(&register)
            .cloned()
            .ok_or_else(|| Fault::of_translation("FN_NOT_MAPPED", ""))?;
        Ok((register, gateway))
    }

    /// Save, saying so when it fails. Returns whether it was saved.
    fn save(&self, state: &State) -> bool {
        self.beat_state(state);
        match state.save(&self.state_path) {
            Ok(()) => true,
            Err(e) => {
                let (counter, kind) = (
                    heartbeat::counter::STATE_WRITES_FAILED,
                    kind::STATE_WRITE_FAILED,
                );
                self.not_written(counter, kind, &self.state_path, &e);
                false
            }
        }
    }

    /// The last save of a service that stops. (Everything that matters was saved as it changed;
    /// this adds when each session was heard of last.)
    fn save_at_the_end(&self) {
        self.save(&locked(&self.state));
    }

    // ── reads ───────────────────────────────────────────────────────────────

    fn read(&self, method: u32, session: &SessionView, until: Instant) -> Seen {
        let (register, gateway_register) = match self.registers_of(session) {
            Ok(registers) => registers,
            Err(fault) => return refused(fault),
        };
        self.ask_earlier_if_free(&register, until);
        if method == number::GET_LINE_LENGTH {
            return Seen {
                width: self.width(&gateway_register, until),
                ..Seen::default()
            };
        }
        match self.status(&gateway_register, until) {
            Ok(status) => Seen {
                status: Some(status),
                ..Seen::default()
            },
            Err(fault) => refused(fault),
        }
    }

    /// Ask one of the gateway's read-only routes.
    fn get(&self, gateway_register: &str, path: &str, until: Instant) -> Result<(u16, Value), ()> {
        let within = self.timing.read.min(left(until));
        self.link.get(gateway_register, path, within)
    }

    fn status(&self, gateway_register: &str, until: Instant) -> Result<Status, Fault> {
        let path = format!("/v1/status/{}", in_a_path(gateway_register));
        match self.get(gateway_register, &path, until) {
            Ok((200, body)) => Status::of_answer(&body).ok_or_else(Fault::no_answer),
            Ok((_, body)) => Err(gateway_fault(&body).unwrap_or_else(Fault::no_answer)),
            Err(()) => Err(Fault::no_answer()),
        }
    }

    /// The register's paper width. The gateway tells it only with something to print: the last
    /// document, else the last Z (a register's last document may have no printed form).
    fn width(&self, gateway_register: &str, until: Instant) -> Option<u32> {
        ["last=1", "last_z=1"].iter().find_map(|what| {
            let path = format!("/v1/print/{}?{what}", in_a_path(gateway_register));
            let (_, body) = self.get(gateway_register, &path, until).ok()?;
            body["print"]["width_chars"]
                .as_u64()
                .and_then(|width| u32::try_from(width).ok())
                .filter(|width| *width > 0)
        })
    }

    fn x_report(&self, call: &Call, session: &SessionView, until: Instant) -> Seen {
        let (register, _) = match self.registers_of(session) {
            Ok(registers) => registers,
            Err(fault) => return refused(fault),
        };
        if answer::text_at(&call.params, 0).is_none_or(|asked| asked.trim() != register) {
            return refused(Fault::new(
                error::OTHER_REGISTER,
                "Під'єднано інший фіскальний номер",
            ));
        }
        self.ask_earlier_if_free(&register, until);
        let command = match self.plan(call, &register) {
            Ok(command) => command,
            Err(fault) => return refused(fault),
        };
        // Not a document: a lost X leaves nothing to ask about.
        let asked_until = self.timing.questions_until(until);
        let answer = match self.settle(&command, false, asked_until, false) {
            Outcome::Issued(report, paper) => {
                if let Some(paper) = paper {
                    // It has no id of the gateway's: it is this call's, as its key is.
                    let id = command["idempotency_key"].as_str().unwrap_or("");
                    let session = self.ts_session_of(call);
                    // What became of the paper is journalled there.
                    let _ = self.put_on_paper(&register, session, id, id, paper, until);
                }
                GatewayAnswer::Issued(report)
            }
            Outcome::NotIssued(fault) | Outcome::Unclear(fault) => GatewayAnswer::Refused(fault),
            Outcome::Unknown => GatewayAnswer::Refused(Fault::no_answer()),
        };
        Seen {
            answer,
            ..Seen::default()
        }
    }

    // ── paper ───────────────────────────────────────────────────────────────

    /// Print an issued document 1C wants on paper. `paper`: as the gateway's answer brought it;
    /// `None`: the gateway is asked for it.
    fn print_document(&self, entry: &Pending, paper: Option<Paper>, until: Instant) {
        let has_printer = self
            .printer
            .as_ref()
            .is_some_and(|printer| printer.name_of(&entry.register).is_some());
        let (true, true, Some(document)) = (entry.paper, has_printer, &entry.issued) else {
            return;
        };
        let gateway_register = entry.command["fiscal_number"].as_str().unwrap_or("");
        // A gateway that gave no id: the document's key is as much its own.
        let id = [&document.document_id, &entry.key]
            .into_iter()
            .find(|id| !id.is_empty())
            .map_or("", String::as_str);
        let paper = paper.unwrap_or_else(|| {
            self.print_block(gateway_register, "doc", id, until)
                .map_err(|refusal| {
                    refusal.map_or_else(
                        || printing::reason::NO_PRINT_BLOCK.to_owned(),
                        |(code, _)| code,
                    )
                })
                .and_then(|body| printing::paper(&body))
        });
        let _ = self.put_on_paper(&entry.register, entry.ts_session, id, id, paper, until);
    }

    /// Hand a job to the register's print service, and remember what became of it. A register
    /// without a printer is not printed, and that is no failure.
    fn put_on_paper(
        &self,
        register: &str,
        ts_session: Option<u32>,
        document_id: &str,
        job_id: &str,
        paper: Paper,
        until: Instant,
    ) -> Result<(), String> {
        let Some(printer) = &self.printer else {
            return Ok(());
        };
        let Some(name) = printer.name_of(register) else {
            return Ok(());
        };
        let printed =
            paper.and_then(|items| printer.hand_off(name, ts_session, job_id, items, left(until)));
        let mut state = locked(&self.state);
        let Err(code) = &printed else {
            if state.not_printed.remove(register).is_some() {
                self.save(&state);
            }
            return printed;
        };
        let failure = NotPrinted {
            register: register.to_owned(),
            document_id: document_id.to_owned(),
            code: code.clone(),
            at: now(),
        };
        let kept = state.not_printed.entry(register.to_owned()).or_default();
        kept.push(failure.clone());
        if kept.len() > NOT_PRINTED_KEPT {
            kept.remove(0);
        }
        self.save(&state);
        drop(state);
        self.count(counter::PRINTS_FAILED);
        self.append(&json!({
            "v": crate::spool::FORMAT_VERSION, "ts": failure.at, "pid": std::process::id(), "n": 0,
            "verb": NOT_PRINTED_VERB,
            "args": [failure.register, failure.document_id, failure.code],
            "ret": null, "error": null, "elapsed_ms": 0,
        }));
        self.say(&format!(
            "NOT PRINTED {} document {}",
            failure.code, failure.document_id
        ));
        printed
    }

    /// The gateway's reprint of one document. `Err`: its code and message; `None`: no answer.
    fn print_block(
        &self,
        gateway_register: &str,
        selector: &str,
        value: &str,
        until: Instant,
    ) -> Result<Value, Option<(String, String)>> {
        let value: String = value
            .bytes()
            .map(|b| {
                if b.is_ascii_alphanumeric() || b"-_.".contains(&b) {
                    char::from(b).to_string()
                } else {
                    format!("%{b:02X}")
                }
            })
            .collect();
        let path = format!(
            "/v1/print/{}?{selector}={value}",
            in_a_path(gateway_register)
        );
        match self.get(gateway_register, &path, until) {
            Ok((200, body)) => Ok(body),
            Ok((_, body)) => Err(body["error_code"].as_str().map(|code| {
                let message = body["error_message"].as_str().unwrap_or("");
                (code.to_owned(), message.to_owned())
            })),
            Err(()) => Err(None),
        }
    }

    /// `PrintByCheckFn`: one more copy of a receipt, by the fiscal number the call names.
    fn print_again(&self, call: &Call, session: &SessionView, until: Instant) -> Seen {
        let Some(printer) = &self.printer else {
            return Seen::default();
        };
        let (register, gateway_register) = match self.registers_of(session) {
            Ok(registers) => registers,
            Err(fault) => return refused(fault),
        };
        let other = |text: &str| refused(Fault::new(error::OTHER, text));
        if printer.name_of(&register).is_none() {
            return other("Принтер цієї каси не налаштовано (NO_PRINTER)");
        }
        let Some(number) = answer::receipt_number(&call.params) else {
            return other("Фіскальний номер чека не розпізнано (NO_RECEIPT_NUMBER)");
        };
        let body = match self.print_block(&gateway_register, "number", &number, until) {
            Ok(body) => body,
            Err(Some((code, _))) if code == "DOCUMENT_NOT_FOUND" => {
                return other("Чека з таким номером немає (DOCUMENT_NOT_FOUND)");
            }
            Err(Some((code, message))) => return refused(Fault::of_gateway(&code, &message)),
            Err(None) => return refused(Fault::no_answer()),
        };
        // The gateway does not name the document's id here; its fiscal number names it as well.
        let document = body["print"]["fiscal_id"].as_str().unwrap_or(&number);
        let job = format!("{document}-r{}", unix_now());
        let ts_session = self.ts_session_of(call);
        let paper = printing::paper(&body);
        match self.put_on_paper(&register, ts_session, document, &job, paper, until) {
            Ok(()) => Seen {
                answer: GatewayAnswer::Issued(Document::default()),
                ..Seen::default()
            },
            // Here the paper is all that was asked for.
            Err(code) => other(&format!("Чек не надруковано ({code})")),
        }
    }

    // ── documents ───────────────────────────────────────────────────────────

    fn plan(&self, call: &Call, register: &str) -> Result<Value, Fault> {
        let cashier = {
            let state = locked(&self.state);
            // A shift opening whose outcome is not known yet names its cashier too; so does a
            // closing that has been found issued, which the same closing asked again needs.
            state
                .cashier_by_register
                .get(register)
                .cloned()
                .or_else(|| {
                    state.pending.get(register)?.command["cashier_id"]
                        .as_str()
                        .map(str::to_owned)
                })
        };
        plan(
            &Asked {
                method: call.method,
                params: &call.params,
                register,
                shift_cashier: cashier.as_deref(),
                key: &format!("wcanswer:{}:{}", call.session, call.n),
            },
            &self.config,
        )
    }

    fn register_lock(&self, register: &str) -> Arc<Mutex<()>> {
        Arc::clone(
            locked(&self.registers)
                .entry(register.to_owned())
                .or_default(),
        )
    }

    /// A document call: what 1C is to be told, and the document to take back should the answer
    /// not reach it.
    fn document(&self, call: &Call, register: &str, until: Instant) -> Dealt {
        let refuse = Dealt::refused;
        let lock = self.register_lock(register);
        let Some(_taken) = self.take(&lock) else {
            return refuse(Fault::new(error::OTHER, PREVIOUS_IN_PROGRESS));
        };

        let command = match self.plan(call, register) {
            Ok(command) => command,
            Err(fault) => {
                self.ask_earlier(register, None, until);
                return refuse(fault);
            }
        };
        let mut entry = Pending {
            key: command["idempotency_key"].as_str().unwrap_or("").to_owned(),
            register: register.to_owned(),
            kind: command["command_type"].as_str().unwrap_or("").to_owned(),
            at: String::new(),
            sent: 0,
            command,
            held: false,
            unknown_since: 0,
            issued: None,
            paper: wants_paper(call.method, &call.params),
            ts_session: self.ts_session_of(call),
        };
        let asked_until = self.timing.questions_until(until);
        match self.ask_earlier(register, Some(&entry.command), until) {
            Earlier::None => {}
            // With the time nearly gone the new one could only be cut off.
            Earlier::SameNotIssued(fault) if left(asked_until) < self.timing.tail => {
                return refuse(fault);
            }
            Earlier::SameNotIssued(_) => {}
            Earlier::SameIssued(document, paper) => {
                entry.issued = Some(document.clone());
                return Dealt {
                    answer: GatewayAnswer::Issued(document),
                    told: Some(entry),
                    paper,
                };
            }
            Earlier::SameUnclear(fault) => return refuse(fault),
            Earlier::SameUnknown => return refuse(Fault::new(error::OTHER, UNKNOWN_OUTCOME)),
            Earlier::StillHeld => {
                return refuse(Fault::new(error::OTHER, PREVIOUS_IN_PROGRESS));
            }
        }

        entry.at = now();
        entry.sent = unix_now();
        entry.unknown_since = entry.sent;
        {
            let mut state = locked(&self.state);
            state.pending.insert(register.to_owned(), entry.clone());
            if !self.save(&state) {
                state.pending.remove(register);
                return refuse(Fault::new(
                    error::OTHER,
                    "Файл стану не записується, документ не надіслано (STATE_NOT_SAVED)",
                ));
            }
        }
        match self.settle(&entry.command, false, asked_until, false) {
            Outcome::Issued(document, paper) => {
                {
                    let mut state = locked(&self.state);
                    state.pending.remove(register);
                    keep_cashier(&mut state, &entry);
                    self.save(&state);
                }
                entry.issued = Some(document.clone());
                Dealt {
                    answer: GatewayAnswer::Issued(document),
                    told: Some(entry),
                    paper,
                }
            }
            Outcome::NotIssued(fault) => {
                let mut state = locked(&self.state);
                state.pending.remove(register);
                self.save(&state);
                refuse(fault)
            }
            Outcome::Unknown => {
                self.unknown_from_now(register);
                refuse(Fault::new(error::OTHER, UNKNOWN_OUTCOME))
            }
            Outcome::Unclear(fault) => {
                self.orphan(&entry, UNKNOWN, "");
                refuse(fault)
            }
        }
    }

    /// Wait for the register to be free, not long. `None`: a document of it is being dealt with.
    fn take<'a>(&self, lock: &'a Mutex<()>) -> Option<MutexGuard<'a, ()>> {
        let until = Instant::now() + self.timing.lock;
        loop {
            if let Some(guard) = try_locked(lock) {
                return Some(guard);
            }
            if Instant::now() >= until {
                return None;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// 1C is being told that the outcome is not known: the repeat window begins.
    fn unknown_from_now(&self, register: &str) {
        let mut state = locked(&self.state);
        if let Some(kept) = state.pending.get_mut(register) {
            kept.unknown_since = unix_now();
            self.save(&state);
        }
    }

    /// Before a read: ask about the register's earlier document, unless a document of it is
    /// being dealt with right now.
    fn ask_earlier_if_free(&self, register: &str, until: Instant) {
        let lock = self.register_lock(register);
        let taken = try_locked(&lock);
        if taken.is_some() {
            self.ask_earlier(register, None, until);
        }
    }

    /// Deal with the register's document without a known outcome, if there is one. `new`: the
    /// document asked now; `None` for a call that makes none. Such a call asks about a document
    /// the gateway holds and leaves everything else as it is: 1C reads the status between two
    /// attempts at one receipt.
    ///
    /// One found issued here is printed here, unless it is the one asked now: that call prints
    /// its document itself.
    fn ask_earlier(&self, register: &str, new: Option<&Value>, until: Instant) -> Earlier {
        let Some(entry) = locked(&self.state).pending.get(register).cloned() else {
            return Earlier::None;
        };
        let since = unix_now().saturating_sub(entry.unknown_since);
        let same = since <= self.repeat_window.as_secs()
            && new.is_some_and(|new| same_document(new, &entry.command));
        let asked_until = self.timing.questions_until(until);
        let outcome = match &entry.issued {
            Some(document) => Outcome::Issued(document.clone(), None),
            None if entry.held => {
                let one_question = self.timing.ask.min(left(asked_until) / 2);
                self.settle(&entry.command, true, Instant::now() + one_question, true)
            }
            // The cashier asks for this very document now: one receipt, whether it had arrived
            // the first time or arrives now.
            None if same => self.settle(&entry.command, true, asked_until, false),
            None => {
                // Asking would be sending it, and nobody asks for it now.
                if new.is_some() {
                    self.orphan(&entry, UNKNOWN, "");
                }
                return Earlier::None;
            }
        };
        match outcome {
            Outcome::Unknown if entry.held => Earlier::StillHeld,
            Outcome::Unknown => {
                self.unknown_from_now(register);
                Earlier::SameUnknown
            }
            Outcome::NotIssued(fault) => {
                let mut state = locked(&self.state);
                state.pending.remove(register);
                self.save(&state);
                if same {
                    Earlier::SameNotIssued(fault)
                } else {
                    Earlier::None
                }
            }
            Outcome::Unclear(fault) => {
                self.orphan(&entry, UNKNOWN, "");
                if same {
                    Earlier::SameUnclear(fault)
                } else {
                    Earlier::None
                }
            }
            Outcome::Issued(document, paper) => {
                if new.is_some() && !same {
                    self.orphan(&entry, ISSUED, &document.fiscal_id);
                    keep_cashier_saved(self, &entry);
                } else {
                    let mut state = locked(&self.state);
                    if entry.issued.is_none() {
                        keep_cashier(&mut state, &entry);
                    }
                    if same {
                        state.pending.remove(register);
                    } else if let Some(kept) = state.pending.get_mut(register) {
                        kept.issued = Some(document.clone());
                    }
                    self.save(&state);
                }
                if same {
                    return Earlier::SameIssued(document, paper);
                }
                // Without its paper it had been found issued, and printed, before.
                if paper.is_some() {
                    let found = Pending {
                        issued: Some(document),
                        ..entry
                    };
                    // The new document's time is not spent on this one's paper.
                    let by = Instant::now() + left(asked_until) / 2;
                    self.print_document(&found, paper, by);
                }
                Earlier::None
            }
        }
    }

    /// The register's entry becomes an orphan.
    fn orphan(&self, entry: &Pending, outcome: &str, fiscal_id: &str) {
        let orphan = {
            let mut state = locked(&self.state);
            if state
                .pending
                .get(&entry.register)
                .is_some_and(|kept| kept.key == entry.key)
            {
                state.pending.remove(&entry.register);
            }
            let orphan = state.add_orphan(entry, outcome, fiscal_id);
            self.save(&state);
            orphan
        };
        self.append(&json!({
            "v": crate::spool::FORMAT_VERSION, "ts": now(), "pid": std::process::id(), "n": 0,
            "verb": ORPHAN_VERB,
            "args": [orphan.register, orphan.kind, orphan.key, orphan.at, orphan.outcome],
            "ret": orphan.fiscal_id, "error": null, "elapsed_ms": 0,
        }));
        self.count(counter::ORPHANED);
        self.say(&format!(
            "ORPHAN {} {} key {}: the cash program does not know of it",
            orphan.outcome, orphan.kind, orphan.key
        ));
    }

    /// The answer that told 1C of an issued document did not reach it (it had gone): the
    /// document is back among those 1C has not been told of.
    pub fn not_delivered(&self, answered: Answered) {
        let Some(mut entry) = answered.told else {
            return;
        };
        entry.unknown_since = unix_now();
        let lock = self.register_lock(&entry.register);
        let _taken = locked(&lock);
        let free = {
            let mut state = locked(&self.state);
            let free = !state.pending.contains_key(&entry.register);
            if free {
                state.pending.insert(entry.register.clone(), entry.clone());
                self.save(&state);
            }
            free
        };
        if !free {
            let fiscal_id = entry.issued.as_ref().map_or("", |d| d.fiscal_id.as_str());
            self.orphan(&entry, ISSUED, fiscal_id);
        }
    }

    // ── a person's way out ──────────────────────────────────────────────────

    /// `answer-pending`: list what has no known outcome, forget one of it, or ask the gateway
    /// about it now. Each is a line of the journal. `Err`: HTTP status and why.
    pub fn order(&self, order: &Order) -> Result<Value, (u16, &'static str)> {
        if order.v != VERSION {
            return Err((400, "unsupported version"));
        }
        if order.action == "list" {
            let (pending, orphans) = locked(&self.state).shown();
            self.journal_order("list", ["", "", ""], "", "");
            return Ok(json!({"v": VERSION, "pending": pending, "orphans": orphans}));
        }
        if !matches!(order.action.as_str(), "forget" | "resend") {
            return Err((400, "expected list, forget or resend"));
        }
        const NO_SUCH_KEY: (u16, &str) = (404, "no pending document and no orphan has this key");
        let register = locked(&self.state)
            .register_of_key(&order.key)
            .ok_or(NO_SUCH_KEY)?;
        let lock = self.register_lock(&register);
        let _taken = self.take(&lock).ok_or((
            409,
            "a document of this register is being dealt with right now",
        ))?;
        let (pending, orphan) = {
            let state = locked(&self.state);
            (
                state.pending.get(&register).cloned(),
                state.orphans.iter().find(|o| o.key == order.key).cloned(),
            )
        };
        let pending = pending.filter(|p| p.key == order.key);
        let kind = match (&pending, &orphan) {
            (Some(p), _) => p.kind.clone(),
            (None, Some(o)) => o.kind.clone(),
            (None, None) => return Err(NO_SUCH_KEY),
        };
        let about = [order.key.as_str(), register.as_str(), kind.as_str()];
        if order.action == "forget" {
            let mut state = locked(&self.state);
            state.drop_key(&order.key);
            if let Some(entry) = pending.filter(|p| p.issued.is_none()) {
                state.may_have_opened(&entry);
            }
            self.save(&state);
            drop(state);
            self.journal_order("forget", about, "forgotten", "");
            return Ok(json!({"v": VERSION, "key": order.key, "outcome": "forgotten"}));
        }
        let (outcome, text, fiscal_id) = self.resend(pending, orphan)?;
        self.journal_order("resend", about, outcome, &fiscal_id);
        Ok(json!({
            "v": VERSION, "key": order.key, "outcome": outcome, "text": text,
            "fiscal_id": fiscal_id,
        }))
    }

    /// Ask the gateway with an entry's own key, whether or not it had ever arrived: a person has
    /// said so. The outcome, the gateway's words and the fiscal number.
    fn resend(
        &self,
        pending: Option<Pending>,
        orphan: Option<Orphan>,
    ) -> Result<(&'static str, String, String), (u16, &'static str)> {
        let is_pending = pending.is_some();
        let known = match (&pending, &orphan) {
            (Some(p), _) => p.issued.as_ref().map(|d| d.fiscal_id.clone()),
            (None, Some(o)) => (o.outcome == ISSUED).then(|| o.fiscal_id.clone()),
            (None, None) => None,
        };
        if let Some(fiscal_id) = known {
            return Ok((ISSUED, String::new(), fiscal_id));
        }
        let entry = pending.or_else(|| {
            let o = orphan?;
            Some(Pending {
                command: o.command?,
                key: o.key,
                register: o.register,
                kind: o.kind,
                at: o.at,
                sent: o.sent,
                held: false,
                unknown_since: 0,
                issued: None,
                paper: o.paper,
                ts_session: o.ts_session,
            })
        });
        let Some(entry) = entry else {
            return Err((409, "its command was not kept: it cannot be asked about"));
        };
        let until = Instant::now() + self.timing.budget;
        let asked_until = self.timing.questions_until(until);
        Ok(
            match self.settle(&entry.command, true, asked_until, false) {
                Outcome::Issued(document, paper) => {
                    let fiscal_id = document.fiscal_id.clone();
                    {
                        let mut state = locked(&self.state);
                        if is_pending {
                            keep_cashier(&mut state, &entry);
                            if let Some(kept) = state.pending.get_mut(&entry.register) {
                                kept.issued = Some(document.clone());
                            }
                        } else if let Some(kept) =
                            state.orphans.iter_mut().find(|o| o.key == entry.key)
                        {
                            // The register's cashier stays as he is: a shift may have been opened
                            // since.
                            kept.outcome = ISSUED.to_owned();
                            kept.fiscal_id.clone_from(&fiscal_id);
                            kept.command = None;
                        }
                        self.save(&state);
                    }
                    let found = Pending {
                        issued: Some(document),
                        ..entry
                    };
                    self.print_document(&found, paper, until);
                    (ISSUED, String::new(), fiscal_id)
                }
                Outcome::NotIssued(fault) => {
                    let mut state = locked(&self.state);
                    state.drop_key(&entry.key);
                    self.save(&state);
                    ("not issued", fault.text, String::new())
                }
                Outcome::Unknown => (UNKNOWN, String::new(), String::new()),
                Outcome::Unclear(fault) => {
                    if is_pending {
                        self.orphan(&entry, UNKNOWN, "");
                    }
                    (UNKNOWN, fault.text, String::new())
                }
            },
        )
    }

    /// `about`: the key, the register and the command type. Who it was is not known: whoever
    /// works on this PC.
    fn journal_order(&self, action: &str, about: [&str; 3], outcome: &str, fiscal_id: &str) {
        let [key, register, kind] = about;
        self.append(&json!({
            "v": crate::spool::FORMAT_VERSION, "ts": now(), "pid": std::process::id(), "n": 0,
            "verb": PENDING_VERB,
            "args": ["operator", action, register, kind, key, outcome],
            "ret": fiscal_id, "error": null, "elapsed_ms": 0,
        }));
        self.say(&format!("OPERATOR {action} {key} {outcome}"));
    }

    // ── the gateway asked ───────────────────────────────────────────────────

    /// Send `command` and find out what became of it by `until`; `once`: of a document still in
    /// progress, or of a gateway that says "come back", one question. `sent_before`: an answer
    /// under this key was lost, or the gateway holds it, so "not reached now" and some refusals
    /// prove nothing.
    fn settle(&self, command: &Value, sent_before: bool, until: Instant, once: bool) -> Outcome {
        let mut in_doubt = sent_before;
        let mut held = sent_before;
        // The gateway's first HTTP 500: the reason, should asking again only say "rejected".
        let mut broke: Option<Fault> = None;
        let mut broke_times = 0;
        loop {
            let reply = match self.link.post(command, left(until)) {
                Posted::Answer(reply) => reply,
                Posted::NotSent if in_doubt => return Outcome::Unknown,
                Posted::NotSent => return Outcome::NotIssued(Fault::no_answer()),
                Posted::Lost => return Outcome::Unknown,
            };
            // How long may be slept so that one more question still gets its answer.
            let room = left(until).saturating_sub(self.timing.least);
            let ask_again = !once && !room.is_zero();
            if awaits_a_person(&reply) {
                // The gateway has the document and a person decides about it: asking again does not
                // settle it, and the register sells on meanwhile. 1C is told so in the gateway's
                // words; the document is left to a person here too, as an unclear one is.
                return Outcome::Unclear(
                    gateway_fault(&reply.body).unwrap_or_else(Fault::no_answer),
                );
            }
            if reply.status == 202 {
                in_doubt = true;
                // With no answer lost under this key before, this one is about the request just
                // made or one answered before: the gateway has its document, and asking again
                // makes nothing. After a LOST answer it proves less. The gateway says 202 too of
                // a request it has only noted (its inbox row still NEW, no document yet); if it
                // then refuses that one it frees the key (`release_refused_request`), and the
                // next question would be a first one, and issue it. The body does not tell the
                // two apart: it names neither a document nor a state.
                if !held {
                    held = true;
                    self.held_by_gateway(command);
                }
                if !ask_again {
                    return Outcome::Unknown;
                }
                std::thread::sleep(self.timing.poll.min(room));
                continue;
            }
            if is_gateway_busy(&reply) {
                if ask_again {
                    std::thread::sleep(busy_wait(reply.retry_after.as_deref()).min(room));
                    continue;
                }
                return if in_doubt {
                    Outcome::Unknown
                } else {
                    Outcome::NotIssued(gateway_fault(&reply.body).unwrap_or_else(Fault::no_answer))
                };
            }
            if (200..300).contains(&reply.status) && reply.body["ok"] == json!(true) {
                let paper = printing::paper(&reply.body);
                return Outcome::Issued(Document::of_answer(&reply.body), Some(paper));
            }
            let Some(fault) = gateway_fault(&reply.body) else {
                // An answer that is none of the gateway's.
                return Outcome::Unknown;
            };
            let code = reply.body["error_code"].as_str().unwrap_or("");
            if reply.status == 500 {
                // The gateway's own fault: its records may or may not hold the document.
                in_doubt = true;
                broke_times += 1;
                broke.get_or_insert(fault);
                if broke_times < 3 && !room.is_zero() {
                    std::thread::sleep(self.timing.poll.min(room));
                    continue;
                }
                return Outcome::Unclear(broke.unwrap_or_else(Fault::no_answer));
            }
            let no_proof = (in_doubt && NO_PROOF_ON_REPEAT.contains(&code))
                || (code == "FISCAL_REJECTED"
                    && fault.text.contains("REQUIRES_MANUAL_RECONCILIATION"));
            return if no_proof {
                Outcome::Unclear(fault)
            } else {
                Outcome::NotIssued(broke.unwrap_or(fault))
            };
        }
    }

    /// Remember it at once: this process may be stopped while it waits. (An X report has no
    /// entry.)
    fn held_by_gateway(&self, command: &Value) {
        let mut state = locked(&self.state);
        let mut entries = state.pending.values_mut();
        if let Some(kept) = entries.find(|p| command["idempotency_key"] == p.key.as_str()) {
            kept.held = true;
            self.save(&state);
        }
    }

    // ── the journal ─────────────────────────────────────────────────────────

    fn journal_call(&self, call: &Call, reply: &Reply, at: SystemTime, elapsed_ms: u64) {
        let name = call.name.as_deref().or_else(|| {
            METHODS
                .iter()
                .find(|m| m.number == call.method)
                .map(|m| m.english)
        });
        let mut args = vec![
            Some(call.method.to_string()),
            name.map(answer::redacted_text),
        ];
        args.extend(redacted(call.method, &call.params));
        self.append(&json!({
            "v": crate::spool::FORMAT_VERSION, "ts": rfc3339_utc(at), "pid": call.pid, "n": call.n,
            "verb": ADD_IN_CALL, "args": args, "out": redacted(call.method, &reply.params),
            "ret": text_of(&reply.ret), "error": null, "elapsed_ms": elapsed_ms,
            // Beyond the tee's line, which readers skip: why it is `false`, and who asked.
            "answer_error": reply.error, "session": call.session, "ts_session": call.ts_session,
        }));
    }

    /// Append a line to the day's file. A journal that cannot be written never stops a sale.
    fn append(&self, line: &Value) {
        let day: String = now().chars().take(10).filter(|c| *c != '-').collect();
        let path = self.journal_dir.join(format!("calls-{day}.jsonl"));
        let _one_at_a_time = locked(&self.journal);
        let written = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .and_then(|mut file| file.write_all(format!("{line}\n").as_bytes()));
        if let Err(e) = written {
            let (counter, kind) = (
                heartbeat::counter::JOURNAL_WRITES_FAILED,
                kind::JOURNAL_WRITE_FAILED,
            );
            self.not_written(counter, kind, &path, &e);
        }
    }

    /// `GET /v1/addin/state`: no receipt, no cashier.
    pub fn state_view(&self) -> Value {
        let state = locked(&self.state);
        let sessions: Vec<Value> = state
            .sessions
            .iter()
            .map(|(id, s)| {
                json!({
                    "session": id, "register": s.register, "last_call_at": s.last_call_at,
                    "ts_session": s.ts_session,
                })
            })
            .collect();
        let (pending, orphans) = state.shown();
        let not_printed: Vec<&NotPrinted> = state.not_printed.values().flatten().collect();
        // What it was started with, for whoever checks that it is this PC's.
        let registers: Vec<Value> = self
            .config
            .fn_map
            .iter()
            .map(|(register, gateway_register)| {
                json!({
                    "register": register, "gateway_register": gateway_register,
                    "gateway": self.link.base_of(gateway_register),
                    "printer": self.printer.as_ref().and_then(|p| p.name_of(register)),
                })
            })
            .collect();
        json!({
            "v": VERSION, "version": crate::build_info::VERSION, "registers": registers,
            "sessions": sessions, "pending": pending, "orphans": orphans,
            "not_printed": not_printed,
        })
    }
}

fn refused(fault: Fault) -> Seen {
    Seen {
        answer: GatewayAnswer::Refused(fault),
        ..Seen::default()
    }
}

/// An issued document's effect on who the register's shift is open under.
fn keep_cashier(state: &mut State, entry: &Pending) {
    match entry.kind.as_str() {
        "SHIFT_OPEN" => {
            if let Some(cashier) = entry.command["cashier_id"].as_str() {
                state
                    .cashier_by_register
                    .insert(entry.register.clone(), cashier.to_owned());
            }
        }
        "Z_REPORT" => {
            state.cashier_by_register.remove(&entry.register);
        }
        _ => {}
    }
}

/// The same for one found issued only now, unless a read had found it before.
fn keep_cashier_saved(engine: &Engine, entry: &Pending) {
    if entry.issued.is_none() {
        let mut state = locked(&engine.state);
        keep_cashier(&mut state, entry);
        engine.save(&state);
    }
}

/// The refusal in a body, if it is one of the gateway's.
fn gateway_fault(body: &Value) -> Option<Fault> {
    let code = body["error_code"].as_str().filter(|c| !c.is_empty())?;
    let message = body["error_message"].as_str().unwrap_or("");
    Some(Fault::of_gateway(code, message))
}

/// A register's number in a path; anything but letters and digits would be another path.
fn in_a_path(register: &str) -> String {
    register
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect()
}

// ── HTTP ────────────────────────────────────────────────────────────────────

const HEAD_MAX: usize = 16 * 1024;
/// A receipt of a thousand lines is some 300 KB.
const BODY_MAX: usize = 8 * 1024 * 1024;
const REQUEST_WITHIN: Duration = Duration::from_secs(30);
const CONNECTIONS_MAX: usize = 64;

/// How long a stop waits for the calls in hand: the longest call, and what is around it.
pub fn stops_within(budget: Duration) -> Duration {
    budget + Duration::from_secs(30)
}

/// A connection being dealt with, until it is dropped.
struct Connection(Arc<AtomicUsize>);

impl Connection {
    /// `None`: there are too many.
    fn begin(open: &Arc<AtomicUsize>) -> Option<Self> {
        let connection = Self(Arc::clone(open));
        (open.fetch_add(1, Ordering::SeqCst) < CONNECTIONS_MAX).then_some(connection)
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Serve until `stop` is asked for. Then nobody new is let in — 1C is told "no connection" by
/// the add-in class, and nothing was sent —, the calls in hand get their answers, and the state
/// file is written once more. The listener's address was checked when it was bound.
pub fn serve(engine: &Arc<Engine>, listener: TcpListener, stop: &StopSignal) {
    let open = Arc::new(AtomicUsize::new(0));
    let closed = Arc::new(AtomicBool::new(false));
    if let Ok(address) = listener.local_addr() {
        let (stop, closed) = (stop.clone(), Arc::clone(&closed));
        // `accept` waits for a connection, not for a stop: the stop makes one.
        let _ = std::thread::Builder::new().spawn(move || {
            stop.wait();
            while !closed.load(Ordering::SeqCst) {
                let _ = TcpStream::connect_timeout(&address, Duration::from_secs(1));
                std::thread::sleep(Duration::from_millis(50));
            }
        });
    }
    for stream in listener.incoming() {
        if let Ok(mut stream) = stream {
            if let Some(connection) = Connection::begin(&open) {
                let engine = Arc::clone(engine);
                let _ = std::thread::Builder::new().spawn(move || {
                    let _until_answered = connection;
                    one_request(&engine, &mut stream);
                });
            } else {
                let _ = respond(&mut stream, 503, &json!({"error": "too many connections"}));
            }
        }
        if stop.is_requested() {
            break;
        }
    }
    closed.store(true, Ordering::SeqCst);
    drop(listener);
    let until = Instant::now() + stops_within(engine.timing.budget);
    while open.load(Ordering::SeqCst) > 0 && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(20));
    }
    engine.save_at_the_end();
}

/// Answer 1C with `settings` until `stop` is asked for; `say` is told what a console shows.
/// `Err`: it could not begin.
pub fn answer_until(settings: &Settings, stop: &StopSignal, say: &Say) -> Result<(), String> {
    // The address first: a second service on it must not touch the first one's state file.
    let listener =
        TcpListener::bind(settings.listen).map_err(|e| format!("{}: {e}", settings.listen))?;
    let heartbeat = match settings.heartbeat_dir.as_deref() {
        None => None,
        Some(dir) => Some(
            Heartbeat::of_component(ANSWER_COMPONENT, dir, heartbeat::DEFAULT_DETAIL)
                .map_err(|e| format!("--heartbeat-dir {}: {e}", dir.display()))?,
        ),
    };
    let engine = Engine::new(settings)?
        .saying(Arc::clone(say))
        .beating(heartbeat.clone());
    let address = listener.local_addr().map_err(|e| e.to_string())?;
    say(&format!("ANSWERING on http://{address}"));
    let printing = &settings.printing;
    let printers = &printing.printer_by_register;
    let prints = printing.url.is_some() || printing.session_base_port.is_some();
    if prints && !printers.is_empty() {
        let named: Vec<String> = printers.iter().map(|(r, p)| format!("{r}={p}")).collect();
        say(&format!("PRINTING {}", named.join(" ")));
    } else {
        say("PRINTING nothing (it takes --print-url and --printer-map)");
    }
    // A heartbeat that cannot be written is counted, and holds nothing up.
    let ticker = heartbeat.as_ref().map(|beat| {
        beat.install_panic_hook();
        let _ = beat.write();
        beat.tick_every(heartbeat::EVERY)
    });
    serve(&Arc::new(engine), listener, stop);
    drop(ticker);
    if let Some(beat) = &heartbeat {
        beat.stop();
    }
    Ok(())
}

/// What the Windows service does while it runs ([`crate::service`], `--answer`): answer until
/// `stop`. Returns the exit code the service manager records.
pub fn serve_as_service(
    name: &str,
    settings: Result<Settings, String>,
    stop: &StopSignal,
    say: &Say,
) -> u32 {
    let settings = match settings {
        Ok(settings) => settings,
        Err(message) => {
            say(&service_refused(name, "answer", &message));
            return EXIT_REFUSED;
        }
    };
    say(&format!(
        "service {name} started: gateway {}, state {}, journal {}; build {} {}",
        settings.gateway,
        settings.state.display(),
        settings.journal_dir.display(),
        crate::build_info::VERSION,
        crate::build_info::TARGET,
    ));
    let code = match answer_until(&settings, stop, say) {
        Ok(()) => 0,
        Err(why) => {
            say(&why);
            EXIT_NOT_STARTED
        }
    };
    say(&format!("service {name} stopped (exit code {code})"));
    code
}

fn one_request(engine: &Engine, stream: &mut TcpStream) {
    let _ = stream.set_read_timeout(Some(REQUEST_WITHIN));
    let _ = stream.set_write_timeout(Some(REQUEST_WITHIN));
    let request = match read_request(stream) {
        Ok(request) => request,
        Err((status, why)) => {
            let _ = respond(stream, status, &json!({"error": why}));
            return;
        }
    };
    match (request.method.as_str(), request.path.as_str()) {
        ("GET", "/v1/addin/state") => {
            let _ = respond(stream, 200, &engine.state_view());
        }
        // A web page open on this PC can send a form or a text here, not JSON.
        ("POST", "/v1/addin/call" | "/v1/addin/pending") if !request.json => {
            let why = json!({"error": "Content-Type must be application/json"});
            let _ = respond(stream, 415, &why);
        }
        ("POST", "/v1/addin/pending") => {
            let done = serde_json::from_slice::<Order>(&request.body)
                .map_err(|_| (400, "not an order"))
                .and_then(|order| engine.order(&order));
            let _ = match done {
                Ok(body) => respond(stream, 200, &body),
                Err((status, why)) => respond(stream, status, &json!({"error": why})),
            };
        }
        ("POST", "/v1/addin/call") => {
            let answered = serde_json::from_slice::<Call>(&request.body)
                .map_err(|_| "not a call")
                .and_then(|call| engine.call(&call));
            match answered {
                Err(why) => {
                    let _ = respond(stream, 400, &json!({"error": why}));
                }
                Ok(answered) => {
                    let told = !has_gone(stream) && respond(stream, 200, &answered.body).is_ok();
                    if !told {
                        engine.not_delivered(answered);
                    }
                }
            }
        }
        _ => {
            let _ = respond(stream, 404, &json!({"error": "no such route"}));
        }
    }
}

/// Has the caller closed the connection without waiting for the answer?
fn has_gone(stream: &TcpStream) -> bool {
    if stream.set_nonblocking(true).is_err() {
        return true;
    }
    let mut byte = [0u8; 1];
    let gone = match stream.peek(&mut byte) {
        Ok(0) => true,
        Ok(_) => false,
        Err(e) => e.kind() != std::io::ErrorKind::WouldBlock,
    };
    stream.set_nonblocking(false).is_err() || gone
}

struct Request {
    method: String,
    path: String,
    json: bool,
    body: Vec<u8>,
}

fn read_request(stream: &mut TcpStream) -> Result<Request, (u16, &'static str)> {
    const BROKEN: (u16, &str) = (400, "the request could not be read");
    let mut bytes = Vec::new();
    let mut buffer = [0u8; 8192];
    let head_end = loop {
        if let Some(at) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
            break at;
        }
        if bytes.len() > HEAD_MAX {
            return Err((431, "the request's head is too long"));
        }
        let read = stream.read(&mut buffer).map_err(|_| BROKEN)?;
        if read == 0 {
            return Err(BROKEN);
        }
        bytes.extend_from_slice(&buffer[..read]);
    };
    let head = String::from_utf8_lossy(&bytes[..head_end]).into_owned();
    let mut lines = head.split("\r\n");
    let mut first = lines.next().unwrap_or("").split(' ');
    let (method, target) = (first.next().unwrap_or(""), first.next().unwrap_or(""));
    let mut length: Option<usize> = None;
    let (mut json, mut host, mut waits) = (false, String::new(), false);
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            return Err(BROKEN);
        };
        let value = value.trim().to_ascii_lowercase();
        match name.to_ascii_lowercase().as_str() {
            "content-length" => length = Some(value.parse().map_err(|_| BROKEN)?),
            "transfer-encoding" => return Err((411, "send the body with a Content-Length")),
            "content-type" => {
                json = value.split(';').next().map(str::trim) == Some("application/json");
            }
            "host" => host = value,
            "expect" => waits = value == "100-continue",
            _ => {}
        }
    }
    // A web site whose name was made to point at this PC is not this PC.
    let named = host
        .rsplit_once(':')
        .map_or(host.as_str(), |(name, _)| name);
    let numbered = named.parse::<std::net::Ipv4Addr>();
    if !(named == "localhost" || named == "[::1]" || numbered.is_ok_and(|ip| ip.is_loopback())) {
        return Err((403, "this service answers only to its loopback address"));
    }
    let length = length.unwrap_or(0);
    if length > BODY_MAX {
        return Err((413, "the call is too long"));
    }
    let mut body = bytes.split_off(head_end + 4);
    if waits && body.len() < length {
        stream
            .write_all(b"HTTP/1.1 100 Continue\r\n\r\n")
            .map_err(|_| BROKEN)?;
    }
    while body.len() < length {
        let read = stream.read(&mut buffer).map_err(|_| BROKEN)?;
        if read == 0 {
            return Err(BROKEN);
        }
        body.extend_from_slice(&buffer[..read]);
    }
    body.truncate(length);
    Ok(Request {
        method: method.to_owned(),
        path: target.split('?').next().unwrap_or("").to_owned(),
        json,
        body,
    })
}

fn respond(stream: &mut TcpStream, status: u16, body: &Value) -> std::io::Result<()> {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        409 => "Conflict",
        411 => "Length Required",
        413 => "Payload Too Large",
        415 => "Unsupported Media Type",
        431 => "Request Header Fields Too Large",
        _ => "Service Unavailable",
    };
    let body = body.to_string();
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json; charset=utf-8\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(body.as_bytes())?;
    stream.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_document_has_its_time_even_after_an_earlier_one_was_asked_about() {
        for seconds in [MIN_BUDGET_SECS, DEFAULT_BUDGET_SECS, MAX_BUDGET_SECS] {
            let timing = Timing::of(Duration::from_secs(seconds));
            let questions = timing.budget - timing.lock - timing.tail;
            // Half for the earlier one, half of the rest for its paper.
            assert!(questions / 4 > timing.least, "{seconds}");
        }
        // The add-in class waits 330 s.
        const { assert!(MAX_BUDGET_SECS + 30 <= 330) };
    }

    #[test]
    fn only_a_loopback_address_is_listened_on() {
        assert!(loopback(DEFAULT_LISTEN).is_ok());
        assert!(loopback("[::1]:18090").is_ok());
        for other in [
            "0.0.0.0:18090",
            "192.168.0.7:18090",
            "[::]:18090",
            "127.0.0.1",
            "localhost:18090",
        ] {
            assert!(loopback(other).is_err(), "{other}");
        }
    }
}
