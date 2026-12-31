//! The stop-reason oracle (bd `PRRO_GATE-1v1`, oracle part) — the planner's design
//! (`fuzzer-stop-reason-design.md`, binding over the brief's S1): a stop is judged WHEN IT
//! HAPPENS, by the step that made it, and a register no person is needed for must end WORKING.
//!
//! * **S1a — after every step, per register.** A register that is `stopped` after a step and was
//!   not before it has its stop classified by THAT step — its op and the leaves its wire calls
//!   consumed (counted on the register's own send / `lastChk` counters, laid out exactly as the
//!   interpreter lays the step's script) — with [`classify`], the planner's table: a
//!   `Person(cause)` is recorded, `Heals` is recorded as a debt, `Never` is red at once. The
//!   justification comes only from the CASE (the op and its scripted leaves), never from the state
//!   production left: the ledger is read to SEE that the register stopped, not why.
//! * **S1b — at the end, after the all-clear settle.** A register with no `Person` record must be
//!   WORKING ([`working`]; this is also S3: nothing online rests in `SENT` / `KVT1` /
//!   `ERROR_RETRYABLE`).
//! * **The all-clear settle** ([`all_clear_settle`]): the tax service answers every question from
//!   its own ledger ([`Truthful`]) and the supervisor's REAL loops run in rounds of 60 s — the
//!   return-online probe, the scheduled drain, the held probe, the online-convergence tick, each
//!   if its schedule says it is due — through their `runtime::supervisor::*_for_testing` entries,
//!   until every register that owes WORKING is WORKING, at most [`MAX_ROUNDS`].
//! * **S2** ([`check_service_holds_issued`]): what the simulated tax service issued, against the
//!   ledger — after every step, and at the end after the settle.
//!
//! Where the peer's ledger is not the truth (the lane marked the case diverged,
//! `PeerLedger::diverged()`), S1a still runs; S1b and S2 are skipped for that register.
//!
//! Only the LANES run it: a lane's test body holds a [`case`] guard for the case, and the
//! runners' hooks ([`watch_begin`] / [`watch_end`], [`end_of_case`]) do nothing without one — the
//! directed tests that share the runners are unchanged. At the end of a lane's test (its thread
//! ends) one line per lane is printed and appended to `$CARGO_TARGET_TMPDIR/stop_oracle_lanes.txt`:
//! the cases per cause, the TODAY causes' share, the skipped (diverged) cases, the known stops met,
//! and the rounds the settle needed.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use sqlx::SqlitePool;

use prro::crypto::session::SigningSession;
use prro::db::repositories::operators as ops_repo;
use prro::runtime::bindings::{BindingsRegistry, KeyLoadFailure, OperatorKeyLoader};
use prro::runtime::coding::Coding;
use prro::runtime::supervisor::{
    convergence_tick_for_testing, drain_tick_for_testing, probe_tick_for_testing,
    HeldProbeLoopForTesting,
};
use prro::services::write_path::stage_sign::SigningContext;
use prro::transports::dps::channel::DpsChannel;
use prro::transports::dps::dto::{
    CheckAck, CheckEnvelope, CheckSignBlob, OfflineCodesResponse, RroInfo, StatusSnapshot,
};
use prro::transports::dps::error::DpsError;
use prro::transports::dps::raw_reply::RawSendObservation;

use crate::common::scripted_dps::{PeerLedger, ScriptedDps, SignatureBook};
use crate::interp::FuzzCtx;
use crate::op::{Op, OperatorResolutionKind, PeerTruth, WireResponse};
use crate::slice3::S3Op;

// ─── The planner's table (design §2) ────────────────────────────────────────────────────────

/// Why a person is needed — the causes of the table. `today` = production needs a person TODAY
/// for a fault a shop meets on an ordinary bad day (the planner's list for the operator);
/// otherwise INTENDED (the product means a person here).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Cause {
    /// Rows 5, 13 — an answer with a mismatching fiscal id. INTENDED.
    UnusableReply,
    /// Rows 6, 10, 12 — the tax service refused the chain link (`-12`). INTENDED.
    ChainRefused,
    /// Rows 7, 14 — an unnamed server code (`-4`, `-17`). TODAY.
    UnknownServerCode,
    /// Row 9 — an ambiguous answer on an online shift open / Z. TODAY.
    ShiftDocumentUnanswered,
    /// Row 11 — the tax service refused an issued offline document in the drain. INTENDED.
    DeliveryRefused,
    /// Row 19 — after a lost answer to a codes request, a document refused `-12`. TODAY.
    ForkAfterLostCodesAnswer,
    /// Row 20 — after a send the tax service took unseen, a document refused `-12`. TODAY.
    ForkAfterUnresolvedSend,
    /// Row 22 — the operator ruled not accepted / reseeded. INTENDED.
    OperatorRuling,
    /// Row 23 — the held resolver's third unanswered attempt. TODAY.
    ResendAttemptsSpent,
    /// Row 26 (the planner's ruling on ORACLE-1, 2026-12-22) — a person ruled `Accepted` a
    /// document the tax service does not hold, and production stopped the register over THAT
    /// document ([`false_ruling_stop`]). INTENDED.
    FalseAcceptedRuling,
}

impl Cause {
    pub fn today(self) -> bool {
        matches!(
            self,
            Cause::UnknownServerCode
                | Cause::ShiftDocumentUnanswered
                | Cause::ForkAfterLostCodesAnswer
                | Cause::ForkAfterUnresolvedSend
                | Cause::ResendAttemptsSpent
        )
    }
}

/// What the table says a step may do to the register it stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    Person(Cause),
    /// The register owes a return to work.
    Heals,
    /// No cause allows the stop — red at once.
    Never,
}

/// One leaf a step's wire call consumed. `Internal`: the simulated service's queue was empty
/// (its typed "over-call" error).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Leaf {
    Ack,
    NotFound,
    Reject,
    /// `-13`: the register is not registered.
    NotRegistered,
    Timeout,
    Superseded,
    Held,
    BadHashPrev,
    Unknown,
    Lost(PeerTruth),
    Internal,
}

impl From<WireResponse> for Leaf {
    fn from(w: WireResponse) -> Self {
        match w {
            WireResponse::Ack => Leaf::Ack,
            WireResponse::Reject => Leaf::Reject,
            WireResponse::NotRegistered => Leaf::NotRegistered,
            WireResponse::Timeout => Leaf::Timeout,
            WireResponse::Superseded => Leaf::Superseded,
            WireResponse::BadHashPrev => Leaf::BadHashPrev,
            WireResponse::NotFound => Leaf::NotFound,
            WireResponse::UnknownStatus(_) => Leaf::Unknown,
            WireResponse::HeldWithPeer(_) => Leaf::Held,
            WireResponse::LostWithPeer(t) => Leaf::Lost(t),
            WireResponse::Aimed { how, .. } => match how {
                crate::op::Aim::Unreadable => Leaf::Superseded,
                crate::op::Aim::NotRegistered => Leaf::NotRegistered,
                crate::op::Aim::SignerNotRegistered | crate::op::Aim::SessionRefused => {
                    Leaf::Reject
                }
            },
        }
    }
}

/// The table's step kinds (design §2's definitions).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// An online sale / return / service cash / cash advance (and a paid receipt or an L5 probe
    /// on an online node).
    OnlineDoc,
    /// An online shift open / Z (and the automatic Z on an online node).
    ShiftDoc,
    /// A drain or a go-online (and the reality lane's drains).
    Delivery,
    Crash,
    Reboot,
    /// A codes request, whatever its answer.
    Replenish,
    Operator(OperatorResolutionKind),
    HeldResolve,
    /// Rows 24, 25 — offline issuance, a report, a basket, the clock, the invalid intents, going
    /// offline, the senior's Z, the automatic Z offline, a request the gateway refuses.
    Quiet,
}

/// Design §2 — the table, verbatim in its classes. `rec` is the register's record so far (row 17
/// reads it). Returns the class and the row it came from.
pub fn classify(kind: Kind, leaves: &[Leaf], rec: &RegRecord) -> (Class, u8) {
    let any = |f: &dyn Fn(Leaf) -> bool| leaves.iter().copied().any(f);
    let lost = |l: Leaf| matches!(l, Leaf::Lost(_) | Leaf::Timeout);
    match kind {
        Kind::OnlineDoc => {
            if any(&|l| matches!(l, Leaf::Superseded | Leaf::Held)) {
                (Class::Person(Cause::UnusableReply), 5)
            } else if any(&|l| l == Leaf::BadHashPrev) {
                (Class::Person(Cause::ChainRefused), 6)
            } else if any(&|l| l == Leaf::Unknown) {
                (Class::Person(Cause::UnknownServerCode), 7)
            } else if any(&lost) {
                (Class::Heals, 3)
            } else if any(&|l| matches!(l, Leaf::Reject | Leaf::NotRegistered)) {
                (Class::Never, 2)
            } else if any(&|l| l == Leaf::NotFound) {
                (Class::Never, 4)
            } else if any(&|l| l == Leaf::Internal) {
                (Class::Never, 0)
            } else {
                (Class::Never, 1)
            }
        }
        Kind::ShiftDoc => {
            if any(&|l| l == Leaf::BadHashPrev) {
                (Class::Person(Cause::ChainRefused), 10)
            } else if any(&|l| {
                lost(l)
                    || matches!(
                        l,
                        Leaf::Superseded | Leaf::Held | Leaf::NotFound | Leaf::Unknown
                    )
            }) {
                (Class::Person(Cause::ShiftDocumentUnanswered), 9)
            } else if any(&|l| matches!(l, Leaf::Reject | Leaf::NotRegistered)) {
                // Round 2 (the planner's ruling): a refused online shift open is `Heals` at once —
                // production quarantines the never-opened shift and the register can open again.
                (Class::Heals, 8)
            } else if any(&|l| l == Leaf::Internal) {
                (Class::Never, 0)
            } else {
                (Class::Never, 1)
            }
        }
        Kind::Delivery => {
            if any(&|l| l == Leaf::Reject) {
                (Class::Person(Cause::DeliveryRefused), 11)
            } else if any(&|l| l == Leaf::BadHashPrev) {
                (Class::Person(Cause::ChainRefused), 12)
            } else if any(&|l| matches!(l, Leaf::Superseded | Leaf::Held)) {
                (Class::Person(Cause::UnusableReply), 13)
            } else if any(&|l| l == Leaf::Unknown) {
                (Class::Person(Cause::UnknownServerCode), 14)
            } else if any(&|l| l == Leaf::NotRegistered) {
                // The operator's decision about `-13` (`PRRO_GATE-6ax5`): it is said of the
                // register, not of the document, which rests until the register is registered
                // again. Row 27.
                (Class::Heals, 27)
            } else if any(&|l| lost(l) || matches!(l, Leaf::NotFound | Leaf::Internal)) {
                (Class::Heals, 15)
            } else {
                (Class::Never, 1)
            }
        }
        Kind::Crash => (Class::Heals, 16),
        Kind::Reboot => {
            if rec.crashed_or_lost || rec.debts > 0 {
                (Class::Heals, 17)
            } else {
                (Class::Never, 17)
            }
        }
        // Row 18: a codes request stops nothing, its answer lost or not. Row 19 judges no step of
        // its own: it names a cause of a later `-12` ([`codes_answer_rests_lost`]).
        Kind::Replenish => (Class::Never, 18),
        Kind::Operator(OperatorResolutionKind::Accepted) => (Class::Never, 21),
        Kind::Operator(_) => (Class::Person(Cause::OperatorRuling), 22),
        Kind::HeldResolve => (Class::Never, 23),
        Kind::Quiet => (Class::Never, 24),
    }
}

