//! Sending: each recorded WebCheck call that translates into gateway commands is POSTed to the
//! gateway, and what the gateway answered is written to a journal next to what WebCheck did.
//!
//! The rules that make this safe to stop, restart and repeat:
//!
//! * **Order is kept.** Calls are sent in the order they were recorded; a call the gateway
//!   could not be reached for stops the run — the next call is never sent ahead of it (a
//!   receipt must not overtake its shift open).
//! * **A call is sent under a key derived from the recording** (`wcmirror:<ts>:<pid>:<n>`), so
//!   sending the same spool line again makes the gateway replay its own answer instead of
//!   issuing a second document. Nothing here ever invents a new key for a call it has sent.
//! * **Progress is remembered** in a state file (how many lines of each spool file are done,
//!   and who has the shift open), written after every call.
//! * **Only complete lines are read.** A last line without its line end is the tee in the
//!   middle of a write; it is left for the next pass.
//!
//! The gateway's refusal of a call WebCheck accepted is not an error of the run — it is the
//! result the run exists to find, and goes to the journal as a divergence. The gateway's "come
//! back" ([`is_gateway_busy`]) is not a refusal: it is waited for, and the same command is sent
//! again.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::heartbeat::{counter, kind, Detail, Heartbeat, DEFAULT_DETAIL, TRANSLATION_GAP_CODES};
use crate::server::is_server;
use crate::spool::{self, SpoolCall, SpoolError};
use crate::translate::{
    label, translate, webcheck_call, AwaitedNumber, Config, Outcome, ServerEntrance, Session, Step,
};

/// What the gateway answered to one POST.
#[derive(Debug, Clone, PartialEq)]
pub struct Reply {
    pub status: u16,
    pub body: Value,
    /// Its `Retry-After` header as sent, if it had one — read only when the gateway says "come
    /// back" ([`is_gateway_busy`]).
    pub retry_after: Option<String>,
}

/// The gateway's ingress, as the runner sees it.
pub trait Gateway {
    /// POST one command. `Err` = the gateway could not be reached or did not answer with
    /// JSON — NOT a refusal (a refusal is a `Reply` with `ok: false`).
    fn post(&mut self, command: &Value) -> Result<Reply, String>;

    /// Wait `pause` after the gateway said "come back" ([`is_gateway_busy`]), before the same
    /// command is sent again. `false`: the wait was cut short because `stop_requested` answered
    /// `true`. The real gateway sleeps ([`sleep_unless_stopped`]); a stand-in may only note it.
    fn wait_busy(&mut self, pause: Duration, stop_requested: &dyn Fn() -> bool) -> bool {
        sleep_unless_stopped(pause, stop_requested)
    }
}

/// The two codes with which the gateway says "come back": answered `503` with a `Retry-After`
/// on every route while it installs a new version of itself (`GATEWAY_UPDATING`) and while a
/// new process of it starts (`GATEWAY_STARTING`). Nothing was recorded for such a request; the
/// client sends the SAME request with the SAME key again. They are the ingress contract's
/// constants (`rust/prro-ingress-contract`: `GATEWAY_UPDATING`, `GATEWAY_STARTING`), written
/// out here: this rig does not depend on that crate.
pub const GATEWAY_BUSY_CODES: [&str; 2] = ["GATEWAY_UPDATING", "GATEWAY_STARTING"];
/// The wait after a "come back" without a `Retry-After` that is a whole number of seconds.
pub const BUSY_WAIT_DEFAULT: Duration = Duration::from_secs(5);
/// The shortest wait a `Retry-After` gives, in seconds: never a busy loop.
pub const BUSY_WAIT_MIN_SECS: u64 = 1;
/// The longest wait a `Retry-After` gives, in seconds: the gateway is asked again at least
/// once a minute.
pub const BUSY_WAIT_MAX_SECS: u64 = 60;
/// How long ONE command waits, in all, for a gateway that keeps saying "come back". An install
/// takes 10–40 s; a failed one with its rollback a few minutes. Past this the command is treated
/// as unanswered: the run stops there, its line is not done, the next run sends it again.
pub const BUSY_WAIT_CAP: Duration = Duration::from_secs(10 * 60);

/// Whether `reply` is the gateway's "come back" — HTTP `503` with one of
/// [`GATEWAY_BUSY_CODES`] — and so NOT its answer to the command. Any other 503 and any other
/// 5xx is an answer, journalled as before.
pub fn is_gateway_busy(reply: &Reply) -> bool {
    reply.status == 503
        && reply.body["error_code"]
            .as_str()
            .is_some_and(|code| GATEWAY_BUSY_CODES.contains(&code))
}

/// Whether `reply` says the request's document waits for a person's ruling (HTTP `202`
/// `AWAITS_OPERATOR_RULING`): an answer. Unlike `IN_PROGRESS`, asking again does not settle it.
pub fn awaits_a_person(reply: &Reply) -> bool {
    reply.status == 202 && reply.body["error_code"] == json!("AWAITS_OPERATOR_RULING")
}

