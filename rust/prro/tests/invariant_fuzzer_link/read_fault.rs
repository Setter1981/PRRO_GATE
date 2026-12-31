//! The read fault: the tax service's answers to the gateway's QUESTIONS (`lastChk`, `statusRro`)
//! are late, missing or broken for a while. State of the case's [`super::link::LinkChannel`], per
//! register; sends are never touched.
//!
//! **The fault** ([`FaultKind`], for the next `calls_left` questions it applies to; then the truth
//! again). A question the kind says nothing about (`Lag` / `EmptyAnswer` / `Unopenable` — a
//! `statusRro`; `StatusSaysOffline` — a `lastChk`), one the LINK did not carry, and one whose
//! truthful answer cannot differ (the service holds no document to lag behind or to leave out; it
//! already says `online = false` over its open session) are answered as without the fault and do
//! not use it up.
//!
//! Every answer that has a status is made by production's own decoder
//! (`dto::try_decode_check_response`, through `scripted_raw_observation`) from the wire message, so
//! the gateway is handed exactly what its client would hand it.
//!
//! **"No document"** ([`truthful`]) — when the service holds no document of the register, the
//! production client can only say `Ok` with an EMPTY id: `transports/dps/grpc.rs` `last_chk` →
//! `dto::try_decode_check_response`, whose `Status::Ok` arm returns the message's id as it is;
//! `Err(NotFound)` is made only by test doubles. The channel speaks so when told to ([`super::link::LinkChannel::speak_as_production`]).
//!
//! **What the caller did** ([`ReadEvent`]) — each distorted question is logged with the production
//! function that asked it ([`caller_of`], read off the call stack: every asker is a named async
//! function on the stack of its own poll) and with the register's ledger before it and after it: at
//! the gateway's next wire call, or where the lane closes the window (the end of the request, of a
//! loop's pass, of the start). The difference is what that caller did with that answer.

use std::collections::BTreeMap;
use std::sync::Mutex;

use sqlx::SqlitePool;

use prro::transports::dps::dto::{scripted_raw_observation, CheckAck, StatusSnapshot};
use prro::transports::dps::error::DpsError;
use prro::transports::dps::gen;

use super::link::CallKind;
use crate::common::attached_check::attached_check;
use crate::common::scripted_dps::{LatestCheck, WireIssue};

/// What is wrong with the answer (the design's §2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum FaultKind {
    /// No answer.
    Silent,
    /// The service's `-4`: a status that settles nothing.
    Indeterminate,
    /// The generic server-error class (`-3` for `lastChk`, `-2` for `statusRro`, whose enum has no
    /// `-3`).
    ServerError,
    /// An answer the client cannot decode (the status missing on the wire).
    Undecodable,
    /// `lastChk` only: OK, the truth's id, signed data that is not an openable envelope.
    Unopenable,
    /// `statusRro` only: `online = false` though the service holds no open offline session.
    StatusSaysOffline,
    /// `lastChk` only, NOT OBSERVED: the latest check as it was `k` accepted documents ago.
    Lag(usize),
    /// `lastChk` only, NOT OBSERVED: OK, an empty id and empty signed data.
    EmptyAnswer,
    /// NOT a kind of the lane (never generated, not in [`KINDS`]): the `Err(NotFound)` test doubles
    /// give for "no document" and production's client never does. For the directed comparison of
    /// the two shapes only.
    NotFoundOfTheDoubles,
    /// NOT a kind of the lane either: a check no program of this register made, under an id nobody
    /// here knows. The one answer that still sends a `SENT` document to a person.
    SomebodyElses,
}

/// Every kind, in the order of the tables.
pub const KINDS: [FaultKind; 9] = [
    FaultKind::Silent,
    FaultKind::Indeterminate,
    FaultKind::ServerError,
    FaultKind::Undecodable,
    FaultKind::Unopenable,
    FaultKind::StatusSaysOffline,
    FaultKind::Lag(1),
    FaultKind::Lag(2),
    FaultKind::EmptyAnswer,
];