/// `KNOWN_STOPS` — findings (production contradicting a row of the table), each masked under its
/// NARROWEST condition so the suite stays green while the finding is open. Every entry is a
/// finding of the report. (Round 2: FINDING-2 was the definition's error and is gone — see
/// [`shift_stop`]; NOT-IN-TABLE-1 is no row — an unscripted send is "forced by the interpreter",
/// [`RegRecord::unscripted`].)
///
/// Empty since 2026-12-22: FINDING-1 and FINDING-3 are fixed in the product, and their minimal
/// cases run in `directed`.
const KNOWN_STOPS: &[KnownStop] = &[];

/// One masked finding: its name and the condition it masks (an S1a red: the step's kind, leaves
/// and row; an S1b red: the register's record and what is not WORKING).
pub struct KnownStop {
    pub name: &'static str,
    pub masks: fn(&Red) -> bool,
}

/// A red the oracle is about to raise, as `KNOWN_STOPS` sees it (what no mask reads now stays for
/// the next one).
#[allow(dead_code)]
#[derive(Debug)]
pub enum Red<'a> {
    /// S1a: a step stopped a register and the table says `Never`.
    Stop {
        kind: Kind,
        leaves: &'a [Leaf],
        row: u8,
        op: &'a str,
        mode: &'a str,
        shift: &'a str,
        /// The register's record before the step (row 19's arming among it).
        rec: &'a RegRecord,
    },
    /// S1b: a register with no `Person` record is not WORKING after the settle.
    NotWorking { rec: &'a RegRecord, why: &'a str },
}

fn known_stop(red: &Red) -> Option<&'static str> {
    KNOWN_STOPS.iter().find(|k| (k.masks)(red)).map(|k| k.name)
}

/// Append `text` to `$CARGO_TARGET_TMPDIR/<file>` (best effort): the build server's runner keeps
/// only the first 300 characters of a line of the test's output, so the whole failure (the
/// register's steps) and the lanes' lines are kept here too.
fn append_to(file: &str, text: &str) {
    let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join(file);
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        use std::io::Write as _;
        let _ = writeln!(f, "{text}");
    }
}

/// Raise a red: the whole text to the failures file (one block per red; shrinking writes one per
/// tried case — the shortest is the minimal one), a one-line panic.
fn red(short: String, steps: &[String]) -> ! {
    let lane = with_case(|c| c.lane).unwrap_or("?");
    let input = with_case(|c| c.input.clone())
        .flatten()
        .unwrap_or_else(|| "(not recorded)".to_string());
    append_to(
        "stop_oracle_failures.txt",
        &format!(
            "=== {lane} ({} steps): {short}\n  input: {input}\n{}",
            steps.len(),
            steps
                .iter()
                .enumerate()
                .map(|(i, s)| format!("  {i}: {s}"))
                .collect::<Vec<_>>()
                .join("\n")
        ),
    );
    panic!(
        "{short} [{} steps; see stop_oracle_failures.txt]",
        steps.len()
    );
}

// ─── The case's record (S1a), the lane's totals ─────────────────────────────────────────────

/// One register's history in the case, as S1a records it.
#[derive(Debug, Default, Clone)]
pub struct RegRecord {
    /// `Person` records, in order.
    pub causes: Vec<Cause>,
    /// `Heals` debts recorded.
    pub debts: usize,
    /// Row 17 — the case put a crash or a lost answer on this register.
    pub crashed_or_lost: bool,
    /// Row 19 — after the register's last step a codes request rests with its answer lost and not
    /// settled ([`codes_answer_rests_lost`]), whichever step left it so.
    pub armed_codes_fork: bool,
    /// Row 20 — a send the tax service took unseen rests unresolved.
    pub armed_unresolved_send: bool,
    /// Every step on the register with what it consumed and the stop it made, for the failure text.
    pub history: Vec<String>,
    /// The interpreter FORCED the register into a state production cannot make (its
    /// `OfflineSellDuringGoingOnline` writes `GOING_ONLINE` over a register not stopped,
    /// `interp::offline_sell_during_going_online`; its `SellWithClosedShift` writes the shift
    /// `CLOSED`, `FuzzCtx::force_shift_closed`) — the lane's own terminal calls what follows a
    /// forced-mode artifact (`TerminalVerdict::ArtifactNoResend`). S1b cannot hold production to
    /// a state it never made: skipped for the register, and counted.
    pub forced: bool,
    /// Known stops (`KNOWN_STOPS`) S1a met on the register: such a register is not held to
    /// WORKING either (its stop is the known finding's).
    pub masked: Vec<&'static str>,
    /// Round 2 — a step the interpreter ran with nothing scripted stopped the register: its send
    /// consumed only the stub's queue-empty `Internal` (an offline-issuance op on an online node,
    /// `interp::offline_sell` and its siblings lay nothing). Forced by the interpreter: the stop
    /// is not judged and S1b is skipped for the register; counted apart.
    pub unscripted: bool,
    /// Row 26 — the documents (lower hex ids) a person's `Accepted` ruling released in the case,
    /// true or false: [`false_ruling_stop`] asks the simulated service which.
    pub accepted_rulings: BTreeSet<String>,
}

struct CaseState {
    lane: &'static str,
    regs: HashMap<String, RegRecord>,
    /// Nesting of [`watch_begin`]: only the outermost step is judged (the reality lane judges its
    /// plan; the `s3_step` inside it is not a step of its own).
    depth: u32,
    /// The case's generated input as the lane drew it (`Debug`), for the failures file.
    input: Option<String>,
}

/// Per lane, over its cases.
#[derive(Default)]
struct LaneTotals {
    cases: usize,
    causes: BTreeMap<Cause, usize>,
    diverged: usize,
    /// Why the diverged registers diverged (the simulated service's first divergence reason).
    diverged_why: BTreeMap<String, usize>,
    forced: usize,
    /// Cases with a register an unscripted send stopped ([`RegRecord::unscripted`]).
    unscripted: usize,
    masked: BTreeMap<&'static str, usize>,
    /// Shifts whose close by the interpreter's shortcut the ledger scan excused (`oracle::scan`).
    shortcut_excused: usize,
    rounds: Vec<usize>,
    /// Cases whose settle did not bring every owing register to WORKING (a fixed point or
    /// [`MAX_ROUNDS`]): red, or a known stop.
    unreached: usize,
    issued_past_unresolved: usize,
}

impl LaneTotals {
    fn line(&self, lane: &str) -> String {
        let pct = |n: usize| {
            if self.cases == 0 {
                0.0
            } else {
                100.0 * n as f64 / self.cases as f64
            }
        };
        let causes: Vec<String> = self
            .causes
            .iter()
            .map(|(c, n)| {
                if c.today() {
                    format!("{c:?} {n} (TODAY, {:.1}% of cases)", pct(*n))
                } else {
                    format!("{c:?} {n}")
                }
            })
            .collect();
        let bucket =
            |lo: usize, hi: usize| self.rounds.iter().filter(|r| **r > lo && **r <= hi).count();
        let zero = self.rounds.iter().filter(|r| **r == 0).count();
        format!(
            "stop-oracle lane {lane}: cases {}; diverged (S1b/S2 skipped) {} ({:.1}%); \
             diverged registers by reason {:?}; \
             forced by the interpreter (S1b skipped) {} ({:.1}%); \
             an unscripted send stopped a register (forced by the interpreter, not judged) {} \
             ({:.1}%); person causes [{}]; TODAY percentages are shares of the lane's GENERATED \
             cases, not of real life — no field rate; known stops {:?}; \
             shifts the shortcut closed over dead closing documents (scan excused) {}; \
             documents issued past an unresolved send {}; \
             settle rounds max {} — 0: {zero}, ≤2: {}, ≤8: {}, ≤30: {}, ≤90: {}, not reached: {}",
            self.cases,
            self.diverged,
            pct(self.diverged),
            self.diverged_why,
            self.forced,
            pct(self.forced),
            self.unscripted,
            pct(self.unscripted),
            causes.join(", "),
            self.masked,
            self.shortcut_excused,
            self.issued_past_unresolved,
            self.rounds.iter().max().copied().unwrap_or(0),
            bucket(0, 2),
            bucket(2, 8),
            bucket(8, 30),
            bucket(30, 90),
            self.unreached,
        )
    }
}