/// The wait the gateway asked for: its `Retry-After` in whole seconds, within
/// [`BUSY_WAIT_MIN_SECS`]..=[`BUSY_WAIT_MAX_SECS`]; [`BUSY_WAIT_DEFAULT`] without one, or with
/// one that is not a number of seconds.
pub fn busy_wait(retry_after: Option<&str>) -> Duration {
    retry_after
        .and_then(|text| text.trim().parse::<u64>().ok())
        .map_or(BUSY_WAIT_DEFAULT, |seconds| {
            Duration::from_secs(seconds.clamp(BUSY_WAIT_MIN_SECS, BUSY_WAIT_MAX_SECS))
        })
}

/// Sleep `pause`, asking `stop_requested` at least every 100 ms: `false` as soon as it answers
/// `true` (the rest of the pause is not slept), `true` once the whole pause has passed.
pub fn sleep_unless_stopped(pause: Duration, stop_requested: &dyn Fn() -> bool) -> bool {
    let deadline = Instant::now() + pause;
    loop {
        if stop_requested() {
            return false;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return true;
        }
        std::thread::sleep(left.min(Duration::from_millis(100)));
    }
}

/// Why a command has no answer to journal.
enum Unanswered {
    /// No answer after every retry, still in progress, or "come back" past [`BUSY_WAIT_CAP`]:
    /// the run stops there.
    Gateway(String),
    /// A stop was asked for while the mirror waited for the gateway to come back.
    StopRequested,
}

/// How often an unanswered or still-in-progress command is asked again (always the same
/// command, the same key).
#[derive(Debug, Clone, Copy)]
pub struct Retry {
    pub attempts: u32,
    pub pause: std::time::Duration,
}

impl Default for Retry {
    fn default() -> Self {
        Self {
            attempts: 5,
            pause: std::time::Duration::from_secs(2),
        }
    }
}

/// What is remembered between runs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct State {
    /// Spool file name → number of its lines already dealt with.
    #[serde(default)]
    pub done: BTreeMap<String, u64>,
    /// Production fiscal number → cashier of the open shift (see `translate::Session`).
    #[serde(default)]
    pub cashier_by_fn: BTreeMap<String, String>,
    /// WebCheck's fiscal number of a receipt → the gateway's (see `translate::Session`).
    #[serde(default)]
    pub fiscal_ids: Vec<(String, String)>,
    /// Process id → gateway fiscal number still waiting for WebCheck's.
    #[serde(default)]
    pub awaiting_check_id: BTreeMap<u32, String>,
    /// The same for the server entrance, by WebCheck register (see `translate::Session`). Not in
    /// a state file written before that entrance was mirrored.
    #[serde(default)]
    pub awaiting_by_register: BTreeMap<String, AwaitedNumber>,
}

/// Why a run stopped before the end of the spool.
#[derive(Debug)]
pub enum Stop {
    /// The gateway did not answer a command after every retry. Nothing after it was sent.
    GatewayUnreachable { call: String, reason: String },
    /// A spool written by a newer tee.
    Spool {
        file: String,
        line: u64,
        error: SpoolError,
    },
    /// A file could not be read or written.
    Io { path: PathBuf, reason: String },
}

impl std::fmt::Display for Stop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::GatewayUnreachable { call, reason } => write!(
                f,
                "the gateway did not answer for call {call}: {reason} — stopped; nothing after it was sent"
            ),
            Self::Spool { file, line, error } => write!(f, "{file}:{line}: {error}"),
            Self::Io { path, reason } => write!(f, "{}: {reason}", path.display()),
        }
    }
}

/// Counts of one pass.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Counts {
    /// Calls the gateway accepted, every step.
    pub matched: u64,
    /// Calls WebCheck accepted and the gateway refused at some step.
    pub diverged: u64,
    /// Rehearsal only (`Config::include_refused`): calls WebCheck refused that were sent to the
    /// gateway anyway. Whatever the gateway said, there is nothing to compare it with.
    pub rehearsed: u64,
    /// Fiscal calls that were not sent, by the translator's code.
    pub not_mirrored: u64,
    /// Calls that make no fiscal document.
    pub ignored: u64,
    /// Complete lines that are not valid spool lines.
    pub unreadable: u64,
}

/// The line `run` prints after a pass.
pub fn pass_line(counts: &Counts) -> Value {
    json!({
        "pass": {
            "match": counts.matched,
            "diverged": counts.diverged,
            "rehearsed": counts.rehearsed,
            "not_mirrored": counts.not_mirrored,
            "ignored": counts.ignored,
            "unreadable_lines": counts.unreadable,
        }
    })
}