/// The signed data of an [`FaultKind::Unopenable`] answer: longer than the shortest quittance
/// production takes (64 bytes), not a signed envelope.
const NOT_AN_ENVELOPE: [u8; 96] = [0x5A; 96];

impl FaultKind {
    /// Seen in life or an ordinary fault of a network service: a red under it is a defect. The
    /// others are plausible only: a red under them is a finding.
    pub fn ordinary(self) -> bool {
        !matches!(
            self,
            FaultKind::Lag(_)
                | FaultKind::EmptyAnswer
                | FaultKind::NotFoundOfTheDoubles
                | FaultKind::SomebodyElses
        )
    }

    pub fn label(self) -> &'static str {
        match self {
            FaultKind::Silent => "Silent",
            FaultKind::Indeterminate => "ErrorStatus(-4)",
            FaultKind::ServerError => "ErrorStatus(server)",
            FaultKind::Undecodable => "Undecodable",
            FaultKind::Unopenable => "Unopenable",
            FaultKind::StatusSaysOffline => "StatusSaysOffline",
            FaultKind::Lag(1) => "Lag(1)",
            FaultKind::Lag(_) => "Lag(2)",
            FaultKind::EmptyAnswer => "EmptyAnswer",
            FaultKind::NotFoundOfTheDoubles => "Err(NotFound)",
            FaultKind::SomebodyElses => "SomebodyElses",
        }
    }

    /// Whether the kind says something about a question of `call` whose truthful answer is about
    /// `latest` (the service's newest check) / `session_open` (its open offline session).
    pub fn applies(self, call: CallKind, latest: Option<&LatestCheck>, session_open: bool) -> bool {
        match (self, call) {
            (
                FaultKind::Silent
                | FaultKind::Indeterminate
                | FaultKind::ServerError
                | FaultKind::Undecodable,
                CallKind::LastChk | CallKind::Status,
            ) => true,
            (FaultKind::StatusSaysOffline, CallKind::Status) => !session_open,
            (
                FaultKind::Unopenable
                | FaultKind::Lag(_)
                | FaultKind::EmptyAnswer
                | FaultKind::NotFoundOfTheDoubles
                | FaultKind::SomebodyElses,
                CallKind::LastChk,
            ) => latest.is_some(),
            _ => false,
        }
    }
}

/// The register's read fault.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadFault {
    pub kind: FaultKind,
    pub calls_left: usize,
    /// Questions it has distorted so far.
    pub used: usize,
}

/// `lastChk`'s wire message with status `status`, decoded by production's client.
fn decoded(status: i32, id: &str, data_sign: Vec<u8>) -> Result<CheckAck, DpsError> {
    scripted_raw_observation(gen::CheckResponse {
        id: id.to_string(),
        status,
        id_sign: Vec::new(),
        data_sign,
        error_message: if status == 1 {
            String::new()
        } else {
            "read-answers lane: a broken answer".to_string()
        },
    })
    .0
}

/// `lastChk`'s truthful answer about `latest`, in the production client's shape.
pub fn truthful(latest: Option<&LatestCheck>) -> Result<CheckAck, DpsError> {
    match latest {
        Some(check) => decoded(1, &check.id, check.data_sign.clone()),
        None => decoded(1, "", Vec::new()),
    }
}

/// `lastChk`'s answer under `kind`: `latest` — the truth; `ago(k)` — the latest check `k` accepted
/// documents ago.
pub fn last_chk_under(
    kind: FaultKind,
    latest: Option<&LatestCheck>,
    ago: impl Fn(usize) -> Option<LatestCheck>,
) -> Result<CheckAck, DpsError> {
    match kind {
        FaultKind::Silent => Err(DpsError::Transport("read fault: no answer".into())),
        FaultKind::Indeterminate => decoded(-4, "", Vec::new()),
        FaultKind::ServerError => decoded(-3, "", Vec::new()),
        FaultKind::Undecodable => decoded(0, "", Vec::new()),
        FaultKind::Unopenable => decoded(
            1,
            latest.map_or("", |c| c.id.as_str()),
            NOT_AN_ENVELOPE.to_vec(),
        ),
        FaultKind::Lag(k) => truthful(ago(k).as_ref()),
        FaultKind::EmptyAnswer => decoded(1, "", Vec::new()),
        FaultKind::NotFoundOfTheDoubles => Err(DpsError::NotFound),
        FaultKind::SomebodyElses => decoded(
            1,
            "a-check-of-nobody-here",
            attached_check(b"a check of another program"),
        ),
        FaultKind::StatusSaysOffline => truthful(latest),
    }
}