/// The lanes' totals of this thread; printed when the thread (the lane's test) ends.
struct Totals(BTreeMap<&'static str, LaneTotals>);

impl Drop for Totals {
    fn drop(&mut self) {
        for (lane, t) in &self.0 {
            if t.cases == 0 {
                continue;
            }
            let line = t.line(lane);
            // `TRACE`: the build server's runner keeps the lines that carry it (cut at 300).
            for part in line.split("; ") {
                eprintln!("TRACE {lane}: {part}");
            }
            append_to("stop_oracle_lanes.txt", &line);
        }
    }
}

thread_local! {
    static CASE: RefCell<Option<CaseState>> = const { RefCell::new(None) };
    static TOTALS: RefCell<Totals> = const { RefCell::new(Totals(BTreeMap::new())) };
}

/// A lane's case: the stop oracle runs while this lives (a lane's test body holds one for the
/// case it runs).
pub struct CaseGuard {
    lane: &'static str,
}

/// Start a case of `lane`.
pub fn case(lane: &'static str) -> CaseGuard {
    CASE.with(|c| {
        *c.borrow_mut() = Some(CaseState {
            lane,
            regs: HashMap::new(),
            depth: 0,
            input: None,
        })
    });
    CaseGuard { lane }
}

impl CaseGuard {
    /// Record the case's generated input (the lane's proptest values, `Debug`): a red writes it
    /// to the failures file with the register's steps — proptest's own seed line goes to the
    /// lane's regressions file in the worktree the run used, and the build server's runner drops
    /// it from the output.
    pub fn input(&self, input: String) {
        with_case(|c| c.input = Some(input));
    }
}

impl Drop for CaseGuard {
    fn drop(&mut self) {
        CASE.with(|c| *c.borrow_mut() = None);
        let _ = self.lane;
    }
}

fn with_case<R>(f: impl FnOnce(&mut CaseState) -> R) -> Option<R> {
    CASE.with(|c| c.borrow_mut().as_mut().map(f))
}

fn with_totals(lane: &'static str, f: impl FnOnce(&mut LaneTotals)) {
    TOTALS.with(|t| f(t.borrow_mut().0.entry(lane).or_default()));
}

/// The register's record so far (a copy).
pub fn record_of(fn_id: &str) -> RegRecord {
    with_case(|c| c.regs.get(fn_id).cloned().unwrap_or_default()).unwrap_or_default()
}

fn update_record(fn_id: &str, f: impl FnOnce(&mut RegRecord)) {
    with_case(|c| f(c.regs.entry(fn_id.to_string()).or_default()));
}

// ─── Reading the register ───────────────────────────────────────────────────────────────────

/// `(mode, shift_state)` of the register's `node_state` row.
async fn node_of(pool: &SqlitePool, fn_id: &str) -> (String, String) {
    sqlx::query_as("SELECT mode, shift_state FROM node_state WHERE fiscal_number = ?")
        .bind(fn_id)
        .fetch_one(pool)
        .await
        .expect("the register's node_state")
}

/// Design §1 — `stopped(r)`: the node `STOP_MODE` / `BLOCKED` / `CRYPTO_DEGRADED`, or the
/// register's shift stops it ([`shift_stop`]).
pub async fn stopped(ctx: &FuzzCtx) -> bool {
    let (mode, _) = node_of(&ctx.pool, ctx.fn_id()).await;
    matches!(mode.as_str(), "STOP_MODE" | "BLOCKED" | "CRYPTO_DEGRADED")
        || shift_stop(ctx).await.is_some()
}

/// The planner's ruling of round 2 (FINDING-2 was the definition's error): a shift in manual
/// reconciliation or `ERROR` stops the register only when it is the register's CURRENT shift
/// (`node_state.current_shift_id`), or — with no current shift — when production itself refuses
/// to open a new shift because of it: its own shift-open check lets a register open from the
/// projection `CREATED` / `CLOSED` / `ERROR` only (`inline.rs` `own_shift_lets_it_open`; the
/// register's own detached shift does not count), so the projection in manual reconciliation
/// refuses. A quarantined refused shift open (`ERROR`, no longer pointed to) is no stop. `Some`
/// names the stopping shift.
async fn shift_stop(ctx: &FuzzCtx) -> Option<String> {
    let (current, projection): (Option<String>, String) = sqlx::query_as(
        "SELECT (SELECT s.state FROM shifts s WHERE s.shift_id = ns.current_shift_id), \
                ns.shift_state \
         FROM node_state ns WHERE ns.fiscal_number = ?",
    )
    .bind(ctx.fn_id())
    .fetch_one(&ctx.pool)
    .await
    .expect("the register's current shift");
    match current {
        Some(state) if matches!(state.as_str(), "REQUIRES_MANUAL_RECONCILIATION" | "ERROR") => {
            Some(format!("current shift {state} (node shift {projection})"))
        }
        Some(_) => None,
        None if projection == "REQUIRES_MANUAL_RECONCILIATION" => Some(format!(
            "no current shift, node shift {projection}: a new shift cannot be opened"
        )),
        None => None,
    }
}

/// Design §1 — WORKING: node `ONLINE`; no unresolved delivery reservation; no offline session
/// `OPENING` / `OPEN` / `DRAINING`; no document `PREPARED` / `SIGNED` / `ENCRYPTED` / `SENDING` /
/// `SENT` / `KVT1` / `KVT2` / `ERROR_RETRYABLE` / `OFFLINE_LOCAL_ACK`; and (round 2) the register can
/// work its shift: no [`shift_stop`]. `Err` names what is not.
pub async fn working(ctx: &FuzzCtx) -> Result<(), String> {
    let (mode, shift) = node_of(&ctx.pool, ctx.fn_id()).await;
    let mut not = Vec::new();
    if mode != "ONLINE" {
        not.push(format!("node {mode} (shift {shift})"));
    }
    let reservations = ctx.active_reservation_count().await;
    if reservations > 0 {
        not.push(format!("{reservations} unresolved delivery reservation(s)"));
    }
    let sessions: Vec<String> = sqlx::query_scalar(
        "SELECT state FROM offline_sessions WHERE fiscal_number = ? \
         AND state IN ('OPENING', 'OPEN', 'DRAINING')",
    )
    .bind(ctx.fn_id())
    .fetch_all(&ctx.pool)
    .await
    .expect("the register's sessions");
    if !sessions.is_empty() {
        not.push(format!("offline session(s) {sessions:?}"));
    }
    let docs: Vec<(i64, String, String)> = sqlx::query_as(
        "SELECT lnd, doc_type, state FROM fiscal_documents WHERE fiscal_number = ? \
         AND state IN ('PREPARED', 'SIGNED', 'ENCRYPTED', 'SENDING', 'SENT', 'KVT1', 'KVT2', \
                       'ERROR_RETRYABLE', 'OFFLINE_LOCAL_ACK') ORDER BY lnd",
    )
    .bind(ctx.fn_id())
    .fetch_all(&ctx.pool)
    .await
    .expect("the register's documents");
    if !docs.is_empty() {
        not.push(format!("documents (lnd, type, state) {docs:?}"));
    }
    if let Some(why) = shift_stop(ctx).await {
        not.push(why);
    }
    if not.is_empty() {
        Ok(())
    } else {
        Err(not.join("; "))
    }
}

// ─── S1a — the step watch ───────────────────────────────────────────────────────────────────

/// What [`watch_begin`] saw before a step.
pub struct Watch {
    fn_id: String,
    stopped_before: bool,
    online_before: bool,
    mode_before: String,
    sends: usize,
    lasts: usize,
    docs: i64,
    /// The documents a drain finds: what an aimed answer is counted over (`op::aimed_at`).
    cohort: usize,
    /// The document of the hold resting before the step (what an operator's ruling is about).
    held: Option<String>,
    /// The register's documents in manual reconciliation before the step.
    manual: BTreeSet<String>,
}

/// Before a step on `ctx`: `None` without a lane case, or inside an outer step.
pub async fn watch_begin(ctx: &FuzzCtx) -> Option<Watch> {
    let outer = with_case(|c| {
        c.depth += 1;
        c.depth == 1
    })?;
    if !outer {
        return None;
    }
    let (mode, _) = node_of(&ctx.pool, ctx.fn_id()).await;
    Some(Watch {
        fn_id: ctx.fn_id().to_string(),
        stopped_before: stopped(ctx).await,
        online_before: mode == "ONLINE",
        mode_before: mode,
        sends: ctx.send_calls(),
        lasts: ctx.last_calls(),
        docs: ctx.observed_doc_count().await,
        cohort: ctx.full_drain_cohort_count().await,
        held: held_document(ctx).await,
        manual: manual_documents(ctx).await,
    })
}

/// The document (lower hex id) of the register's resting hold.
async fn held_document(ctx: &FuzzCtx) -> Option<String> {
    let (reservation, _) = ctx.active_held_reservation().await?;
    let doc = sqlx::query_scalar(
        "SELECT lower(hex(document_id)) FROM delivery_reservation WHERE reservation_id = ?",
    )
    .bind(&reservation[..])
    .fetch_one(&ctx.pool)
    .await
    .expect("the held document");
    Some(doc)
}

/// The register's documents (lower hex ids) in manual reconciliation.
async fn manual_documents(ctx: &FuzzCtx) -> BTreeSet<String> {
    let docs: Vec<String> = sqlx::query_scalar(
        "SELECT lower(hex(document_id)) FROM fiscal_documents \
         WHERE fiscal_number = ? AND state = 'REQUIRES_MANUAL_RECONCILIATION'",
    )
    .bind(ctx.fn_id())
    .fetch_all(&ctx.pool)
    .await
    .expect("the register's documents in manual reconciliation");
    docs.into_iter().collect()
}

/// Row 26 — is the stop the step made a person's false `Accepted` ruling? Only when the step sent
/// exactly ONE document to manual reconciliation, a person ruled that very document `Accepted`
/// earlier in the case, the simulated service does not hold it (by its own record of what it
/// issued; one issue it cannot name, and the answer is no), and nothing else stops the register: the
/// node is in `STOP_MODE`, no hold rests, no shift stops it. A ruling that was true, or a stop over
/// any other document, stays with the step's own row.
async fn false_ruling_stop(ctx: &FuzzCtx, before: &Watch, rec: &RegRecord, mode: &str) -> bool {
    let after = manual_documents(ctx).await;
    let mut sent_to_manual = after.difference(&before.manual);
    let (Some(doc), None) = (sent_to_manual.next(), sent_to_manual.next()) else {
        return false;
    };
    mode == "STOP_MODE"
        && rec.accepted_rulings.contains(doc)
        && service_does_not_hold(ctx, doc)
        && ctx.active_held_reservation().await.is_none()
        && shift_stop(ctx).await.is_none()
}

/// Does the register's simulated service KNOW it holds no document `doc`?
fn service_does_not_hold(ctx: &FuzzCtx, doc: &str) -> bool {
    crate::oracle::wire_log(&ctx.pool, ctx.fn_id()).is_some_and(|(_, issues)| {
        issues
            .iter()
            .all(|i| i.document_id.as_deref().is_some_and(|d| d != doc))
    })
}

/// What the step was, for [`watch_end`].
pub enum Step<'a> {
    /// A step of the slice-3 alphabet (every lane but the reality lane).
    S3(&'a S3Op),
    /// A reality-lane step, judged by its plan: `refused` = the server's predicted refusal of the
    /// document the step puts on the wire; `drain_halt` = the plan is a drain the server refuses.
    Reality {
        op: Option<&'a S3Op>,
        refused: bool,
        drain: bool,
        drain_halt: bool,
        label: &'a str,
    },
}

/// How the interpreter lays a step's script into the stub's queues.
#[derive(Clone, Copy)]
enum Layout {
    /// `interp::load_script`: position 0 the send, the rest `lastChk`.
    Plain,
    /// `interp::load_drain_script`: `[Ack, Ack, ..]` one Ack pair per cohort document; `[Reject,
    /// ..]` one send; otherwise [`Layout::Plain`].
    Drain,
    /// `interp::held_resolve`: the first leaf the (re)send; `lastChk` from the server.
    HeldResolve,
}

/// The leaves a step's `sends` / `lasts` wire calls consumed from `script` laid out as `layout`
/// (a call past the laid queue consumed the stub's `Internal`); `cohort` — what the drain found.
fn consumed(
    script: &[WireResponse],
    layout: Layout,
    cohort: usize,
    sends: usize,
    lasts: usize,
) -> Vec<Leaf> {
    let ack_pairs = matches!(script, [WireResponse::Ack, WireResponse::Ack, ..]);
    let (send_q, last_q): (Vec<WireResponse>, Vec<WireResponse>) = match layout {
        Layout::Drain if ack_pairs => (
            vec![WireResponse::Ack; sends],
            vec![WireResponse::Ack; lasts],
        ),
        Layout::Drain
            if matches!(
                script.first(),
                Some(WireResponse::Reject | WireResponse::NotRegistered)
            ) =>
        {
            (script.first().copied().into_iter().collect(), Vec::new())
        }
        Layout::HeldResolve => (script.first().copied().into_iter().collect(), Vec::new()),
        _ if matches!(script, [WireResponse::Aimed { .. }, ..]) => {
            let taken = match script {
                [WireResponse::Aimed { from_end, .. }, ..] => {
                    crate::op::aimed_at(*from_end, cohort)
                }
                _ => 0,
            };
            let mut send_q = vec![WireResponse::Ack; taken];
            send_q.extend(script.first().copied());
            (send_q, vec![WireResponse::Ack; taken])
        }
        _ => (
            script.first().copied().into_iter().collect(),
            script.iter().skip(1).copied().collect(),
        ),
    };
    let mut out: Vec<Leaf> = send_q.iter().take(sends).map(|w| Leaf::from(*w)).collect();
    if sends > send_q.len() {
        out.push(Leaf::Internal);
    }
    if !matches!(layout, Layout::HeldResolve) {
        out.extend(last_q.iter().take(lasts).map(|w| Leaf::from(*w)));
        if lasts > last_q.len() {
            out.push(Leaf::Internal);
        }
    }
    out
}

/// The table's kind of an op of the existing alphabet, and its script and layout.
fn kind_of_op(op: &Op, online: bool) -> (Kind, Vec<WireResponse>, Layout) {
    let ack = vec![WireResponse::Ack, WireResponse::Ack];
    match op {
        Op::OnlineSell(s)
        | Op::OnlineReturn(s)
        | Op::OnlineServiceIn(s)
        | Op::OnlineServiceOut(s)
        | Op::OnlineEpz(s) => (Kind::OnlineDoc, s.0.clone(), Layout::Plain),
        Op::PaidSell(_) | Op::PaidReturn(_) | Op::L5Probe(_) if online => {
            (Kind::OnlineDoc, ack, Layout::Plain)
        }
        Op::Rounded(_, s) if online => (Kind::OnlineDoc, s.0.clone(), Layout::Plain),
        // An offline issuance on an ONLINE node is an online document: the interpreter runs it
        // through the write path with a stub it laid nothing in (`interp::offline_sell`: "the
        // offline branch never touches the wire"), so its send consumes the stub's `Internal`.
        Op::OfflineSell
        | Op::OfflineReturn
        | Op::OfflineServiceIn
        | Op::OfflineServiceOut
        | Op::OfflineEpz
            if online =>
        {
            (Kind::OnlineDoc, Vec::new(), Layout::Plain)
        }
        Op::OfflineShiftOpen | Op::OfflineZReport if online => {
            (Kind::ShiftDoc, Vec::new(), Layout::Plain)
        }
        Op::OnlineShiftOpen(s) | Op::OnlineZReport(s) => {
            (Kind::ShiftDoc, s.0.clone(), Layout::Plain)
        }
        Op::AutoZTick if online => (Kind::ShiftDoc, ack, Layout::Plain),
        Op::Drain(s) | Op::GoOnline(s) => (Kind::Delivery, s.0.clone(), Layout::Drain),
        Op::RepeatDrain | Op::GoOnlineWithoutBacklog => (Kind::Delivery, Vec::new(), Layout::Drain),
        Op::Crash(_) | Op::CrashSend(_) => (Kind::Crash, Vec::new(), Layout::Plain),
        Op::Reboot | Op::RepeatReboot => (Kind::Reboot, Vec::new(), Layout::Plain),
        Op::Replenish(_) => (Kind::Replenish, Vec::new(), Layout::Plain),
        Op::OperatorComplete(k) => (Kind::Operator(*k), Vec::new(), Layout::Plain),
        Op::HeldResolve(s) => (Kind::HeldResolve, s.0.clone(), Layout::HeldResolve),
        _ => (Kind::Quiet, Vec::new(), Layout::Plain),
    }
}

/// After a step on `ctx` (the outermost one): S1a — a stop the step made is classified by the
/// table and recorded (or is red); the record's flags move; S2's per-step half.
pub async fn watch_end(w: Option<Watch>, ctx: &FuzzCtx, step: Step<'_>) {
    if with_case(|c| c.depth = c.depth.saturating_sub(1)).is_none() {
        return;
    }
    let Some(w) = w else { return };
    let sends = ctx.send_calls().saturating_sub(w.sends);
    let lasts = ctx.last_calls().saturating_sub(w.lasts);
    let (kind, leaves, op_label, op) = match &step {
        Step::S3(S3Op::Core(op)) => {
            let (kind, script, layout) = kind_of_op(op, w.online_before);
            (
                kind,
                consumed(&script, layout, w.cohort, sends, lasts),
                format!("{op:?}"),
                Some(op),
            )
        }
        Step::S3(other) => (Kind::Quiet, Vec::new(), format!("{other:?}"), None),
        Step::Reality {
            op,
            refused,
            drain,
            drain_halt,
            label,
        } => {
            let core = match op {
                Some(S3Op::Core(op)) => Some(op),
                _ => None,
            };
            let (kind, leaves) = if *drain {
                let leaves = if *drain_halt {
                    vec![Leaf::Reject]
                } else {
                    vec![Leaf::Ack; sends]
                };
                (Kind::Delivery, leaves)
            } else {
                match core {
                    Some(op) => {
                        let (kind, script, layout) = kind_of_op(op, w.online_before);
                        let leaves = if *refused {
                            vec![Leaf::Reject]
                        } else {
                            consumed(&script, layout, w.cohort, sends, lasts)
                        };
                        (kind, leaves)
                    }
                    None => (Kind::Quiet, Vec::new()),
                }
            };
            (kind, leaves, format!("reality {label}: {op:?}"), core)
        }
    };
    let rec = record_of(&w.fn_id);
    let now_stopped = stopped(ctx).await;
    let mut note = String::new();
    let unscripted = matches!(kind, Kind::OnlineDoc | Kind::ShiftDoc)
        && !leaves.is_empty()
        && leaves.iter().all(|l| *l == Leaf::Internal);
    if now_stopped && !w.stopped_before && unscripted {
        // Round 2 (the planner's ruling on NOT-IN-TABLE-1): an op the interpreter ran with nothing
        // scripted, whose send got only the stub's queue-empty `Internal`, is "forced by the
        // interpreter" — not judged, the register not held to WORKING, counted on its own.
        update_record(&w.fn_id, |r| r.unscripted = true);
        note = " → stopped: unscripted send (forced by the interpreter, not judged)".to_string();
    } else if now_stopped && !w.stopped_before {
        let (mode, shift) = node_of(&ctx.pool, ctx.fn_id()).await;
        let (class, row) = match classify(kind, &leaves, &rec) {
            by_step @ (Class::Person(_), _) => by_step,
            _ if false_ruling_stop(ctx, &w, &rec, &mode).await => {
                (Class::Person(Cause::FalseAcceptedRuling), 26)
            }
            by_step => by_step,
        };
        match class {
            Class::Person(cause) => {
                update_record(&w.fn_id, |r| r.causes.push(cause));
                note = format!(" → stopped: Person({cause:?}) row {row}");
            }
            Class::Heals => {
                update_record(&w.fn_id, |r| r.debts += 1);
                note = format!(" → stopped: Heals row {row}");
            }
            Class::Never => {
                let seen = Red::Stop {
                    kind,
                    leaves: &leaves,
                    row,
                    op: &op_label,
                    mode: &mode,
                    shift: &shift,
                    rec: &rec,
                };
                match known_stop(&seen) {
                    Some(name) => {
                        update_record(&w.fn_id, |r| r.masked.push(name));
                        note = format!(" → stopped: masked {name}");
                        if let Some(lane) = with_case(|c| c.lane) {
                            with_totals(lane, |t| *t.masked.entry(name).or_default() += 1);
                        }
                    }
                    None => {
                        let row_text = if row == 0 {
                            "not in the table".to_string()
                        } else {
                            format!("row {row}")
                        };
                        red(
                            format!(
                                "S1a: {op_label} stopped register {}: no cause allows it \
                                 ({kind:?}, {row_text}) — leaves consumed {leaves:?}; mode \
                                 {mode}, shift {shift}",
                                w.fn_id
                            ),
                            &rec.history,
                        );
                    }
                }
            }
        }
    }
    // The record's flags (row 17, 19, 20, 23) — whatever the step did to the stop.
    let lost = leaves
        .iter()
        .any(|l| matches!(l, Leaf::Lost(_) | Leaf::Timeout));
    let took = leaves.contains(&Leaf::Lost(PeerTruth::Took))
        || matches!(op, Some(Op::CrashSend(PeerTruth::Took)));
    let refused_12 = leaves.contains(&Leaf::BadHashPrev);
    let unresolved_after = ctx.active_reservation_count().await > 0;
    let minted_on_wire = matches!(kind, Kind::OnlineDoc | Kind::ShiftDoc)
        && sends > 0
        && ctx.observed_doc_count().await > w.docs;
    let attempts_spent = matches!(kind, Kind::HeldResolve)
        && sends > 0
        && matches!(leaves.first(), Some(Leaf::Lost(_)))
        && third_attempt_of_last_send(ctx).await;
    // Row 26 — the ruling released the hold (a refused ruling leaves it resting).
    let ruled_accepted = match &w.held {
        Some(doc)
            if matches!(kind, Kind::Operator(OperatorResolutionKind::Accepted))
                && held_document(ctx).await.is_none() =>
        {
            Some(doc.clone())
        }
        _ => None,
    };
    let codes_lost = codes_answer_rests_lost(ctx).await;
    let lane = with_case(|c| c.lane);
    let (mode_after, shift_after) = node_of(&ctx.pool, ctx.fn_id()).await;
    let forced = match op {
        Some(Op::OfflineSellDuringGoingOnline) => {
            !matches!(w.mode_before.as_str(), "STOP_MODE" | "BLOCKED")
        }
        Some(Op::SellWithClosedShift) => true,
        _ => false,
    };
    update_record(&w.fn_id, |r| {
        if matches!(kind, Kind::Crash) || lost {
            r.crashed_or_lost = true;
        }
        r.forced |= forced;
        r.accepted_rulings.extend(ruled_accepted);
        // Before the `-12` below: an online document and a drain settle the lost answer first, so a
        // refusal over a request settled in this very step is not its fork.
        r.armed_codes_fork = codes_lost;
        if r.armed_unresolved_send && minted_on_wire {
            if let Some(lane) = lane {
                with_totals(lane, |t| t.issued_past_unresolved += 1);
            }
        }
        if refused_12 {
            if r.armed_codes_fork {
                r.causes.push(Cause::ForkAfterLostCodesAnswer);
            }
            if r.armed_unresolved_send {
                r.causes.push(Cause::ForkAfterUnresolvedSend);
            }
        }
        if took {
            r.armed_unresolved_send = true;
        } else if !unresolved_after {
            r.armed_unresolved_send = false;
        }
        if attempts_spent {
            r.causes.push(Cause::ResendAttemptsSpent);
        }
        r.history.push(format!(
            "{op_label} consumed {leaves:?} → {mode_after}/{shift_after}{note}"
        ));
    });
    // S2, per step, BOTH directions (round 2: "counted delivered, the service does not hold it"
    // is named at the step that made it): while the case's simulated service mirrors the chain.
    if !diverged(ctx) {
        if let Err(e) = check_service_holds_issued(ctx, true).await {
            red(
                format!("S2 after {op_label} on register {}: {e}", ctx.fn_id()),
                &record_of(ctx.fn_id()).history,
            );
        }
    }
}

/// Row 19 — does a codes request of the register rest with its answer lost and not settled? By the
/// one reader production's start, drain and next request use (and the lanes' model is synced from),
/// never by the name of the step: which steps leave it so changes with the product. It names a
/// cause beside the `-12`'s own row (6, 10, 12), and excuses no stop by itself.
async fn codes_answer_rests_lost(ctx: &FuzzCtx) -> bool {
    prro::services::offline_sync::offline_code_replenish::outstanding_ambiguity(
        &ctx.pool,
        ctx.fn_id(),
    )
    .await
    .expect("the register's lost codes answer")
    .is_some()
}

/// Row 23 — the document of the register's newest send has had its third wire attempt.
async fn third_attempt_of_last_send(ctx: &FuzzCtx) -> bool {
    let Some((sends, _)) = crate::oracle::wire_log(&ctx.pool, ctx.fn_id()) else {
        return false;
    };
    let Some(doc) = sends.last().and_then(|s| s.document_id.clone()) else {
        return false;
    };
    let attempts = sends
        .iter()
        .filter(|s| s.document_id.as_deref() == Some(doc.as_str()))
        .count() as i64;
    attempts >= prro::services::reconciliation::held_resolution::HELD_RESEND_MAX_WIRE_ATTEMPTS
}

/// Has the lane marked the register's case diverged (the peer's ledger is not the truth)?
fn diverged(ctx: &FuzzCtx) -> bool {
    ctx.peer_diverged().is_some()
}

// ─── S2 — the tax service holds what was issued, once ───────────────────────────────────────

/// The states in which the ledger counts a document issued AND delivered (the tax service's).
const DELIVERED: [&str; 4] = ["SENT", "KVT1", "KVT2", "ACK"];

/// S2 — what the register's simulated tax service issued (its `wire_issues`, in order), against
/// the ledger: every document it holds is one the ledger counts as issued and delivered
/// ([`DELIVERED`]), it holds each at most once (the second fiscal id of
/// `oracle::check_resends_by_bytes`, and `TaxService::assert_nothing_registered_twice` of the
/// directed tests), and it holds them in the ledger's chain order (ascending `lnd`). `at_end`: also
/// every document the ledger counts as issued and delivered is at the service, once. `Ok` for a
/// register without a simulated service.
pub async fn check_service_holds_issued(ctx: &FuzzCtx, at_end: bool) -> Result<(), String> {
    let Some((_, issues)) = crate::oracle::wire_log(&ctx.pool, ctx.fn_id()) else {
        return Ok(());
    };
    let rows: Vec<(String, i64, String, String)> = sqlx::query_as(
        "SELECT lower(hex(document_id)), lnd, doc_type, state FROM fiscal_documents \
         WHERE fiscal_number = ?",
    )
    .bind(ctx.fn_id())
    .fetch_all(&ctx.pool)
    .await
    .expect("the register's documents");
    let ledger: HashMap<&str, (i64, &str, &str)> = rows
        .iter()
        .map(|(d, lnd, t, s)| (d.as_str(), (*lnd, t.as_str(), s.as_str())))
        .collect();
    let mut held: BTreeMap<&str, usize> = BTreeMap::new();
    let mut last_lnd: Option<(i64, &str)> = None;
    for issue in &issues {
        let Some(doc) = issue.document_id.as_deref() else {
            return Err(format!(
                "the tax service issued id {} for a document the ledger cannot name (the send was \
                 not attributable to one SENDING row)",
                issue.id
            ));
        };
        let Some(&(lnd, doc_type, state)) = ledger.get(doc) else {
            return Err(format!(
                "the tax service holds document {doc} the ledger does not have"
            ));
        };
        if !DELIVERED.contains(&state) {
            return Err(format!(
                "the tax service holds document {doc} (lnd {lnd}, {doc_type}) the ledger has in \
                 state {state} — not counted as issued and delivered"
            ));
        }
        *held.entry(doc).or_default() += 1;
        if held[doc] > 1 {
            return Err(format!(
                "the tax service registered document {doc} (lnd {lnd}, {doc_type}) {} times",
                held[doc]
            ));
        }
        if let Some((prev, prev_doc)) = last_lnd {
            if lnd <= prev {
                return Err(format!(
                    "the tax service holds lnd {lnd} ({doc_type}) after lnd {prev} ({prev_doc}) — \
                     not the ledger's chain order"
                ));
            }
        }
        last_lnd = Some((lnd, doc_type));
    }
    if at_end {
        for (doc, lnd, doc_type, state) in &rows {
            if DELIVERED.contains(&state.as_str()) && !held.contains_key(doc.as_str()) {
                return Err(format!(
                    "the ledger counts document {doc} (lnd {lnd}, {doc_type}, {state}) issued and \
                     delivered, and the tax service does not hold it"
                ));
            }
        }
        // An issued offline document of a CLOSED session is delivered by the ledger's own count
        // (the drain closes a session only once its cohort is through).
        let closed: Vec<(String, i64, String, String)> = sqlx::query_as(
            "SELECT lower(hex(fd.document_id)), fd.lnd, fd.doc_type, fd.state \
             FROM fiscal_documents fd JOIN offline_sessions s \
               ON s.offline_session_id = fd.offline_session_id \
             WHERE fd.fiscal_number = ? AND s.state = 'CLOSED' \
               AND fd.state IN ('OFFLINE_LOCAL_ACK', 'SENT', 'KVT1', 'KVT2', 'ACK')",
        )
        .bind(ctx.fn_id())
        .fetch_all(&ctx.pool)
        .await
        .expect("the documents of the closed sessions");
        for (doc, lnd, doc_type, state) in &closed {
            if !held.contains_key(doc.as_str()) {
                return Err(format!(
                    "document {doc} (lnd {lnd}, {doc_type}, {state}) of a CLOSED offline session \
                     is not at the tax service"
                ));
            }
        }
    }
    Ok(())
}

// ─── The all-clear settle ───────────────────────────────────────────────────────────────────

/// The id the fuzzer's simulated tax service gives every document (`interp::SERVER_FISCAL_NO`).
const TAX_SERVICE_ID: &str = "DPS-FN-ONLINE-1";

/// One round of the settle: the clock moves this much (the loops' own cadences: the drain, the
/// return-online probe and the convergence tick every 60 s by default — `config::SupervisorCfg`,
/// `OfflineCfg`; the held probe every 60 s, every 10 s while stopped).
pub const ROUND_SECS: i64 = 60;

/// [`ROUND_SECS`] as a duration.
const ROUND: std::time::Duration = std::time::Duration::from_secs(ROUND_SECS as u64);

/// Design §1 — at most this many rounds.
pub const MAX_ROUNDS: usize = 90;

/// Rounds with nothing moved after which the settle has reached a fixed point (with every
/// register's drain back-off over): the held resend's minimum gap
/// (`held_resolution::HELD_RESEND_MIN_GAP_SECS`) in rounds, and one more.
const STABLE_ROUNDS: usize =
    (prro::services::reconciliation::held_resolution::HELD_RESEND_MIN_GAP_SECS / ROUND_SECS)
        as usize
        + 2;

/// What the loops write, over the case's registers: their node rows, documents, sessions,
/// reservations, and the wire log's length.
async fn fingerprint(regs: &[(&FuzzCtx, bool)]) -> String {
    let mut out = String::new();
    for (ctx, _) in regs {
        let row: (String, Option<String>, Option<String>, Option<String>) = sqlx::query_as(
            "SELECT \
               (SELECT mode || '/' || shift_state FROM node_state WHERE fiscal_number = ?1), \
               (SELECT group_concat(lnd || ':' || state, ',') FROM fiscal_documents \
                 WHERE fiscal_number = ?1), \
               (SELECT group_concat(state, ',') FROM offline_sessions WHERE fiscal_number = ?1), \
               (SELECT group_concat(state || '/' || COALESCE(apply_state, ''), ',') \
                  FROM delivery_reservation WHERE fiscal_number = ?1)",
        )
        .bind(ctx.fn_id())
        .fetch_one(&ctx.pool)
        .await
        .expect("the settle's fingerprint");
        out.push_str(&format!("{row:?}|"));
    }
    let wire: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM transport_trace")
        .fetch_one(&regs[0].0.pool)
        .await
        .expect("the wire log's length");
    out.push_str(&wire.to_string());
    out
}

/// The all-clear tax service of one register: the register's own simulated service (its peer,
/// its rules, its wire log — `ScriptedDps::twin_for`) answering every question from its own
/// ledger: a send is accepted unless the peer's own enabled rules refuse it, or it is an exact
/// copy of a document the service already holds (refused `-12` naming its tip — live E0, E10,
/// E26: the service never issues one document twice); `lastChk` is the service's latest check
/// with the content of the document it holds (as `interp::ServerWithContent` gives it); `statusRro`
/// online, with the shift as the lane's model holds it. Every `-12` it answered is counted (rows
/// 19, 20).
pub struct Truthful {
    inner: ScriptedDps,
    peer: Arc<PeerLedger>,
    pool: SqlitePool,
    fiscal_number: String,
    open_shift: bool,
    refused_12: Arc<AtomicUsize>,
}

impl Truthful {
    fn for_ctx(ctx: &FuzzCtx, open_shift: bool, refused_12: Arc<AtomicUsize>) -> Self {
        let (inner, peer) = match ScriptedDps::twin_for(&ctx.pool, ctx.fn_id()) {
            Some(pair) => pair,
            None => {
                let peer = PeerLedger::lookup(&ctx.pool, ctx.fn_id())
                    .expect("the register's simulated tax service");
                let dps =
                    ScriptedDps::new(Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)))
                        .with_peer(Arc::clone(&peer))
                        .with_document_id(TAX_SERVICE_ID);
                (dps, peer)
            }
        };
        inner.answer_last_chk_from_peer();
        Self {
            inner,
            peer,
            pool: ctx.pool.clone(),
            fiscal_number: ctx.fn_id().to_string(),
            open_shift,
            refused_12,
        }
    }

    /// The answer laid for the document on the wire (the register's single `SENDING` row), whose
    /// envelope carries `check_sign`: refused `-12` only when the service holds that document
    /// with these very bytes (a rebuilt document — new bytes — is another document to it).
    async fn answer(&self, check_sign: &[u8]) -> Result<CheckAck, DpsError> {
        use sha2::{Digest, Sha256};
        let bytes: [u8; 32] = Sha256::digest(check_sign).into();
        let rows: Vec<OnTheWire> = sqlx::query_as(
            "SELECT lower(hex(document_id)), previous_hash, unsigned_xml_sha256 \
             FROM fiscal_documents WHERE fiscal_number = ? AND state = 'SENDING'",
        )
        .bind(&self.fiscal_number)
        .fetch_all(&self.pool)
        .await
        .expect("the document on the wire");
        if let [(doc, prev, own)] = rows.as_slice() {
            let this_doc = |d: &Option<String>| d.as_deref() == Some(doc.as_str());
            let holds = self
                .peer
                .wire_issues()
                .iter()
                .any(|i| this_doc(&i.document_id))
                && self
                    .peer
                    .wire_sends()
                    .iter()
                    .any(|s| this_doc(&s.document_id) && s.sign_sha256 == bytes);
            if holds {
                let store = self.peer.tip().or_else(|| own.clone()).unwrap_or_default();
                return Err(DpsError::Server {
                    code: -12,
                    message: format!(
                        "ERROR_BAD_HASH_PREV  store {} chk {}",
                        hex(&store),
                        prev.as_deref().map(hex).unwrap_or_default()
                    ),
                });
            }
        }
        Ok(CheckAck {
            id: TAX_SERVICE_ID.to_string(),
            id_sign: Vec::new(),
            data_sign: vec![0xDE; 64],
        })
    }

    fn count(&self, reply: &Result<CheckAck, DpsError>) {
        if matches!(reply, Err(DpsError::Server { code: -12, .. })) {
            self.refused_12.fetch_add(1, Ordering::SeqCst);
        }
    }
}