/// What `run` is started with, checked (the command line is read in `main.rs`). The service
/// runs with the same.
#[derive(Debug, Clone)]
pub struct Settings {
    /// `--gateway`: the address of every register without one of its own.
    pub gateway: String,
    /// `--gateway-map`: the gateway's register → its own address.
    pub gateway_by_register: BTreeMap<String, String>,
    pub config: Config,
    /// The spool folder.
    pub folder: PathBuf,
    /// `--state`.
    pub state: PathBuf,
    /// `--journal`.
    pub journal: PathBuf,
    /// `--heartbeat-dir`.
    pub heartbeat_dir: Option<PathBuf>,
}

/// What `run --follow` and the service are told besides [`Settings`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FollowOptions {
    /// Each closed shift compared by the mirror itself (`auto_reconcile`); off with
    /// `--no-reconcile`.
    pub reconcile_shifts: bool,
    /// `--heartbeat-detail`.
    pub detail: Detail,
}

impl Default for FollowOptions {
    fn default() -> Self {
        Self {
            reconcile_shifts: true,
            detail: DEFAULT_DETAIL,
        }
    }
}

/// One pass over the spool: everything not yet done is translated, sent and journalled.
pub struct Runner<'a, G: Gateway> {
    pub gateway: &'a mut G,
    pub config: &'a Config,
    pub retry: Retry,
    pub state_path: &'a Path,
    pub journal_path: &'a Path,
    /// Where counters and errors are reported, if anywhere (`--heartbeat-dir`).
    pub heartbeat: Option<&'a Heartbeat>,
}

