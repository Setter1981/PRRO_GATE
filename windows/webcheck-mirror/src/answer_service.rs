//! `prro-webcheck-mirror answer`: the service the add-in class asks instead of WebCheck
//! (`windows/webcheck-tee`, `AddInMode` = `answer`). One call of 1C is one
//! `POST /v1/addin/call`; the reply itself is built by [`crate::answer`].
//!
//! What this half is for is a document whose outcome is not known. Three rules:
//!
//! * **Remembered before it is sent.** The command, whole and with its key, is in the state file
//!   before the gateway sees it, and leaves the file only when the gateway has said what became
//!   of it. A service killed at any moment asks about it after its start.
//! * **Asked about under its own key, never made anew.** While a register has such a document,
//!   every later call for it asks the gateway with the SAME command and key first. (The gateway
//!   has no question "what became of key K": the command is sent again and the gateway replays
//!   its answer. A command that had never reached it is then a first one.)
//! * **An issued document 1C was not told of is not lost.** It answers the same document asked
//!   again; or, when another one is asked, it becomes an orphan: kept, listed, journalled.
//!
//! With `--print-url` an issued document is also handed to the print service
//! ([`crate::printing`]). Nothing that becomes of the paper changes the answer to 1C: a failure
//! is journalled and listed, no more.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::answer::{
    self, error, number, plan, redacted, register_set, same_document, text_of, wants_paper, Asked,
    Document, Fault, GatewayAnswer, Reply, Seen, SessionView, Status, METHODS,
    PREVIOUS_IN_PROGRESS, UNKNOWN_OUTCOME,
};
use crate::heartbeat::rfc3339_utc;
use crate::printing::{self, Paper, Printer};
use crate::run::{busy_wait, is_gateway_busy};
use crate::translate::{Config, ADD_IN_CALL};

/// Where the add-in class looks for the service unless it is told another address.
pub const DEFAULT_LISTEN: &str = "127.0.0.1:18090";
/// `--answer-wait`: how long a document that is still in progress is asked about.
pub const DEFAULT_WAIT_SECS: u64 = 120;
/// The longest `--answer-wait`: the add-in class gives a call up after
/// `AnswerClient.TimeoutMilliseconds`, and must not before the service has answered. The longest
/// call: the register's lock 10 s, the question about an earlier document 40, this wait and
/// a last question 185, the status 10, two hand-offs to the print service and a reprint asked
/// of the gateway 30.
pub const MAX_WAIT_SECS: u64 = 180;

/// The verb an orphan document is journalled under (no call of 1C's).
pub const ORPHAN_VERB: &str = "Answer.Orphan";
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
    pub gateway: String,
    /// The gateway's register → its own address (`--gateway-map`).
    pub gateway_by_register: BTreeMap<String, String>,
    pub config: Config,
    pub state: PathBuf,
    /// The folder of the journal's daily files.
    pub journal_dir: PathBuf,
    pub timing: Timing,
    pub printing: printing::Settings,
}

/// How long things are waited for.
#[derive(Debug, Clone, Copy)]
pub struct Timing {
    /// A document still in progress (202), all in all.
    pub wait: Duration,
    /// Between two questions about it.
    pub poll: Duration,
    /// A gateway that says "come back" (it is being updated or started).
    pub busy: Duration,
    /// The one question about an earlier document.
    pub ask: Duration,
    /// A status or a width.
    pub read: Duration,
    /// Another call's document on the same register.
    pub lock: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            wait: Duration::from_secs(DEFAULT_WAIT_SECS),
            poll: Duration::from_secs(1),
            busy: Duration::from_secs(15),
            ask: Duration::from_secs(30),
            read: Duration::from_secs(10),
            lock: Duration::from_secs(10),
        }
    }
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
    kind: String,
    at: String,
    /// The gateway's command, whole: asking about it is sending it again.
    command: Value,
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