/// `(document_id hex, previous_hash, unsigned_xml_sha256)` of the register's `SENDING` row.
type OnTheWire = (String, Option<Vec<u8>>, Option<Vec<u8>>);

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[async_trait]
impl DpsChannel for Truthful {
    async fn send_chk(&self, envelope: CheckEnvelope) -> Result<CheckAck, DpsError> {
        self.inner
            .push_send(self.answer(&envelope.check_sign).await);
        let reply = self.inner.send_chk(envelope).await;
        self.count(&reply);
        reply
    }

    async fn send_chk_observed(
        &self,
        envelope: CheckEnvelope,
    ) -> (Result<CheckAck, DpsError>, RawSendObservation) {
        self.inner
            .push_send(self.answer(&envelope.check_sign).await);
        let (reply, observation) = self.inner.send_chk_observed(envelope).await;
        self.count(&reply);
        (reply, observation)
    }

    async fn last_chk(&self, fn_sign: &CheckSignBlob) -> Result<CheckAck, DpsError> {
        let mut ack = self.inner.last_chk(fn_sign).await?;
        if prro_crypto::cms::signed_data::extract_econtent(&ack.data_sign).is_ok() {
            return Ok(ack);
        }
        if let Some(tip) = self.peer.tip() {
            let xml: Option<Vec<u8>> = sqlx::query_scalar(
                "SELECT df.content FROM document_files df \
                 JOIN fiscal_documents fd ON fd.document_id = df.document_id \
                 WHERE fd.fiscal_number = ? AND fd.unsigned_xml_sha256 = ? \
                   AND df.kind = 'PAYLOAD_XML' LIMIT 1",
            )
            .bind(&self.fiscal_number)
            .bind(&tip)
            .fetch_optional(&self.pool)
            .await
            .expect("the content of the document the service holds");
            if let Some(xml) = xml {
                ack.data_sign = crate::attached_crypto::attached_cms(&xml);
            }
        }
        Ok(ack)
    }