impl<G: Gateway> Runner<'_, G> {
    /// Report to the heartbeat, if there is one.
    fn beat(&self, report: impl FnOnce(&Heartbeat)) {
        if let Some(heartbeat) = self.heartbeat {
            report(heartbeat);
        }
    }

    /// Record why the run stops, and stop.
    fn stop(&self, error_kind: &str, stop: Stop) -> Stop {
        self.beat(|h| h.error(error_kind, &stop.to_string()));
        stop
    }

    /// Process every complete, not yet done line of `files` (in the order given).
    pub fn pass(&mut self, files: &[PathBuf]) -> Result<Counts, Stop> {
        self.pass_unless_stopped(files, &|| false)
    }

    /// As [`Self::pass`], but `stop_requested` is asked before each line not yet done: once it
    /// answers `true` the pass ends there, every line before it done and saved, the rest left
    /// for the next pass (the service's stop). It is asked as well while the gateway is waited
    /// for after a "come back" ([`is_gateway_busy`]): the wait ends at once and that line is
    /// left not done, as if it had not been reached.
    pub fn pass_unless_stopped(
        &mut self,
        files: &[PathBuf],
        stop_requested: &dyn Fn() -> bool,
    ) -> Result<Counts, Stop> {
        self.beat(|h| h.add(counter::PASSES, 1));
        let mut state =
            load_state(self.state_path).map_err(|e| self.stop(kind::STATE_READ_FAILED, e))?;
        let mut session = Session {
            cashier_by_fn: state.cashier_by_fn.clone(),
            fiscal_ids: state.fiscal_ids.clone(),
            awaiting_check_id: state.awaiting_check_id.clone(),
            awaiting_by_register: state.awaiting_by_register.clone(),
        };
        let mut counts = Counts::default();
        // How far behind the tee: only worth the extra read when someone is told.
        let mut pending = match self.heartbeat {
            Some(heartbeat) => {
                let pending = pending_lines(files, &state);
                heartbeat.set(counter::SPOOL_LINES_PENDING, pending);
                pending
            }
            None => 0,
        };

        for file in files {
            let name = file.file_name().map_or_else(
                || file.display().to_string(),
                |n| n.to_string_lossy().into_owned(),
            );
            let text = std::fs::read_to_string(file).map_err(|e| {
                self.stop(
                    kind::SPOOL_READ_FAILED,
                    Stop::Io {
                        path: file.clone(),
                        reason: e.to_string(),
                    },
                )
            })?;
            let skip = state.done.get(&name).copied().unwrap_or(0);
            let mut line_number: u64 = 0;
            // `split_inclusive` keeps the line end, so an unfinished last line is recognisable.
            for raw in text.split_inclusive('\n') {
                if !raw.ends_with('\n') {
                    break;
                }
                line_number += 1;
                if line_number <= skip {
                    continue;
                }
                if stop_requested() {
                    return Ok(counts);
                }
                let line = raw.trim();
                if !line.is_empty() {
                    match spool::parse_line(line) {
                        Ok(call) => {
                            if !self.one(&call, &mut session, &mut counts, stop_requested)? {
                                return Ok(counts);
                            }
                        }
                        Err(error @ SpoolError::UnknownVersion(_)) => {
                            return Err(self.stop(
                                kind::SPOOL_NEWER_FORMAT,
                                Stop::Spool {
                                    file: name,
                                    line: line_number,
                                    error,
                                },
                            ))
                        }
                        Err(error @ SpoolError::Malformed(_)) => {
                            counts.unreadable += 1;
                            self.beat(|h| {
                                h.add(counter::UNREADABLE_LINES, 1);
                                h.error(
                                    kind::SPOOL_UNREADABLE_LINE,
                                    &format!("{name}:{line_number}: {error}"),
                                );
                            });
                        }
                    }
                }
                state.done.insert(name.clone(), line_number);
                state.cashier_by_fn.clone_from(&session.cashier_by_fn);
                state.fiscal_ids.clone_from(&session.fiscal_ids);
                state
                    .awaiting_check_id
                    .clone_from(&session.awaiting_check_id);
                state
                    .awaiting_by_register
                    .clone_from(&session.awaiting_by_register);
                save_state(self.state_path, &state).map_err(|e| {
                    self.beat(|h| h.add(counter::STATE_WRITES_FAILED, 1));
                    self.stop(kind::STATE_WRITE_FAILED, e)
                })?;
                if self.heartbeat.is_some() {
                    pending = pending.saturating_sub(1);
                    self.beat(|h| h.set(counter::SPOOL_LINES_PENDING, pending));
                }
            }
        }
        Ok(counts)
    }

    /// Deal with one call. `Ok(false)`: a stop was asked for while the gateway was waited for —
    /// nothing is journalled and the shift bookkeeping is as before: the line is not done.
    fn one(
        &mut self,
        call: &SpoolCall,
        session: &mut Session,
        counts: &mut Counts,
        stop_requested: &dyn Fn() -> bool,
    ) -> Result<bool, Stop> {
        // The shift bookkeeping must not move if the call turns out to be unsendable now.
        let before = session.clone();
        // A gateway's message goes into the heartbeat with `full` only — without the names,
        // cashiers, registers and goods of the calls read so far (a sale's refusal may name the
        // cashier that only the shift open carried).
        self.beat(|h| {
            if h.detail() == Detail::Full {
                h.keep_out(call_words(call));
            }
        });
        let verb = label(call);
        let mut record = json!({"ts": call.ts, "pid": call.pid, "n": call.n, "verb": verb});
        let server = is_server(call);
        if server {
            record["entrance"] = json!("server");
        }
        let mut outcome = translate(call, self.config, session);
        if server && self.config.server_entrance == ServerEntrance::Show {
            outcome = shown(outcome, &mut record);
        }
        match outcome {
            Outcome::Ignored => {
                counts.ignored += 1;
                self.beat(|h| {
                    h.add(counter::IGNORED, 1);
                    if server {
                        h.add(counter::SERVER_CALLS, 1);
                    }
                });
                return Ok(true);
            }
            Outcome::NotMirrored { code, detail } => {
                counts.not_mirrored += 1;
                self.beat(|h| {
                    h.add(counter::NOT_MIRRORED, 1);
                    h.count_by(
                        counter::NOT_MIRRORED_BY_CODE,
                        code_name(Some(code)),
                        counter::BY_CODE_KEPT,
                    );
                    if server {
                        h.add(counter::SERVER_CALLS, 1);
                        h.add(counter::SERVER_NOT_MIRRORED, 1);
                    }
                    if call.accepted() && TRANSLATION_GAP_CODES.contains(&code) {
                        h.error(
                            kind::TRANSLATION_GAP,
                            &format!("call {} {}: {code}: {detail}", call.identity(), verb),
                        );
                    }
                });
                record["result"] = json!("not_mirrored");
                record["code"] = json!(code);
                record["detail"] = json!(detail);
            }
            Outcome::Mirror { steps, notes } => {
                let mut sent = Vec::new();
                for step in &steps {
                    let outcome = match step {
                        Step::Post(command) => self.send(command, stop_requested),
                        Step::ServiceOutAllCash {
                            fiscal_number,
                            cashier_id,
                            idempotency_key,
                        } => self.take_all_cash_out(
                            fiscal_number,
                            cashier_id,
                            idempotency_key,
                            &mut sent,
                            stop_requested,
                        ),
                    };
                    match outcome {
                        Ok(Some(step_record)) => sent.push(step_record),
                        Ok(None) => {}
                        Err(Unanswered::StopRequested) => {
                            *session = before;
                            return Ok(false);
                        }
                        Err(Unanswered::Gateway(reason)) => {
                            *session = before;
                            return Err(self.stop(
                                kind::GATEWAY_UNREACHABLE,
                                Stop::GatewayUnreachable {
                                    call: call.identity(),
                                    reason,
                                },
                            ));
                        }
                    }
                }
                // Over EVERYTHING that was sent for this call — the X report asked on the way
                // to a cash-out included.
                let all_ok = sent.iter().all(|step| step["ok"] == json!(true));
                let result = if crate::translate::refused_plainly(call) {
                    counts.rehearsed += 1;
                    "rehearsal"
                } else if all_ok {
                    counts.matched += 1;
                    "match"
                } else {
                    counts.diverged += 1;
                    "diverged"
                };
                self.beat(|h| {
                    h.add(
                        match result {
                            "rehearsal" => counter::REHEARSED,
                            "match" => counter::MATCH,
                            _ => counter::DIVERGED,
                        },
                        1,
                    );
                    if server {
                        h.add(counter::SERVER_CALLS, 1);
                    }
                    if result == "diverged" {
                        report_divergence(h, call, &verb, &sent, &steps);
                    }
                });
                record["result"] = json!(result);
                record["webcheck_accepted"] = json!(call.accepted());
                record["gateway_accepted"] = json!(all_ok);
                // A receipt both sides issued: remember the gateway's number until WebCheck's
                // own number for it shows up in the status call 1C makes next — a later
                // return will name the receipt by WebCheck's.
                if call.accepted() && all_ok {
                    let issued = sent.iter().find_map(|step| {
                        matches!(step["command_type"].as_str(), Some("SELL" | "RETURN"))
                            .then(|| step["fiscal_id"].as_str())
                            .flatten()
                    });
                    if let Some(fiscal_id) = issued {
                        session.receipt_issued(call, fiscal_id);
                    }
                }
                record["steps"] = json!(sent);
                record["notes"] = json!(notes);
            }
        }
        append_line(self.journal_path, &record)
            .map(|()| true)
            .map_err(|e| {
                self.beat(|h| h.add(counter::JOURNAL_WRITES_FAILED, 1));
                self.stop(kind::JOURNAL_WRITE_FAILED, e)
            })
    }

    /// POST one command, asking again while the gateway is unreachable or still working, and
    /// after the wait it asked for while it says "come back" ([`is_gateway_busy`]) — always the
    /// same command, the same key.
    fn send(
        &mut self,
        command: &Value,
        stop_requested: &dyn Fn() -> bool,
    ) -> Result<Option<Value>, Unanswered> {
        let mut last = String::new();
        let mut unanswered: u32 = 0;
        let mut waited = Duration::ZERO;
        // This POST repeats one that got no answer, or a 202.
        let mut repeat = false;
        loop {
            if repeat {
                std::thread::sleep(self.retry.pause);
            }
            self.beat(|h| {
                h.add(counter::COMMANDS_POSTED, 1);
                if repeat {
                    h.add(counter::RETRIES, 1);
                }
            });
            match self.gateway.post(command) {
                // 202 = accepted, not finished: the same request again returns the outcome —
                // unless the document waits for a person ([`awaits_a_person`]).
                Ok(reply) if reply.status == 202 && !awaits_a_person(&reply) => {
                    "still in progress (202)".clone_into(&mut last);
                }
                // "Come back": nothing was recorded — not an answer, not a retry; the same
                // request again once the gateway's wait is over.
                Ok(reply) if is_gateway_busy(&reply) => {
                    self.wait_as_asked(&reply, &mut waited, stop_requested)?;
                    repeat = false;
                    continue;
                }
                Ok(reply) => {
                    if (500..=599).contains(&reply.status) {
                        self.beat(|h| {
                            h.add(counter::GATEWAY_5XX, 1);
                            let mut text = format!(
                                "HTTP {} to {} {}: {}",
                                reply.status,
                                command["command_type"].as_str().unwrap_or("?"),
                                command["idempotency_key"].as_str().unwrap_or("?"),
                                reply.body["error_code"].as_str().unwrap_or("-"),
                            );
                            // The gateway's message only with `full`, and without what could
                            // name a person, a register or goods.
                            if h.detail() == Detail::Full {
                                let message = reply.body["error_message"].as_str().unwrap_or("-");
                                let mut words = h.kept_out();
                                words.extend(command_words(command));
                                text.push_str(": ");
                                text.push_str(&scrubbed(message, &words));
                            }
                            h.error(kind::GATEWAY_5XX, &text);
                        });
                    }
                    return Ok(Some(step_record(command, &reply)));
                }
                Err(reason) => last = reason,
            }
            unanswered += 1;
            if unanswered >= self.retry.attempts.max(1) {
                return Err(Unanswered::Gateway(last));
            }
            repeat = true;
        }
    }

    /// The gateway said "come back": wait as it asked ([`busy_wait`]), counted — unless this
    /// command's waits would then pass [`BUSY_WAIT_CAP`] in all: it is unanswered.
    fn wait_as_asked(
        &mut self,
        reply: &Reply,
        waited: &mut Duration,
        stop_requested: &dyn Fn() -> bool,
    ) -> Result<(), Unanswered> {
        let pause = busy_wait(reply.retry_after.as_deref());
        if *waited + pause > BUSY_WAIT_CAP {
            return Err(Unanswered::Gateway(format!(
                "it still answers HTTP 503 {} after {} s of waiting",
                reply.body["error_code"].as_str().unwrap_or("?"),
                waited.as_secs()
            )));
        }
        *waited += pause;
        self.beat(|h| h.add(counter::GATEWAY_BUSY_WAITS, 1));
        if self.gateway.wait_busy(pause, stop_requested) {
            Ok(())
        } else {
            Err(Unanswered::StopRequested)
        }
    }

    /// WebCheck's "take everything out of the drawer before the Z report": ask the gateway
    /// how much cash it holds, then take exactly that out. Nothing is sent for an empty drawer.
    fn take_all_cash_out(
        &mut self,
        fiscal_number: &str,
        cashier_id: &str,
        key: &str,
        sent: &mut Vec<Value>,
        stop_requested: &dyn Fn() -> bool,
    ) -> Result<Option<Value>, Unanswered> {
        let command = |command_type: &str, key: String, out_kopecks: u64| {
            json!({
                "schema_version": crate::translate::SCHEMA_VERSION,
                "fiscal_number": fiscal_number,
                "command_type": command_type,
                "idempotency_key": key,
                "cashier_id": cashier_id,
                "department": null,
                "return_check_number": null,
                "payload": {"direction": "SALE", "totals": {"sale_kopecks": 0, "return_kopecks": out_kopecks}},
            })
        };
        let Some(asked) = self.send(&command("X_REPORT", format!("{key}:x"), 0), stop_requested)?
        else {
            return Ok(None);
        };
        let cash = asked["cash_on_hand_kop"].as_u64();
        sent.push(asked);
        match cash {
            // The gateway refused the X report (its record is already in `sent`), or the
            // drawer is empty: there is nothing to take out.
            None | Some(0) => Ok(None),
            Some(cash) => self.send(
                &command("SERVICE_OUT", key.to_owned(), cash),
                stop_requested,
            ),
        }
    }
}