/// `statusRro`'s answer under `kind`, `truth` being what the service says.
pub fn status_under(kind: FaultKind, truth: StatusSnapshot) -> Result<StatusSnapshot, DpsError> {
    match kind {
        FaultKind::Silent => Err(DpsError::Transport("read fault: no answer".into())),
        // The two decoders give the same error value for the same status (`dto.rs`).
        FaultKind::Indeterminate => Err(decoded(-4, "", Vec::new()).expect_err("-4 is an error")),
        FaultKind::ServerError => Err(decoded(-2, "", Vec::new()).expect_err("-2 is an error")),
        FaultKind::Undecodable => Err(decoded(0, "", Vec::new()).expect_err("0 is an error")),
        FaultKind::StatusSaysOffline => Ok(StatusSnapshot {
            online: false,
            ..truth
        }),
        FaultKind::Unopenable
        | FaultKind::Lag(_)
        | FaultKind::EmptyAnswer
        | FaultKind::NotFoundOfTheDoubles
        | FaultKind::SomebodyElses => Ok(truth),
    }
}

/// Is what the gateway was handed the same as the truth (then nothing was distorted)?
pub fn same_check(given: &Result<CheckAck, DpsError>, truth: &Result<CheckAck, DpsError>) -> bool {
    match (given, truth) {
        (Ok(a), Ok(b)) => a.id == b.id && a.data_sign == b.data_sign,
        _ => false,
    }
}

// ─── who asked ────────────────────────────────────────────────────────────────────

/// Production's askers: the functions that must ALL be on the stack, and the asker's name (the
/// rows of the lane's table). The first match wins.
const CALLERS: &[(&[&str], &str)] = &[
    (
        &["tip_block::recheck"],
        "start: tip recheck (tip_block::recheck_at_boot)",
    ),
    (
        &["boot_phase::run_boot_tip_guard"],
        "start: tip guard (boot_phase::run_boot_tip_guard)",
    ),
    (
        &[
            "held_resolution::converge_after_accept",
            "dispatch_sent_via_probe",
        ],
        "held resolver: SENT probe after its acceptance (converge_after_accept)",
    ),
    (
        &[
            "held_resolution::converge_after_accept",
            "confirm_drain_doc",
        ],
        "held resolver: confirm after its acceptance (converge_after_accept)",
    ),
    (
        &["complete_kvt1_held_by_newer_chain_check"],
        "tick: KVT1 newer-chain check (complete_kvt1_held_by_newer_chain_check)",
    ),
    (
        &["online_convergence::", "dispatch_sent_via_probe"],
        "tick: SENT probe (online_convergence -> dispatch_sent_via_probe)",
    ),
    (
        &["online_convergence::", "confirm_drain_doc"],
        "tick: confirm re-entry (online_convergence -> confirm_drain_doc)",
    ),
    (
        &["dispatch_sent_via_probe"],
        "start: SENT probe (dispatch_sent_via_probe)",
    ),
    // Asked only where the undelivered tail may have to be re-chained first.
    (
        &["backlog_drain::look_before_the_first_send"],
        "drain: its look before the first send (look_before_the_first_send)",
    ),
    (
        &["backlog_drain::drain_session_end_doc"],
        "drain: confirm fresh, the session END (drain_session_end_doc)",
    ),
    (
        &["backlog_drain::process_via_stage_send"],
        "drain: confirm fresh (process_via_stage_send)",
    ),
    (
        &["backlog_drain::process_via_lastchk_replay"],
        "drain: confirm replay (process_via_lastchk_replay)",
    ),
    (
        &["backlog_drain::process_via_w12_only"],
        "drain: confirm re-entry (process_via_w12_only)",
    ),
    (
        &["inline::online_confirm"],
        "inline confirm (write_path::inline::online_confirm)",
    ),
    // Both of its questions: `lastChk` first, and after a refused copy (`resend_arm`, shared).
    (
        &["delivery_retry::"],
        "operator: retry-delivery (delivery_retry)",
    ),
    (&["accepted_check::"], "operator: a ruling (accepted_check)"),
    (
        &["held_resolution::resend_arm"],
        "held resolver: asked again after a refused copy (resend_arm)",
    ),
    (
        &["held_evidence_probe::"],
        "held probe -> held resolver (resolve_held_for_fn)",
    ),
    (
        &["return_online_probe::"],
        "return-online probe (return_online_probe::run_tick_for_fn)",
    ),
];