    async fn ping(&self, _: CheckEnvelope) -> Result<CheckAck, DpsError> {
        Err(DpsError::Internal("all-clear: ping is not asked".into()))
    }

    async fn status_rro(&self, fn_sign: &CheckSignBlob) -> Result<StatusSnapshot, DpsError> {
        self.inner.push_status(Ok(StatusSnapshot {
            open_shift: self.open_shift,
            online: true,
            last_signer: String::new(),
        }));
        self.inner.status_rro(fn_sign).await
    }

    async fn info_rro(&self, _: &CheckSignBlob) -> Result<RroInfo, DpsError> {
        Err(DpsError::Internal("all-clear: infoRro is not asked".into()))
    }

    async fn ask_offline_codes(&self, _: CheckEnvelope) -> Result<OfflineCodesResponse, DpsError> {
        Err(DpsError::Internal(
            "all-clear: the loops driven here ask for no codes".into(),
        ))
    }
}

/// A channel nothing reaches (every register is routed to its [`Truthful`]).
pub struct Nowhere;

#[async_trait]
impl DpsChannel for Nowhere {
    async fn send_chk(&self, _: CheckEnvelope) -> Result<CheckAck, DpsError> {
        Err(DpsError::Internal("all-clear: unrouted".into()))
    }
    async fn send_chk_observed(
        &self,
        envelope: CheckEnvelope,
    ) -> (Result<CheckAck, DpsError>, RawSendObservation) {
        prro::transports::dps::dto::scripted_observation(self.send_chk(envelope).await)
    }
    async fn last_chk(&self, _: &CheckSignBlob) -> Result<CheckAck, DpsError> {
        Err(DpsError::Internal("all-clear: unrouted".into()))
    }
    async fn ping(&self, _: CheckEnvelope) -> Result<CheckAck, DpsError> {
        Err(DpsError::Internal("all-clear: unrouted".into()))
    }
    async fn status_rro(&self, _: &CheckSignBlob) -> Result<StatusSnapshot, DpsError> {
        Err(DpsError::Internal("all-clear: unrouted".into()))
    }
    async fn info_rro(&self, _: &CheckSignBlob) -> Result<RroInfo, DpsError> {
        Err(DpsError::Internal("all-clear: unrouted".into()))
    }
    async fn ask_offline_codes(&self, _: CheckEnvelope) -> Result<OfflineCodesResponse, DpsError> {
        Err(DpsError::Internal("all-clear: unrouted".into()))
    }
}