/// `--server-entrance show`: a call that would be sent becomes one that is not, and `record` says
/// which commands would have gone, under which keys, for which of the gateway's registers — not
/// their payload (the receipt), as in [`step_record`]. Any other outcome is as it was.
fn shown(outcome: Outcome, record: &mut Value) -> Outcome {
    let Outcome::Mirror { steps, notes } = outcome else {
        return outcome;
    };
    let command = |kind: &Value, key: &Value, register: &Value| json!({"command_type": kind, "idempotency_key": key, "fiscal_number": register});
    let mut would_send = Vec::new();
    for step in &steps {
        match step {
            Step::Post(post) => would_send.push(command(
                &post["command_type"],
                &post["idempotency_key"],
                &post["fiscal_number"],
            )),
            // As `take_all_cash_out` sends them (the second only if the drawer holds cash).
            Step::ServiceOutAllCash {
                fiscal_number,
                idempotency_key,
                ..
            } => {
                let register = json!(fiscal_number);
                let asked = json!(format!("{idempotency_key}:x"));
                would_send.push(command(&json!("X_REPORT"), &asked, &register));
                would_send.push(command(
                    &json!("SERVICE_OUT"),
                    &json!(idempotency_key),
                    &register,
                ));
            }
        }
    }
    record["would_send"] = json!(would_send);
    record["notes"] = json!(notes);
    Outcome::NotMirrored {
        code: "SERVER_SHOW_ONLY",
        detail: "--server-entrance show: nothing was sent".to_owned(),
    }
}