/// Every asker's name, in the table's order.
pub fn callers() -> impl Iterator<Item = &'static str> {
    CALLERS.iter().map(|(_, name)| *name)
}

/// The asker now on the stack (`Err`: none of [`CALLERS`]; the production functions seen).
pub fn caller_of() -> Result<&'static str, String> {
    let trace = std::backtrace::Backtrace::force_capture().to_string();
    let stack: Vec<String> = trace.lines().filter_map(production_function).collect();
    CALLERS
        .iter()
        .find(|(needles, _)| (needles.iter()).all(|n| stack.iter().any(|f| f.contains(n))))
        .map(|(_, name)| *name)
        .ok_or_else(|| {
            let at: Vec<&str> = (trace.lines().map(str::trim))
                .filter(|l| l.starts_with("at ") && !l.contains("/rustc/"))
                .take(12)
                .collect();
            format!("{} / the frames: {}", stack.join(" <- "), at.join(" "))
        })
}

/// `module::function` of a backtrace's `at <file>:<line>:<column>` line, if the file is one of the
/// gateway's sources. Read from the source text, not from the frame's name: with
/// `debug = "line-tables-only"` (CI's and the build server's level) a frame has no path in its name.
fn production_function(line: &str) -> Option<String> {
    static FILES: Mutex<BTreeMap<String, Vec<String>>> = Mutex::new(BTreeMap::new());
    let at = line.trim().strip_prefix("at ")?.replace('\\', "/");
    // The printer shortens a path under the working directory (a test's: the crate's folder).
    let (_, inside) = at.split_once("prro/src/").or(at.split_once("./src/"))?;
    let mut parts = inside.rsplitn(3, ':');
    let (_column, number, file) = (parts.next()?, parts.next()?, parts.next()?);
    let number: usize = number.parse().ok()?;
    let mut files = FILES.lock().unwrap();
    let source = files.entry(file.to_string()).or_insert_with(|| {
        std::fs::read_to_string(format!("{}/src/{file}", env!("CARGO_MANIFEST_DIR")))
            .map(|text| text.lines().map(str::to_string).collect())
            .unwrap_or_default()
    });
    let function = source
        .iter()
        .take(number)
        .rev()
        .find_map(|l| declared_function(l))?;
    let path = file.trim_end_matches(".rs").trim_end_matches("/mod");
    let module = path.rsplit('/').next().unwrap_or(path);
    Some(format!("{module}::{function}"))
}

/// The name in a line that declares a function (`pub(crate) async fn name(…`).
fn declared_function(line: &str) -> Option<String> {
    let (before, after) = line.split_once("fn ")?;
    let qualifiers = ["", "async", "unsafe", "const"];
    if !(before.split_whitespace()).all(|w| w.starts_with("pub") || qualifiers.contains(&w)) {
        return None;
    }
    let name: String = after
        .chars()
        .take_while(|c| c.is_alphanumeric() || *c == '_')
        .collect();
    (!name.is_empty()).then_some(name)
}

// ─── what the asker did ───────────────────────────────────────────────────────────