/// A certificate the supervisor's per-tick `fn_sign` (`key_loader::build_fn_sign`, a real DSTU
/// CMS) can be built over.
const LOOP_CERT_DER: &[u8] = include_bytes!("../fixtures/SELF_SIGNED_ENC_6929.cer");

/// The registers' keys as the supervisor's registry loads them for the settle: the lane's own
/// signing (the deterministic provider; the reality lane's recording keys), over a session the
/// supervisor can build its `fn_sign` from. The cashier lane's write path has them too.
pub struct LoopKeys {
    pub book: Option<SignatureBook>,
}

#[async_trait]
impl OperatorKeyLoader for LoopKeys {
    async fn load(
        &self,
        operator_id: &str,
        _key_path: &Path,
        _password: &[u8],
    ) -> Result<SigningContext, KeyLoadFailure> {
        let mut ctx = match &self.book {
            Some(book) => crate::reality::signing_ctx(book, operator_id),
            None => crate::common::det_signing_ctx_for(operator_id),
        };
        ctx.session = SigningSession::new_for_test(
            operator_id.to_string(),
            [7u8; 32],
            LOOP_CERT_DER.to_vec(),
        );
        Ok(ctx)
    }
}

/// The operator the settle's registry binds on a register that has none (every lane but the
/// reality lane: their write path is driven without a registry).
const SETTLE_OPERATOR: &str = "operator-1";

/// The supervisor's registry for the settle: every register bound to its [`Truthful`] service.
async fn settle_registry(
    regs: &[(&FuzzCtx, bool)],
    book: Option<&SignatureBook>,
    refused: &[Arc<AtomicUsize>],
) -> BindingsRegistry {
    let ctx0 = regs[0].0;
    for (ctx, _) in regs {
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM operators WHERE fiscal_number = ?")
            .bind(ctx.fn_id())
            .fetch_one(&ctx.pool_secure)
            .await
            .expect("the register's operators");
        if n == 0 {
            ops_repo::insert(
                &ctx.pool_secure,
                &ops_repo::NewOperator {
                    operator_id: SETTLE_OPERATOR.to_string(),
                    fiscal_number: ctx.fn_id().to_string(),
                    name: "settle".to_string(),
                    key_path: "/keys/settle.jks".to_string(),
                    key_pass_enc: Coding::encode(b"secret").expect("encode"),
                },
            )
            .await
            .expect("the settle's operator");
        }
    }
    let mut registry = BindingsRegistry::build_from_db(
        &ctx0.pool_secure,
        &ctx0.pool,
        Arc::new(Nowhere),
        &LoopKeys {
            book: book.cloned(),
        },
    )
    .await
    .expect("the settle's registry");
    for ((ctx, open_shift), refused) in regs.iter().zip(refused) {
        let service: Arc<dyn DpsChannel> =
            Arc::new(Truthful::for_ctx(ctx, *open_shift, Arc::clone(refused)));
        registry = registry.with_route_for(&[ctx.fn_id().to_string()], service, "all-clear");
    }
    registry
}

/// One tick of the supervisor's drain over the register alone, as the settle runs it.
pub async fn drain_tick(ctx: &FuzzCtx, open_shift: bool) {
    let refused = [Arc::new(AtomicUsize::new(0))];
    let registry = settle_registry(&[(ctx, open_shift)], None, &refused).await;
    drain_tick_for_testing(&ctx.app, &registry, &[ctx.fn_id().to_string()]).await;
}

/// The wall-clock stamps the loops compare with `now` (the resend's minimum gap reads the
/// `transport_trace` start of the newest attempt) move back by a round: the round's time passes
/// for them too.
async fn time_passes_for_the_wire_log(pool: &SqlitePool, seconds: i64) {
    let back = format!("-{seconds} seconds");
    sqlx::query(
        "UPDATE transport_trace SET started_at = datetime(started_at, ?), \
                wire_call_started_at = datetime(wire_call_started_at, ?)",
    )
    .bind(&back)
    .bind(&back)
    .execute(pool)
    .await
    .expect("the wire log's time passes");
}

/// What the settle did.
#[derive(Debug)]
pub struct AllClear {
    /// Rounds run until every register that owes WORKING was WORKING (or [`MAX_ROUNDS`]).
    pub rounds: usize,
    /// Every owing register WORKING at the end.
    pub reached: bool,
    /// Per register (in order): the `-12` answers its service gave during the settle.
    pub refused_12: Vec<usize>,
}

/// The all-clear settle over the case's registers `(ctx, the model's shift open)`, `owes(fn)` =
/// the register must end WORKING. Rounds of [`ROUND_SECS`]: the case's clock moves on, and so do
/// the times the loops keep on the wall clock — every register's drain back-off
/// (`App::advance_drain_backoff_for_testing`, the held count kept) and the wire log's start times
/// the resend's minimum gap reads; then the supervisor's return-online probe (it leaves alone a
/// register whose drain is not due, `App::drain_due`), its scheduled drain (production's own
/// back-off gate decides who is due), its held probe (one pass: every register asked — the loop
/// asks a stopped one every 10 s, the others every minute, a failed probe or a refused resend of a
/// register not stopped after 5 min; asking once a round is never faster than it for the stopped
/// and the minute), its online-convergence tick. Stops as soon as every owing register is WORKING.
pub async fn all_clear_settle(
    regs: &[(&FuzzCtx, bool)],
    book: Option<&SignatureBook>,
    owes: &dyn Fn(&str) -> bool,
) -> AllClear {
    let refused: Vec<Arc<AtomicUsize>> =
        regs.iter().map(|_| Arc::new(AtomicUsize::new(0))).collect();
    let ctx0 = regs[0].0;
    let app = &ctx0.app;
    let fns: Vec<String> = regs.iter().map(|(c, _)| c.fn_id().to_string()).collect();
    let mut registry: Option<BindingsRegistry> = None;
    let mut rounds = 0;
    let mut last_seen = String::new();
    let mut unchanged = 0usize;
    let reached = loop {
        let mut all = true;
        for (ctx, _) in regs {
            if owes(ctx.fn_id()) && working(ctx).await.is_err() {
                all = false;
                break;
            }
        }
        if all {
            break true;
        }
        if rounds == MAX_ROUNDS {
            break false;
        }
        // A fixed point: nothing the loops write moved for long enough that every wait they
        // keep has run out (the resend's minimum gap; every register's drain back-off) — the
        // rounds left would see the same state at the same gates.
        let seen = fingerprint(regs).await;
        if seen == last_seen {
            unchanged += 1;
        } else {
            unchanged = 0;
            last_seen = seen;
        }
        if unchanged >= STABLE_ROUNDS {
            let mut every_drain_due = true;
            for f in &fns {
                every_drain_due &= app.drain_due(f).await;
            }
            if every_drain_due {
                break false;
            }
        }
        if registry.is_none() {
            registry = Some(settle_registry(regs, book, &refused).await);
        }
        let reg = registry.as_ref().expect("built");
        rounds += 1;
        ctx0.advance_clock(ROUND_SECS);
        time_passes_for_the_wire_log(&ctx0.pool, ROUND_SECS).await;
        for f in &fns {
            app.advance_drain_backoff_for_testing(f, ROUND).await;
        }
        probe_tick_for_testing(app, reg, &fns).await;
        drain_tick_for_testing(app, reg, &fns).await;
        HeldProbeLoopForTesting::default()
            .tick(app, reg, &fns)
            .await;
        convergence_tick_for_testing(app, reg, &fns).await;
    };
    AllClear {
        rounds,
        reached,
        refused_12: refused.iter().map(|r| r.load(Ordering::SeqCst)).collect(),
    }
}

/// Is the shift open as the lane's model holds it?
pub fn model_shift_open(shift: prro::db::models::enums::ShiftState) -> bool {
    use prro::db::models::enums::ShiftState as S;
    matches!(
        shift,
        S::Opening
            | S::OpenedLocalPendingDrain
            | S::Opened
            | S::ClosingLocalPendingDrain
            | S::Closing
    )
}