/// What goes to the journal about one POST: which command, and what the gateway said. The
/// command's payload (the receipt) is NOT copied.
fn step_record(command: &Value, reply: &Reply) -> Value {
    let body = &reply.body;
    let mut record = json!({
        "command_type": command["command_type"],
        "idempotency_key": command["idempotency_key"],
        "http": reply.status,
        "ok": body["ok"] == json!(true),
    });
    for field in [
        "document_state",
        "fiscal_id",
        "error_code",
        "error_message",
        "cash_on_hand_kop",
    ] {
        if !body[field].is_null() {
            record[field] = body[field].clone();
        }
    }
    record
}

/// A code as a counter name: itself when it is a safe name (`A-Z 0-9 _`, at most 48),
/// [`counter::NO_CODE`] when there is none, [`counter::OTHER`] otherwise — never dropped.
pub fn code_name(code: Option<&str>) -> &str {
    match code.map(str::trim) {
        None | Some("") => counter::NO_CODE,
        Some(code) if is_safe_code(code) => code,
        Some(_) => counter::OTHER,
    }
}

fn is_safe_code(code: &str) -> bool {
    code.len() <= 48
        && code
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
}

/// A call WebCheck accepted and the gateway refused: counted by the gateway's code and by the
/// verb, and an entry `diverged` — the call and its key (as in the journal), what WebCheck
/// answered, the gateway's first refused step: HTTP status, code, document state, and its
/// message with `--heartbeat-detail full` only (with what could name a person, a register or
/// goods taken out of it).
fn report_divergence(h: &Heartbeat, call: &SpoolCall, verb: &str, sent: &[Value], steps: &[Step]) {
    let refused = sent
        .iter()
        .enumerate()
        .find(|(_, step)| step["ok"] != json!(true));
    let code = refused.and_then(|(_, step)| step["error_code"].as_str());
    h.count_by(
        counter::DIVERGED_BY_CODE,
        code_name(code),
        counter::BY_CODE_KEPT,
    );
    let webcheck_verb = webcheck_call(verb);
    let verb_name = if !webcheck_verb.is_empty()
        && webcheck_verb.len() <= 32
        && webcheck_verb.bytes().all(|b| b.is_ascii_alphabetic())
    {
        webcheck_verb
    } else {
        counter::OTHER
    };
    h.count_by(counter::DIVERGED_BY_VERB, verb_name, counter::BY_VERB_KEPT);

    let webcheck = if call.accepted() {
        "accepted"
    } else {
        "refused"
    };
    let mut text = format!(
        "{verb} wcmirror:{}: WebCheck {webcheck}; the gateway",
        call.identity()
    );
    let Some((at, step)) = refused else {
        text.push_str(" accepted every step");
        h.error(kind::DIVERGED, &text);
        return;
    };
    let shown = |value: &Value| {
        value
            .as_str()
            .filter(|v| is_safe_code(v))
            .unwrap_or("?")
            .to_owned()
    };
    text.push_str(&format!(
        " refused {} (step {} of {}): HTTP {} {}",
        shown(&step["command_type"]),
        at + 1,
        sent.len(),
        step["http"].as_u64().unwrap_or(0),
        match code {
            None => counter::NO_CODE.to_owned(),
            Some(code) => shown(&json!(code)),
        },
    ));
    if !step["document_state"].is_null() {
        text.push_str(&format!(", document {}", shown(&step["document_state"])));
    }
    if h.detail() == Detail::Full {
        if let Some(message) = step["error_message"].as_str() {
            let mut words = h.kept_out();
            words.extend(call_words(call));
            for step in steps {
                match step {
                    Step::Post(command) => words.extend(command_words(command)),
                    Step::ServiceOutAllCash {
                        fiscal_number,
                        cashier_id,
                        ..
                    } => words.extend([fiscal_number.clone(), cashier_id.clone()]),
                }
            }
            text.push_str(": ");
            text.push_str(&scrubbed(message, &words));
        }
    }
    h.error(kind::DIVERGED, &text);
}