/// A document the cash program does not know of.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Orphan {
    key: String,
    register: String,
    kind: String,
    /// When it was sent, and when it was found.
    at: String,
    found_at: String,
    /// `issued`; or `unknown`: the gateway cannot say (it needs a person's look).
    outcome: String,
    #[serde(default)]
    fiscal_id: String,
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

    /// Written beside and renamed over: a reader sees the old file or the new one.
    fn save(&self, path: &Path) -> std::io::Result<()> {
        let mut temporary = path.as_os_str().to_owned();
        temporary.push(".tmp");
        let temporary = PathBuf::from(temporary);
        let mut file = std::fs::File::create(&temporary)?;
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
            found_at: now(),
            outcome: outcome.to_owned(),
            fiscal_id: fiscal_id.to_owned(),
        };
        self.orphans.push(orphan.clone());
        if self.orphans.len() > ORPHANS_KEPT {
            self.orphans.remove(0);
        }
        orphan
    }
}

/// A line for whoever watches the console. One that cannot be printed is lost: `println!` would
/// end the thread, and with it the answer to 1C.
fn say(line: &str) {
    let _ = writeln!(std::io::stdout(), "{line}");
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

/// What the call before a new document found out about the register's earlier one.
enum Earlier {
    /// Nothing stands in the way.
    None,
    /// It is the very document asked now, and it was issued.
    Same(Document, Option<Paper>),
    /// It is the very document asked now, and the gateway cannot say what became of it.
    SameUnclear(Fault),
    StillUnknown,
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
    state_path: PathBuf,
    journal_dir: PathBuf,
    state: Mutex<State>,
    /// Add-in object → its last error. Not kept over a restart.
    errors: Mutex<BTreeMap<String, Fault>>,
    /// 1C's register → taken while a document of it is dealt with.
    registers: Mutex<BTreeMap<String, Arc<Mutex<()>>>>,
    journal: Mutex<()>,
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
            state_path: settings.state.clone(),
            journal_dir: settings.journal_dir.clone(),
            state: Mutex::new(state),
            errors: Mutex::default(),
            registers: Mutex::default(),
            journal: Mutex::default(),
        })
    }

    /// Answer one call: the reply is in the journal, and what must outlive this process is in
    /// the state file, before it is returned.
    pub fn call(&self, call: &Call) -> Result<Answered, &'static str> {
        call.check()?;
        let started = Instant::now();
        let started_at = SystemTime::now();
        let (reply, told) = self.reply(call);
        if let Some(fault) = &reply.error {
            let mut errors = locked(&self.errors);
            if errors.len() >= SESSIONS_KEPT {
                errors.clear();
            }
            errors.insert(call.session.clone(), fault.clone());
        }
        let elapsed = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.journal_call(call, &reply, started_at, elapsed);
        // Neither texts nor values: a text may name a cashier.
        say(&json!({
            "ts": now(), "session": call.session, "n": call.n, "method": call.method,
            "ok": reply.error.is_none(), "error": reply.error.as_ref().map(|e| e.code),
            "ms": elapsed,
        })
        .to_string());
        Ok(Answered {
            body: json!({
                "v": VERSION, "ret": reply.ret, "params": reply.params, "error": reply.error,
            }),
            told,
        })
    }

    fn reply(&self, call: &Call) -> (Reply, Option<Pending>) {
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
            | number::GET_LINE_LENGTH => self.read(call.method, &session),
            number::OPEN_SHIFT
            | number::CLOSE_SHIFT
            | number::CASH_IN_OUT
            | number::PROCESS_CHECK => match self.registers_of(&session) {
                Err(fault) => refused(fault),
                Ok((register, gateway_register)) => {
                    let dealt = self.document(call, &register);
                    let status = matches!(dealt.answer, GatewayAnswer::Issued(_))
                        .then(|| self.status(&gateway_register).ok())
                        .flatten();
                    if let Some(entry) = &dealt.told {
                        self.print_document(entry, dealt.paper);
                    }
                    told = dealt.told;
                    Seen {
                        answer: dealt.answer,
                        status,
                        width: None,
                    }
                }
            },
            number::PRINT_X_REPORT => self.x_report(call, &session),
            number::PRINT_BY_CHECK_FN => self.print_again(call, &session),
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
        match state.save(&self.state_path) {
            Ok(()) => true,
            Err(e) => {
                say(&format!("{}: {e}", self.state_path.display()));
                false
            }
        }
    }

    // ── reads ───────────────────────────────────────────────────────────────

    fn read(&self, method: u32, session: &SessionView) -> Seen {
        let (register, gateway_register) = match self.registers_of(session) {
            Ok(registers) => registers,
            Err(fault) => return refused(fault),
        };
        self.ask_earlier_if_free(&register);
        if method == number::GET_LINE_LENGTH {
            return Seen {
                width: self.width(&gateway_register),
                ..Seen::default()
            };
        }
        match self.status(&gateway_register) {
            Ok(status) => Seen {
                status: Some(status),
                ..Seen::default()
            },
            Err(fault) => refused(fault),
        }
    }

    fn status(&self, gateway_register: &str) -> Result<Status, Fault> {
        let path = format!("/v1/status/{}", in_a_path(gateway_register));
        match self.link.get(gateway_register, &path, self.timing.read) {
            Ok((200, body)) => Status::of_answer(&body).ok_or_else(Fault::no_answer),
            Ok((_, body)) => Err(gateway_fault(&body).unwrap_or_else(Fault::no_answer)),
            Err(()) => Err(Fault::no_answer()),
        }
    }

    /// The register's paper width. The gateway tells it only with something to print: the last
    /// document, else the last Z (a register's last document may have no printed form).
    fn width(&self, gateway_register: &str) -> Option<u32> {
        ["last=1", "last_z=1"].iter().find_map(|what| {
            let path = format!("/v1/print/{}?{what}", in_a_path(gateway_register));
            let (_, body) = self
                .link
                .get(gateway_register, &path, self.timing.read)
                .ok()?;
            body["print"]["width_chars"]
                .as_u64()
                .and_then(|width| u32::try_from(width).ok())
                .filter(|width| *width > 0)
        })
    }

    fn x_report(&self, call: &Call, session: &SessionView) -> Seen {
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
        self.ask_earlier_if_free(&register);
        let command = match self.plan(call, &register) {
            Ok(command) => command,
            Err(fault) => return refused(fault),
        };
        // Not a document: a lost X leaves nothing to ask about.
        let wait = self.timing.busy;
        let answer = match self.settle(&command, false, wait, self.timing.ask) {
            Outcome::Issued(report, paper) => {
                if let Some(paper) = paper {
                    // It has no id of the gateway's: it is this call's, as its key is.
                    let id = command["idempotency_key"].as_str().unwrap_or("");
                    // What became of the paper is journalled there.
                    let _ = self.put_on_paper(&register, self.ts_session_of(call), id, id, paper);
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
    fn print_document(&self, entry: &Pending, paper: Option<Paper>) {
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
            self.print_block(gateway_register, "doc", id)
                .map_err(|refusal| {
                    refusal.map_or_else(
                        || printing::reason::NO_PRINT_BLOCK.to_owned(),
                        |(code, _)| code,
                    )
                })
                .and_then(|body| printing::paper(&body))
        });
        let _ = self.put_on_paper(&entry.register, entry.ts_session, id, id, paper);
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
    ) -> Result<(), String> {
        let Some(printer) = &self.printer else {
            return Ok(());
        };
        let Some(name) = printer.name_of(register) else {
            return Ok(());
        };
        let printed = paper.and_then(|items| printer.hand_off(name, ts_session, job_id, items));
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
        self.append(&json!({
            "v": crate::spool::FORMAT_VERSION, "ts": failure.at, "pid": std::process::id(), "n": 0,
            "verb": NOT_PRINTED_VERB,
            "args": [failure.register, failure.document_id, failure.code],
            "ret": null, "error": null, "elapsed_ms": 0,
        }));
        say(&format!(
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
        match self.link.get(gateway_register, &path, self.timing.read) {
            Ok((200, body)) => Ok(body),
            Ok((_, body)) => Err(body["error_code"].as_str().map(|code| {
                let message = body["error_message"].as_str().unwrap_or("");
                (code.to_owned(), message.to_owned())
            })),
            Err(()) => Err(None),
        }
    }

    /// `PrintByCheckFn`: one more copy of a receipt, by the fiscal number the call names.
    fn print_again(&self, call: &Call, session: &SessionView) -> Seen {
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
        let body = match self.print_block(&gateway_register, "number", &number) {
            Ok(body) => body,
            Err(Some((code, _))) if code == "DOCUMENT_NOT_FOUND" => {
                return other("Чека з таким номером немає (DOCUMENT_NOT_FOUND)");
            }
            Err(Some((code, message))) => return refused(Fault::of_gateway(&code, &message)),
            Err(None) => return refused(Fault::no_answer()),
        };
        // The gateway does not name the document's id here; its fiscal number names it as well.
        let document = body["print"]["fiscal_id"].as_str().unwrap_or(&number);
        let seconds = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |since| since.as_secs());
        let job = format!("{document}-r{seconds}");
        let ts_session = self.ts_session_of(call);
        let paper = printing::paper(&body);
        match self.put_on_paper(&register, ts_session, document, &job, paper) {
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
    fn document(&self, call: &Call, register: &str) -> Dealt {
        let refuse = Dealt::refused;
        let lock = self.register_lock(register);
        let until = Instant::now() + self.timing.lock;
        let _taken = loop {
            if let Some(guard) = try_locked(&lock) {
                break guard;
            }
            if Instant::now() >= until {
                return refuse(Fault::new(error::OTHER, PREVIOUS_IN_PROGRESS));
            }
            std::thread::sleep(Duration::from_millis(50));
        };

        let command = match self.plan(call, register) {
            Ok(command) => command,
            Err(fault) => {
                self.ask_earlier(register, None);
                return refuse(fault);
            }
        };
        let mut entry = Pending {
            key: command["idempotency_key"].as_str().unwrap_or("").to_owned(),
            register: register.to_owned(),
            kind: command["command_type"].as_str().unwrap_or("").to_owned(),
            at: now(),
            command,
            issued: None,
            paper: wants_paper(call.method, &call.params),
            ts_session: self.ts_session_of(call),
        };
        match self.ask_earlier(register, Some(&entry.command)) {
            Earlier::None => {}
            Earlier::Same(document, paper) => {
                entry.issued = Some(document.clone());
                return Dealt {
                    answer: GatewayAnswer::Issued(document),
                    told: Some(entry),
                    paper,
                };
            }
            Earlier::SameUnclear(fault) => return refuse(fault),
            Earlier::StillUnknown => {
                return refuse(Fault::new(error::OTHER, PREVIOUS_IN_PROGRESS));
            }
        }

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
        match self.settle(&entry.command, false, self.timing.wait, self.timing.wait) {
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
            Outcome::Unknown => refuse(Fault::new(error::OTHER, UNKNOWN_OUTCOME)),
            Outcome::Unclear(fault) => {
                self.orphan(&entry, "unknown", "");
                refuse(fault)
            }
        }
    }

    /// Before a read: ask about the register's earlier document, unless a document of it is
    /// being dealt with right now.
    fn ask_earlier_if_free(&self, register: &str) {
        let lock = self.register_lock(register);
        let taken = try_locked(&lock);
        if taken.is_some() {
            self.ask_earlier(register, None);
        }
    }

    /// Ask what became of the register's document without a known outcome, if there is one.
    /// `new`: the document asked now; `None` for a call that makes none — an issued document
    /// then waits for the next one, which decides whether it is the same.
    ///
    /// One found issued here is printed here, unless it is the one asked now: that call prints
    /// its document itself.
    fn ask_earlier(&self, register: &str, new: Option<&Value>) -> Earlier {
        let Some(entry) = locked(&self.state).pending.get(register).cloned() else {
            return Earlier::None;
        };
        let outcome = match &entry.issued {
            Some(document) => Outcome::Issued(document.clone(), None),
            None => self.settle(&entry.command, true, Duration::ZERO, self.timing.ask),
        };
        let same = new.is_some_and(|new| same_document(new, &entry.command));
        match outcome {
            Outcome::Unknown => Earlier::StillUnknown,
            Outcome::NotIssued(_) => {
                let mut state = locked(&self.state);
                state.pending.remove(register);
                self.save(&state);
                Earlier::None
            }
            Outcome::Unclear(fault) => {
                self.orphan(&entry, "unknown", "");
                if same {
                    Earlier::SameUnclear(fault)
                } else {
                    Earlier::None
                }
            }
            Outcome::Issued(document, paper) => {
                if new.is_some() && !same {
                    self.orphan(&entry, "issued", &document.fiscal_id);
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
                    return Earlier::Same(document, paper);
                }
                // Without its paper it had been found issued, and printed, before.
                if paper.is_some() {
                    let found = Pending {
                        issued: Some(document),
                        ..entry
                    };
                    self.print_document(&found, paper);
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
        say(&format!(
            "ORPHAN {} {} key {}: the cash program does not know of it",
            orphan.outcome, orphan.kind, orphan.key
        ));
    }

    /// The answer that told 1C of an issued document did not reach it (it had gone): the
    /// document is back among those 1C has not been told of.
    pub fn not_delivered(&self, answered: Answered) {
        let Some(entry) = answered.told else { return };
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
            self.orphan(&entry, "issued", fiscal_id);
        }
    }

    /// Send `command` and find out what became of it, within `wait`. `sent_before`: the gateway
    /// may have it already, so "not reached now" and some refusals prove nothing.
    fn settle(
        &self,
        command: &Value,
        sent_before: bool,
        wait: Duration,
        answer_within: Duration,
    ) -> Outcome {
        let started = Instant::now();
        let mut in_doubt = sent_before;
        let mut busy_since: Option<Instant> = None;
        // The gateway's first HTTP 500: the reason, should asking again only say "rejected".
        let mut broke: Option<Fault> = None;
        let mut broke_times = 0;
        loop {
            let left = wait.saturating_sub(started.elapsed());
            let timeout = if started.elapsed() < self.timing.poll {
                answer_within
            } else {
                left.max(Duration::from_secs(5))
            };
            let reply = match self.link.post(command, timeout) {
                Posted::Answer(reply) => reply,
                Posted::NotSent if in_doubt => return Outcome::Unknown,
                Posted::NotSent => return Outcome::NotIssued(Fault::no_answer()),
                Posted::Lost => return Outcome::Unknown,
            };
            let waited = started.elapsed();
            if reply.status == 202 {
                in_doubt = true;
                if waited + self.timing.poll >= wait {
                    return Outcome::Unknown;
                }
                std::thread::sleep(self.timing.poll);
                continue;
            }
            if is_gateway_busy(&reply) {
                let since = *busy_since.get_or_insert_with(Instant::now);
                let allowed = self.timing.busy.min(wait);
                if since.elapsed() >= allowed {
                    return if in_doubt {
                        Outcome::Unknown
                    } else {
                        Outcome::NotIssued(
                            gateway_fault(&reply.body).unwrap_or_else(Fault::no_answer),
                        )
                    };
                }
                let pause = busy_wait(reply.retry_after.as_deref())
                    .min(allowed.saturating_sub(since.elapsed()));
                std::thread::sleep(pause);
                continue;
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
                if broke_times < 3 {
                    std::thread::sleep(self.timing.poll);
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
            say(&format!("{}: {e}", path.display()));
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
        let pending: Vec<Value> = state
            .pending
            .values()
            .map(|p| {
                json!({
                    "key": p.key, "register": p.register, "kind": p.kind, "at": p.at,
                    "outcome": if p.issued.is_some() { "issued" } else { "unknown" },
                    "fiscal_id": p.issued.as_ref().map(|d| &d.fiscal_id),
                })
            })
            .collect();
        let not_printed: Vec<&NotPrinted> = state.not_printed.values().flatten().collect();
        json!({
            "v": VERSION, "version": crate::build_info::VERSION,
            "sessions": sessions, "pending": pending, "orphans": state.orphans,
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

/// Serve until the process ends. The address was checked when `listener` was bound.
pub fn serve(engine: &Arc<Engine>, listener: &TcpListener) {
    let open = Arc::new(AtomicUsize::new(0));
    for stream in listener.incoming() {
        let Ok(mut stream) = stream else { continue };
        if open.fetch_add(1, Ordering::SeqCst) >= CONNECTIONS_MAX {
            open.fetch_sub(1, Ordering::SeqCst);
            let _ = respond(&mut stream, 503, &json!({"error": "too many connections"}));
            continue;
        }
        let engine = Arc::clone(engine);
        let done = Arc::clone(&open);
        let started = std::thread::Builder::new().spawn(move || {
            one_request(&engine, &mut stream);
            done.fetch_sub(1, Ordering::SeqCst);
        });
        if started.is_err() {
            open.fetch_sub(1, Ordering::SeqCst);
        }
    }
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
        ("POST", "/v1/addin/call") => {
            // A web page open on this PC can send a form or a text here, not this.
            if !request.json {
                let why = json!({"error": "Content-Type must be application/json"});
                let _ = respond(stream, 415, &why);
                return;
            }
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