/// The end of a lane's case (after the lane's own settle and terminal checks): the all-clear
/// settle, S1b and S2's end half; the lane's totals. Nothing without a lane case.
pub async fn end_of_case(regs: &[(&FuzzCtx, bool)], book: Option<&SignatureBook>) {
    let Some(lane) = with_case(|c| c.lane) else {
        return;
    };
    let mut diverged_regs: BTreeSet<String> = regs
        .iter()
        .filter(|(c, _)| diverged(c))
        .map(|(c, _)| c.fn_id().to_string())
        .collect();
    // A register the tax service does not know any more owes nothing: it is over. The loops below
    // run over it all the same, and must not ask the tax service about it.
    let mut over = Vec::new();
    for (ctx, _) in regs {
        if ctx.read_node_mode().await == prro::db::models::enums::NodeMode::Deregistered {
            diverged_regs.insert(ctx.fn_id().to_string());
            over.push((*ctx, crate::deregistered::calls(ctx)));
        }
    }
    let diverged_why: Vec<String> = regs.iter().filter_map(|(c, _)| c.peer_diverged()).collect();
    let records: HashMap<String, RegRecord> = regs
        .iter()
        .map(|(c, _)| (c.fn_id().to_string(), record_of(c.fn_id())))
        .collect();
    let owes = |fn_id: &str| -> bool {
        !diverged_regs.contains(fn_id)
            && records.get(fn_id).is_none_or(|r| {
                r.causes.is_empty() && !r.forced && !r.unscripted && r.masked.is_empty()
            })
    };
    let forced = records.values().any(|r| r.forced);
    let unscripted = records.values().any(|r| r.unscripted);
    let settle = Box::pin(all_clear_settle(regs, book, &owes)).await;
    for (ctx, calls) in over {
        assert_eq!(
            crate::deregistered::calls(ctx),
            calls,
            "the gateway's loops called the tax service for {}, which is deregistered",
            ctx.fn_id()
        );
    }
    // Row 11 (row 25: "a refusal the reality lane's server model PREDICTS for a drained document")
    // — the simulated service's OWN enabled rules refused a document the settle delivered (the
    // reality lane's realistic server): the service's verdict, not production's state.
    for (ctx, _) in regs {
        let Some(peer) = PeerLedger::lookup(&ctx.pool, ctx.fn_id()) else {
            continue;
        };
        let refusals = peer.take_rule_refusals();
        if !refusals.is_empty() {
            update_record(ctx.fn_id(), |r| {
                r.causes.push(Cause::DeliveryRefused);
                r.history.push(format!(
                    "all-clear settle: the service's own rules refused {refusals:?} → \
                     Person(DeliveryRefused) row 11"
                ));
            });
        }
    }
    // Rows 19, 20 — a document the service refused `-12` during the settle, on an armed register.
    for ((ctx, _), refused) in regs.iter().zip(&settle.refused_12) {
        if *refused > 0 {
            update_record(ctx.fn_id(), |r| {
                if r.armed_codes_fork {
                    r.causes.push(Cause::ForkAfterLostCodesAnswer);
                }
                if r.armed_unresolved_send {
                    r.causes.push(Cause::ForkAfterUnresolvedSend);
                }
                r.history.push(format!(
                    "all-clear settle: the service refused {refused} send(s) -12"
                ));
            });
        }
    }
    // S2, the end half — before S1b, so a document the ledger lost is named as what it is.
    for (ctx, _) in regs {
        if diverged_regs.contains(ctx.fn_id()) {
            continue;
        }
        if let Err(e) = check_service_holds_issued(ctx, true).await {
            red(
                format!(
                    "S2 at the end (after the all-clear settle) on register {}: {e}",
                    ctx.fn_id()
                ),
                &record_of(ctx.fn_id()).history,
            );
        }
    }
    for (ctx, _) in regs {
        let fn_id = ctx.fn_id();
        let rec = record_of(fn_id);
        if diverged_regs.contains(fn_id)
            || !rec.causes.is_empty()
            || rec.forced
            || rec.unscripted
            || !rec.masked.is_empty()
        {
            continue;
        }
        if let Err(why) = working(ctx).await {
            let seen = Red::NotWorking {
                rec: &rec,
                why: &why,
            };
            match known_stop(&seen) {
                Some(name) => with_totals(lane, |t| *t.masked.entry(name).or_default() += 1),
                None => red(
                    format!(
                        "S1b: register {fn_id} owes WORKING (no person's cause in the case) and \
                         is not after the all-clear settle ({} rounds): {why}; {} Heals debt(s)",
                        settle.rounds, rec.debts
                    ),
                    &rec.history,
                ),
            }
        }
    }
    let mut causes: BTreeSet<Cause> = BTreeSet::new();
    for (ctx, _) in regs {
        causes.extend(record_of(ctx.fn_id()).causes);
    }
    with_totals(lane, |t| {
        t.cases += 1;
        t.shortcut_excused += crate::oracle::take_shortcut_excused();
        for c in causes {
            *t.causes.entry(c).or_default() += 1;
        }
        if !diverged_regs.is_empty() {
            t.diverged += 1;
        }
        for why in diverged_why {
            *t.diverged_why.entry(why).or_default() += 1;
        }
        if forced {
            t.forced += 1;
        }
        if unscripted {
            t.unscripted += 1;
        }
        if settle.reached {
            t.rounds.push(settle.rounds);
        } else {
            t.unreached += 1;
        }
    });
}

// ─── Directed: the settle's loops really run ───────────────────────────────────────────────

#[cfg(test)]
mod directed {
    use super::*;
    use crate::interp;
    use crate::op::{DpsScript, ReplenishLeaf};
    use prro::db::models::enums::{DocState, NodeMode, ShiftState};

    fn rt() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    async fn settle_one(ctx: &FuzzCtx) -> AllClear {
        all_clear_settle(&[(ctx, true)], None, &|_| true).await
    }

    /// The held probe's loop: an online sale whose answer was lost while the tax service took it
    /// stops the register; the settle's held probe sees it in `lastChk` and accepts it — `ACK`,
    /// `ONLINE`, the service holds it once.
    #[test]
    fn all_clear_held_probe_accepts_a_lost_answer_the_service_took() {
        rt().block_on(async {
            let mut ctx = FuzzCtx::new_online_open_shift().await;
            let _ = interp::run_op(&mut ctx, &Op::OnlineSell(DpsScript::ack_path())).await;
            let _ = interp::run_op(
                &mut ctx,
                &Op::OnlineSell(DpsScript::lost_with_peer(PeerTruth::Took)),
            )
            .await;
            assert_eq!(
                ctx.read_node_mode().await,
                NodeMode::StopMode,
                "fixture: held"
            );
            assert!(working(&ctx).await.is_err(), "fixture: not working");
            let settle = settle_one(&ctx).await;
            assert!(settle.reached, "{settle:?}: {:?}", working(&ctx).await);
            assert!(settle.rounds >= 1, "{settle:?}");
            assert_eq!(ctx.read_ledger().await.get(&2), Some(&DocState::Ack));
            check_service_holds_issued(&ctx, true).await.unwrap();
        });
    }

    /// The held probe's resend: the answer was lost and the service did NOT take it; `lastChk`
    /// shows the predecessor, the resolver sends the same bytes again and the service accepts
    /// them.
    #[test]
    fn all_clear_held_probe_resends_a_lost_send_the_service_did_not_take() {
        rt().block_on(async {
            let mut ctx = FuzzCtx::new_online_open_shift().await;
            let _ = interp::run_op(&mut ctx, &Op::OnlineSell(DpsScript::ack_path())).await;
            let _ = interp::run_op(
                &mut ctx,
                &Op::OnlineSell(DpsScript::lost_with_peer(PeerTruth::NotTook)),
            )
            .await;
            assert_eq!(
                ctx.read_node_mode().await,
                NodeMode::StopMode,
                "fixture: held"
            );
            let sends = ctx.send_calls();
            let settle = settle_one(&ctx).await;
            assert!(settle.reached, "{settle:?}: {:?}", working(&ctx).await);
            assert!(ctx.send_calls() > sends, "the resolver resent");
            assert_eq!(ctx.read_ledger().await.get(&2), Some(&DocState::Ack));
            check_service_holds_issued(&ctx, true).await.unwrap();
        });
    }

    /// The return-online probe and the scheduled drain: an offline register with a sale; the
    /// settle's probe brings it `GOING_ONLINE`, its drain delivers the session and closes it.
    #[test]
    fn all_clear_probe_and_drain_deliver_an_offline_backlog() {
        rt().block_on(async {
            let mut ctx = FuzzCtx::new_offline_open_shift(4).await;
            let _ = interp::run_op(&mut ctx, &Op::OfflineSell).await;
            assert_eq!(
                ctx.read_node_mode().await,
                NodeMode::Offline,
                "fixture: offline"
            );
            assert!(
                ctx.undrained_offline_backlog().await > 0,
                "fixture: a backlog"
            );
            let settle = settle_one(&ctx).await;
            assert!(settle.reached, "{settle:?}: {:?}", working(&ctx).await);
            assert_eq!(ctx.read_node_mode().await, NodeMode::Online);
            assert!(
                ctx.active_offline_session().await.is_none(),
                "the session closed"
            );
            check_service_holds_issued(&ctx, true).await.unwrap();
        });
    }

    /// The online-convergence tick: a sale sent and accepted whose confirmation was not there yet
    /// rests `SENT` on an `ONLINE` register; the settle's convergence tick confirms it.
    #[test]
    fn all_clear_convergence_confirms_a_resting_sent_document() {
        rt().block_on(async {
            let mut ctx = FuzzCtx::new_online_open_shift().await;
            let _ = interp::run_op(
                &mut ctx,
                &Op::OnlineSell(DpsScript::send_ack_then_last_not_found()),
            )
            .await;
            assert_eq!(
                ctx.read_ledger().await.get(&1),
                Some(&DocState::Sent),
                "fixture"
            );
            assert_eq!(ctx.read_node_mode().await, NodeMode::Online, "fixture");
            let settle = settle_one(&ctx).await;
            assert!(settle.reached, "{settle:?}: {:?}", working(&ctx).await);
            assert_eq!(ctx.read_ledger().await.get(&1), Some(&DocState::Ack));
            check_service_holds_issued(&ctx, true).await.unwrap();
        });
    }

    /// S1a on its own, without a lane's model in front of it: a definite refusal of an online
    /// sale must not stop the register (row 2, `Never`). In the lanes the model's own mode
    /// prediction (`U1 D2`) meets such a stop first; here only S1a stands.
    #[test]
    fn s1a_holds_a_refused_online_sale_to_row_2() {
        rt().block_on(async {
            let _case = case("directed");
            let mut ctx = FuzzCtx::new_online_open_shift().await;
            let op = Op::OnlineSell(DpsScript::send_then_reject());
            let step = S3Op::Core(op.clone());
            let watch = watch_begin(&ctx).await;
            let _ = interp::run_op(&mut ctx, &op).await;
            watch_end(watch, &ctx, Step::S3(&step)).await;
            assert!(!stopped(&ctx).await, "a refused sale stops nothing");
        });
    }

    /// Round 2 (FINDING-2 was the definition's error): a refused online shift open leaves the
    /// register able to work — the quarantined `ERROR` shift is no longer its current shift, S1a
    /// sees no stop, and the next shift open is accepted.
    #[test]
    fn a_refused_shift_open_leaves_a_register_that_opens_again() {
        rt().block_on(async {
            let _case = case("directed");
            let mut ctx = FuzzCtx::new_online_open_shift().await;
            for op in [
                Op::SellWithClosedShift,
                Op::OnlineShiftOpen(DpsScript::send_then_reject()),
            ] {
                let step = S3Op::Core(op.clone());
                let watch = watch_begin(&ctx).await;
                let _ = interp::run_op(&mut ctx, &op).await;
                watch_end(watch, &ctx, Step::S3(&step)).await;
            }
            assert_eq!(
                ctx.count_doc_type("SHIFT_OPEN").await,
                1,
                "fixture: the refused open minted its document"
            );
            assert!(!stopped(&ctx).await, "a quarantined open stops nothing");
            let _ = interp::run_op(&mut ctx, &Op::OnlineShiftOpen(DpsScript::ack_path())).await;
            assert_eq!(
                ctx.read_shift_state().await,
                ShiftState::Opened,
                "the next shift open is accepted"
            );
            assert_eq!(ctx.count_doc_type("SHIFT_OPEN").await, 2);
            working(&ctx).await.expect("the register works");
        });
    }

    /// Round 2 — S2's own teeth in the direction "counted delivered, the service does not hold
    /// it": the simulated service answers a success for one online sale and records nothing of
    /// it (`PeerLedger::forget_next_acceptance`, a planted fault production and the realistic
    /// service never make — built with the scripted service only); the ledger counts the sale
    /// `ACK`, the case still mirrors the chain, and S2 names it AT THAT STEP.
    #[test]
    #[should_panic(expected = "and the tax service does not hold it")]
    fn s2_names_at_its_step_a_sale_counted_delivered_the_service_does_not_hold() {
        rt().block_on(async {
            let _case = case("directed");
            let mut ctx = FuzzCtx::new_online_open_shift().await;
            let first = Op::OnlineSell(DpsScript::ack_path());
            let step = S3Op::Core(first.clone());
            let watch = watch_begin(&ctx).await;
            let _ = interp::run_op(&mut ctx, &first).await;
            watch_end(watch, &ctx, Step::S3(&step)).await;
            PeerLedger::lookup(&ctx.pool, ctx.fn_id())
                .expect("the register's simulated tax service")
                .forget_next_acceptance();
            let watch = watch_begin(&ctx).await;
            let _ = interp::run_op(&mut ctx, &first).await;
            assert_eq!(
                ctx.read_ledger().await.get(&2),
                Some(&DocState::Ack),
                "fixture: counted delivered"
            );
            assert!(ctx.peer_diverged().is_none(), "fixture: still mirroring");
            watch_end(watch, &ctx, Step::S3(&step)).await;
        });
    }