/// What in a command could name a person, a register or goods: its register, its cashier, its
/// goods' names.
fn command_words(command: &Value) -> Vec<String> {
    let mut words: Vec<String> = [&command["fiscal_number"], &command["cashier_id"]]
        .iter()
        .filter_map(|v| v.as_str().map(str::to_owned))
        .collect();
    if let Some(goods) = command["payload"]["goods"].as_array() {
        words.extend(
            goods
                .iter()
                .filter_map(|good| good["name"].as_str().map(str::to_owned)),
        );
    }
    words
}

/// The same in a recorded call's XML (arguments, and the add-in's parameters after the call):
/// names, cashiers, registers.
fn call_words(call: &SpoolCall) -> Vec<String> {
    let mut words = Vec::new();
    let texts = call.args.iter().chain(call.out.iter().flatten()).flatten();
    for text in texts {
        let cleaned = crate::translate::clean_xml(text);
        let Ok(doc) = roxmltree::Document::parse(&cleaned) else {
            continue;
        };
        for node in doc.descendants().filter(roxmltree::Node::is_element) {
            for attribute in node.attributes() {
                if matches!(
                    attribute.name().to_ascii_lowercase().as_str(),
                    "name" | "operatorname" | "cashiername" | "operatorid" | "cashiervatin" | "fn"
                ) {
                    words.push(attribute.value().trim().to_owned());
                }
            }
        }
    }
    words
}

/// `message` with every one of `words` (of three characters or more) and every run of eight
/// or more digits — a tax number, a register, a card — replaced by `…`. Sums stay.
fn scrubbed(message: &str, words: &[String]) -> String {
    let mut words: Vec<&str> = words
        .iter()
        .map(|w| w.trim())
        .filter(|w| w.chars().count() >= 3)
        .collect();
    // The longest first: a name that holds another is taken out whole.
    words.sort_by_key(|w| std::cmp::Reverse(w.chars().count()));
    let mut text = message.to_owned();
    for word in words {
        text = text.replace(word, "…");
    }
    let mut out = String::new();
    let mut digits = String::new();
    for c in text.chars().chain(std::iter::once('\0')) {
        if c.is_ascii_digit() {
            digits.push(c);
            continue;
        }
        out.push_str(if digits.len() >= 8 { "…" } else { &digits });
        digits.clear();
        if c != '\0' {
            out.push(c);
        }
    }
    out
}