/// One register's ledger at a moment.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RegSnap {
    pub mode: String,
    /// document id → `(lnd, type, state)`.
    pub docs: BTreeMap<String, (i64, String, String)>,
    /// shift id → state.
    pub shifts: BTreeMap<String, String>,
    pub audit: i64,
}

pub async fn snapshot(pool: &SqlitePool, fn_id: &str) -> RegSnap {
    let mode = sqlx::query_scalar("SELECT mode FROM node_state WHERE fiscal_number = ?")
        .bind(fn_id)
        .fetch_one(pool)
        .await
        .unwrap();
    let docs: Vec<(String, i64, String, String)> = sqlx::query_as(
        "SELECT lower(hex(document_id)), lnd, doc_type, state FROM fiscal_documents \
         WHERE fiscal_number = ?",
    )
    .bind(fn_id)
    .fetch_all(pool)
    .await
    .unwrap();
    let shifts: Vec<(String, String)> =
        sqlx::query_as("SELECT lower(hex(shift_id)), state FROM shifts WHERE fiscal_number = ?")
            .bind(fn_id)
            .fetch_all(pool)
            .await
            .unwrap();
    let audit = sqlx::query_scalar("SELECT COALESCE(MAX(audit_id), 0) FROM audit_log")
        .fetch_one(pool)
        .await
        .unwrap();
    RegSnap {
        mode,
        docs: docs
            .into_iter()
            .map(|(id, lnd, doc_type, state)| (id, (lnd, doc_type, state)))
            .collect(),
        shifts: shifts.into_iter().collect(),
        audit,
    }
}

/// One distorted question (see the module docs).
#[derive(Debug, Clone)]
pub struct ReadEvent {
    pub fn_id: String,
    pub kind: FaultKind,
    pub caller: &'static str,
    /// The gateway was handed something else than the truth.
    pub distorted: bool,
    /// It was told "no document" (`EmptyAnswer`, or a `Lag` over fewer documents than that).
    pub said_nothing: bool,
    /// `lastChk`: it was told what the tax service took last before the document held then
    /// ([`ReadEvent::held_stands_on`]).
    pub names_the_predecessor: bool,
    pub before: RegSnap,
    /// `None`: the window is open, or (`died`) the process died before it closed.
    pub after: Option<RegSnap>,
    pub died: bool,
    /// The audit rows of the window: `(audit id, event, severity)`.
    pub rows: Vec<(i64, String, String)>,
    /// What the gateway was doing (the link's phase).
    pub phase: &'static str,
    /// How the request that asked was answered (the lane fills it in for the inline confirm).
    pub answered: Option<String>,
}

/// What a caller did that only a person, a later start or nobody undoes — and the one step back
/// that is not final (`StopRestored`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Decision {
    /// The register's mode is now `BLOCKED`.
    Blocked,
    /// The register's mode is now `STOP_MODE` (not [`Decision::StopRestored`]).
    Stopped,
    /// `CRYPTO_DEGRADED`.
    CryptoDegraded,
    /// `OFFLINE → STOP_MODE` by `drain_interrupt::restore_stop`: the register sold offline over an
    /// interrupted drain's hold, and is stopped over that hold again.
    StopRestored,
    /// A document is now in manual reconciliation (its id).
    DocumentManual(String),
    /// A shift is now in manual reconciliation or `ERROR`.
    ShiftManual,
    /// A document is now `REJECTED` / `ABORTED` / `CANCELLED` (its id).
    DocumentDead(String),
    /// The hold is marked for a person (`HELD_NEEDS_A_PERSON`): its drain is not interrupted again.
    MarkedForAPerson,
}

impl Decision {
    pub fn label(&self) -> &'static str {
        match self {
            Decision::Blocked => "blocked",
            Decision::Stopped => "stopped",
            Decision::CryptoDegraded => "crypto-degraded",
            Decision::StopRestored => "stopped again (an interrupted drain's stop restored)",
            Decision::DocumentManual(_) => "manual reconciliation (document)",
            Decision::ShiftManual => "manual reconciliation (shift)",
            Decision::DocumentDead(_) => "document refused",
            Decision::MarkedForAPerson => "hold marked for a person",
        }
    }
}