    /// The register `crate::drive` runs its steps on.
    const DRIVEN: &str = "4000000001";

    /// A sale held after an unusable answer, ruled `Accepted` by a person, and a start.
    fn drive_an_accepted_ruling_and_a_start(truth: PeerTruth) {
        crate::drive(
            &[
                Op::OnlineSell(DpsScript::held_with_peer(truth)),
                Op::OperatorComplete(OperatorResolutionKind::Accepted),
                Op::Reboot,
            ],
            false,
        );
    }

    /// ORACLE-1 (`harness_multi_fn_mixed_seeded`, 2026-12-22, seed `cc f3ca752b…e93f46c`; made
    /// smaller by hand), row 26. The register's first online sale is answered with an id that does
    /// not match, the tax service did NOT take it, and a person rules it `Accepted`. The document
    /// rests `SENT`; the next start asks `lastChk`, the service holds nothing. Until 2026-12-26 the
    /// start sent the document to manual reconciliation and the register to `STOP_MODE`; now "no
    /// document" settles nothing (rule G4 of the one reading), the document waits, and the start
    /// stops nothing. (The test's name is from then; row 26 itself is held by the next one.)
    #[test]
    fn a_start_after_a_false_accepted_ruling_has_a_cause() {
        let _case = case("directed");
        drive_an_accepted_ruling_and_a_start(PeerTruth::NotTook);
        assert_eq!(record_of(DRIVEN).causes, vec![Cause::UnusableReply]);
    }

    /// Row 26: the "not found" road (the drain's confirm still takes it) run over the document of a
    /// FALSE ruling — the stop is the person's, by its own name.
    #[test]
    fn a_stop_over_a_falsely_accepted_document_has_a_cause() {
        rt().block_on(async {
            let _case = case("directed");
            let mut ctx = FuzzCtx::new_online_open_shift().await;
            for op in [
                Op::OnlineSell(DpsScript::held_with_peer(PeerTruth::NotTook)),
                Op::OperatorComplete(OperatorResolutionKind::Accepted),
            ] {
                watched(&mut ctx, op).await;
            }
            a_start_that_stops_over(&ctx, 1).await;
            assert_eq!(
                record_of(ctx.fn_id()).causes,
                vec![Cause::UnusableReply, Cause::FalseAcceptedRuling]
            );
        });
    }

    /// The same three steps with a TRUE ruling: the start finds the document, nothing stops, and
    /// the new cause is not named.
    #[test]
    fn a_start_after_a_true_accepted_ruling_stops_nothing() {
        let _case = case("directed");
        drive_an_accepted_ruling_and_a_start(PeerTruth::Took);
        assert_eq!(record_of(DRIVEN).causes, vec![Cause::UnusableReply]);
    }

    async fn watched(ctx: &mut FuzzCtx, op: Op) {
        let step = S3Op::Core(op.clone());
        let watch = watch_begin(ctx).await;
        let _ = interp::run_op(ctx, &op).await;
        watch_end(watch, ctx, Step::S3(&step)).await;
    }

    /// A planted fault in the place of a start: the escalation of an earlier version run over
    /// document `lnd`, judged as the start's stop.
    async fn a_start_that_stops_over(ctx: &FuzzCtx, lnd: i64) {
        use crate::not_found_escalation::escalate_not_found;
        use prro::db::models::ids::DocumentId;
        assert_eq!(
            ctx.read_ledger().await.get(&lnd),
            Some(&DocState::Sent),
            "fixture: the document rests SENT"
        );
        assert!(!stopped(ctx).await, "fixture: the register works");
        let doc: Vec<u8> = sqlx::query_scalar(
            "SELECT document_id FROM fiscal_documents WHERE fiscal_number = ? AND lnd = ?",
        )
        .bind(ctx.fn_id())
        .bind(lnd)
        .fetch_one(&ctx.pool)
        .await
        .unwrap();
        let doc = DocumentId::from_bytes(<[u8; 16]>::try_from(doc.as_slice()).unwrap());
        let watch = watch_begin(ctx).await;
        escalate_not_found(&ctx.pool, doc, ctx.fn_id()).await;
        watch_end(watch, ctx, Step::S3(&S3Op::Core(Op::Reboot))).await;
    }

    /// Row 26's teeth: a start that stops over a document a person TRULY ruled `Accepted` (the
    /// service holds it) has no cause but row 17's, and is red.
    #[test]
    #[should_panic(expected = "no cause allows it (Reboot, row 17)")]
    fn a_stop_over_a_truly_accepted_document_stays_with_row_17() {
        rt().block_on(async {
            let _case = case("directed");
            let mut ctx = FuzzCtx::new_online_open_shift().await;
            for op in [
                Op::OnlineSell(DpsScript::held_with_peer(PeerTruth::Took)),
                Op::OperatorComplete(OperatorResolutionKind::Accepted),
            ] {
                watched(&mut ctx, op).await;
            }
            a_start_that_stops_over(&ctx, 1).await;
        });
    }

    /// Row 26's teeth: a false ruling covers its own document only. A start that stops over a
    /// LATER document of the register — one the service does not hold either — is red by row 17.
    #[test]
    #[should_panic(expected = "no cause allows it (Reboot, row 17)")]
    fn a_stop_over_a_later_document_than_the_falsely_ruled_one_stays_with_row_17() {
        rt().block_on(async {
            let _case = case("directed");
            let mut ctx = FuzzCtx::new_online_open_shift().await;
            for op in [
                Op::OnlineSell(DpsScript::held_with_peer(PeerTruth::NotTook)),
                Op::OperatorComplete(OperatorResolutionKind::Accepted),
            ] {
                watched(&mut ctx, op).await;
            }
            PeerLedger::lookup(&ctx.pool, ctx.fn_id())
                .expect("the register's simulated tax service")
                .forget_next_acceptance();
            watched(
                &mut ctx,
                Op::OnlineSell(DpsScript::send_ack_then_last_not_found()),
            )
            .await;
            a_start_that_stops_over(&ctx, 2).await;
        });
    }

    /// The minimal case of the former mask FINDING-1: the register's first document held after a
    /// crash, not taken by a service that holds nothing. S1b holds the register to WORKING at the
    /// end (the held resolver reads "holds nothing" as the predecessor of a first document).
    #[test]
    fn a_held_first_document_the_service_did_not_take_heals() {
        let _case = case("directed");
        crate::drive(&[Op::CrashSend(PeerTruth::NotTook)], false);
        let rec = record_of(DRIVEN);
        assert!(rec.crashed_or_lost, "fixture: the crash is recorded");
        assert!(rec.causes.is_empty() && !rec.forced && !rec.unscripted);
    }

    /// The former mask FINDING-3: a codes request the tax service processed and whose answer was
    /// lost, then a start. The start settles the request by the latest check
    /// (`offline_code_replenish::settle_with_latest_check`) and its tip guard blocks nothing. Both
    /// losses: the question after the lost answer answered at once, and lost too.
    #[test]
    fn a_start_after_a_lost_codes_answer_blocks_nothing() {
        for leaf in [ReplenishLeaf::Ambiguous, ReplenishLeaf::AmbiguousUnasked] {
            rt().block_on(async {
                let _case = case("directed");
                let mut ctx = FuzzCtx::new_online_open_shift().await;
                watched(&mut ctx, Op::OnlineSell(DpsScript::ack_path())).await;
                let before = ctx.read_seed().await;
                watched(&mut ctx, Op::Replenish(leaf)).await;
                watched(&mut ctx, Op::Reboot).await;
                assert_ne!(
                    ctx.read_seed().await,
                    before,
                    "fixture: the service processed the request, and it was settled ({leaf:?})"
                );
                assert_eq!(ctx.read_node_mode().await, NodeMode::Online, "{leaf:?}");
                assert!(!stopped(&ctx).await, "{leaf:?}");
            });
        }
    }

    /// Row 19 is armed by what rests, not by the step's name: a request whose answer was lost and
    /// settled at once leaves nothing.
    #[test]
    fn a_lost_codes_answer_settled_at_once_arms_nothing() {
        rt().block_on(async {
            let _case = case("directed");
            let mut ctx = FuzzCtx::new_online_open_shift().await;
            watched(&mut ctx, Op::OnlineSell(DpsScript::ack_path())).await;
            let before = ctx.read_seed().await;
            watched(&mut ctx, Op::Replenish(ReplenishLeaf::Ambiguous)).await;
            assert_ne!(ctx.read_seed().await, before, "fixture: settled at once");
            assert!(!record_of(ctx.fn_id()).armed_codes_fork);
        });
    }

    /// Row 19: a lost answer nothing settled arms the register; the start that settles it disarms.
    #[test]
    fn a_lost_codes_answer_arms_until_a_start_settles_it() {
        rt().block_on(async {
            let _case = case("directed");
            let mut ctx = FuzzCtx::new_online_open_shift().await;
            watched(&mut ctx, Op::OnlineSell(DpsScript::ack_path())).await;
            let before = ctx.read_seed().await;
            watched(&mut ctx, Op::Replenish(ReplenishLeaf::AmbiguousUnasked)).await;
            assert_eq!(ctx.read_seed().await, before, "fixture: not settled");
            assert!(
                record_of(ctx.fn_id()).armed_codes_fork,
                "row 19 is armed while the lost answer rests"
            );
            watched(&mut ctx, Op::Reboot).await;
            assert_ne!(
                ctx.read_seed().await,
                before,
                "fixture: the start settled it"
            );
            assert!(
                !record_of(ctx.fn_id()).armed_codes_fork,
                "row 19 is disarmed once the lost answer is settled"
            );
        });
    }

    /// The table is exact on the rows the design names by example.
    #[test]
    fn the_table_classifies_by_the_step_and_its_leaves() {
        let rec = RegRecord::default();
        let lost = Leaf::Lost(PeerTruth::NotTook);
        assert_eq!(
            classify(Kind::OnlineDoc, &[Leaf::Reject], &rec),
            (Class::Never, 2)
        );
        assert_eq!(classify(Kind::OnlineDoc, &[lost], &rec), (Class::Heals, 3));
        assert_eq!(
            classify(Kind::OnlineDoc, &[Leaf::Ack, Leaf::NotFound], &rec),
            (Class::Never, 4)
        );
        assert_eq!(
            classify(Kind::ShiftDoc, &[Leaf::Ack, Leaf::NotFound], &rec),
            (Class::Person(Cause::ShiftDocumentUnanswered), 9)
        );
        assert_eq!(
            classify(Kind::Delivery, &[Leaf::Ack, Leaf::Ack, Leaf::Reject], &rec),
            (Class::Person(Cause::DeliveryRefused), 11)
        );
        assert_eq!(
            classify(Kind::Delivery, &[Leaf::Internal], &rec),
            (Class::Heals, 15)
        );
        assert_eq!(classify(Kind::Reboot, &[], &rec), (Class::Never, 17));
        let crashed = RegRecord {
            crashed_or_lost: true,
            ..RegRecord::default()
        };
        assert_eq!(classify(Kind::Reboot, &[], &crashed), (Class::Heals, 17));
        assert_eq!(
            consumed(
                &[WireResponse::Ack, WireResponse::NotFound],
                Layout::Drain,
                2,
                2,
                2
            ),
            vec![Leaf::Ack, Leaf::Internal, Leaf::NotFound, Leaf::Internal]
        );
    }
}