fn load_state(path: &Path) -> Result<State, Stop> {
    match std::fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text).map_err(|e| Stop::Io {
            path: path.to_path_buf(),
            reason: format!("the state file is damaged ({e}); delete it to start the spool over — sent calls are replayed by the gateway, not issued twice"),
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(State::default()),
        Err(e) => Err(Stop::Io {
            path: path.to_path_buf(),
            reason: e.to_string(),
        }),
    }
}

fn save_state(path: &Path, state: &State) -> Result<(), Stop> {
    let failed = |e: std::io::Error| Stop::Io {
        path: path.to_path_buf(),
        reason: e.to_string(),
    };
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(".tmp");
    let temporary = PathBuf::from(temporary);
    let text = serde_json::to_string(state).expect("the state is plain maps");
    std::fs::write(&temporary, text).map_err(failed)?;
    std::fs::rename(&temporary, path).map_err(failed)
}

/// Complete lines of `files` not yet dealt with according to `state`: how far the mirror is
/// behind the tee. A file that cannot be read counts nothing here (the pass reports it).
fn pending_lines(files: &[PathBuf], state: &State) -> u64 {
    use std::io::Read;
    let mut pending = 0u64;
    for file in files {
        let name = file
            .file_name()
            .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
        let Ok(mut reader) = std::fs::File::open(file) else {
            continue;
        };
        let mut complete = 0u64;
        let mut buffer = [0u8; 64 * 1024];
        while let Ok(read) = reader.read(&mut buffer) {
            if read == 0 {
                break;
            }
            complete += buffer[..read].iter().filter(|&&b| b == b'\n').count() as u64;
        }
        let done = state.done.get(&name).copied().unwrap_or(0);
        pending += complete.saturating_sub(done);
    }
    pending
}

fn append_line(path: &Path, record: &Value) -> Result<(), Stop> {
    let failed = |e: std::io::Error| Stop::Io {
        path: path.to_path_buf(),
        reason: e.to_string(),
    };
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(failed)?;
    writeln!(file, "{record}").map_err(failed)
}

/// The spool files of a directory, oldest day first (`calls-YYYYMMDD.jsonl` sorts by date).
pub fn spool_files(dir: &Path) -> Result<Vec<PathBuf>, Stop> {
    let entries = std::fs::read_dir(dir).map_err(|e| Stop::Io {
        path: dir.to_path_buf(),
        reason: e.to_string(),
    })?;
    let mut files: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            p.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                n.starts_with("calls-")
                    && Path::new(n)
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("jsonl"))
            })
        })
        .collect();
    files.sort();
    Ok(files)
}

/// The real gateway: `POST <base>/v1/ingress/webcheck`.
///
/// A gateway serves each of its registers on a port of its own, so with several registers
/// the address depends on the register a command is for: [`HttpGateway::with_register`]
/// gives a register its own address; every other register goes to the default one.
pub struct HttpGateway {
    url: String,
    by_register: BTreeMap<String, String>,
    agent: ureq::Agent,
}

impl HttpGateway {
    pub fn new(base: &str, timeout: std::time::Duration) -> Self {
        Self {
            url: Self::ingress(base),
            by_register: BTreeMap::new(),
            agent: ureq::AgentBuilder::new().timeout(timeout).build(),
        }
    }

    /// Commands for `fiscal_number` (the gateway's register) go to `base` instead.
    pub fn with_register(mut self, fiscal_number: &str, base: &str) -> Self {
        self.by_register
            .insert(fiscal_number.to_owned(), Self::ingress(base));
        self
    }

    /// Where `command` is POSTed: its register's own address, or the default one.
    pub fn url_for(&self, command: &Value) -> &str {
        command
            .get("fiscal_number")
            .and_then(Value::as_str)
            .and_then(|fiscal_number| self.by_register.get(fiscal_number))
            .unwrap_or(&self.url)
    }

    fn ingress(base: &str) -> String {
        format!("{}/v1/ingress/webcheck", base.trim_end_matches('/'))
    }
}

impl Gateway for HttpGateway {
    fn post(&mut self, command: &Value) -> Result<Reply, String> {
        let (status, retry_after, text) = match self
            .agent
            .post(self.url_for(command))
            .set("Content-Type", "application/json")
            .send_string(&command.to_string())
        {
            Ok(response) => (
                response.status(),
                retry_after_of(&response),
                response.into_string(),
            ),
            // A refusal (4xx / 5xx) is an answer too — its body says why.
            Err(ureq::Error::Status(status, response)) => {
                (status, retry_after_of(&response), response.into_string())
            }
            Err(e) => return Err(e.to_string()),
        };
        let text = text.map_err(|e| format!("reading the gateway's answer failed: {e}"))?;
        let body = serde_json::from_str(&text)
            .map_err(|_| format!("the gateway answered HTTP {status} without JSON"))?;
        Ok(Reply {
            status,
            body,
            retry_after,
        })
    }
}

/// An answer's `Retry-After` header, as sent.
fn retry_after_of(response: &ureq::Response) -> Option<String> {
    response.header("Retry-After").map(str::to_owned)
}