impl ReadEvent {
    /// The decisions of this window (empty: nothing final).
    pub fn decisions(&self) -> Vec<Decision> {
        let Some(after) = &self.after else {
            return Vec::new();
        };
        let mut out = Vec::new();
        if after.mode != self.before.mode {
            match after.mode.as_str() {
                "BLOCKED" => out.push(Decision::Blocked),
                "CRYPTO_DEGRADED" => out.push(Decision::CryptoDegraded),
                "STOP_MODE" => out.push(if self.has_row("OFFLINE_DRAIN_INTERRUPT_ENDED") {
                    Decision::StopRestored
                } else {
                    Decision::Stopped
                }),
                _ => {}
            }
        }
        for (id, (_, _, state)) in &after.docs {
            if self.before.docs.get(id).is_some_and(|(_, _, s)| s == state) {
                continue;
            }
            match state.as_str() {
                "REQUIRES_MANUAL_RECONCILIATION" => out.push(Decision::DocumentManual(id.clone())),
                "REJECTED" | "ABORTED" | "CANCELLED" => {
                    out.push(Decision::DocumentDead(id.clone()))
                }
                _ => {}
            }
        }
        for (id, state) in &after.shifts {
            if self.before.shifts.get(id) != Some(state)
                && matches!(state.as_str(), "REQUIRES_MANUAL_RECONCILIATION" | "ERROR")
            {
                out.push(Decision::ShiftManual);
            }
        }
        if self.has_row("HELD_NEEDS_A_PERSON") {
            out.push(Decision::MarkedForAPerson);
        }
        out
    }

    /// Is `told` the check the register's held document (its one `SENDING`) stands on, by the tax
    /// service's own list of what it took? Such an answer is, word for word, the true one about a
    /// held document that was never taken: late or not, nobody can tell.
    pub fn held_stands_on(&self, taken: &[WireIssue], told: &str) -> bool {
        let sending = |id: &str| self.before.docs.get(id).is_some_and(|d| d.2 == "SENDING");
        self.before.docs.values().any(|d| d.2 == "SENDING")
            && (taken.iter())
                .take_while(|w| !w.document_id.as_deref().is_some_and(sending))
                .last()
                .map_or(told.is_empty(), |w| w.id == told)
    }

    fn has_row(&self, event: &str) -> bool {
        self.rows.iter().any(|(_, e, _)| e == event)
    }

    /// The cell of the table: what the caller did (the answer to the program is the lane's to add).
    pub fn did(&self) -> String {
        let Some(after) = &self.after else {
            return "the process died".into();
        };
        let mut parts: Vec<String> = self
            .decisions()
            .iter()
            .map(|d| d.label().to_string())
            .collect();
        parts.dedup();
        let newly = |want: &str| {
            after
                .docs
                .iter()
                .any(|(id, d)| d.2 == want && self.before.docs.get(id).is_none_or(|b| b.2 != want))
        };
        if newly("ACK") {
            parts.push("accepted (ACK)".into());
        } else if newly("KVT1") {
            parts.push("accepted (KVT1)".into());
        } else if newly("SENT") {
            parts.push("accepted (SENT)".into());
        }
        if after.mode != self.before.mode
            && !matches!(
                after.mode.as_str(),
                "BLOCKED" | "STOP_MODE" | "CRYPTO_DEGRADED"
            )
        {
            parts.push(format!("mode {} -> {}", self.before.mode, after.mode));
        }
        if self.has_row("KVT2_CONFIRM_STRUCTURAL_DRIFT") {
            parts.push("tick failed: structural drift".into());
        }
        if parts.is_empty() {
            let resting = after.docs.values().any(|d| {
                matches!(
                    d.2.as_str(),
                    "SENDING" | "SENT" | "KVT1" | "KVT2" | "ERROR_RETRYABLE"
                )
            });
            parts.push(if resting { "held" } else { "re-asked" }.into());
        }
        if let Some(answered) = &self.answered {
            parts.push(answered.clone());
        }
        parts.join(" + ")
    }
}
