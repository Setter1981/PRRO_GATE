//! The "read answers" lane: the tax service's answers to the gateway's QUESTIONS are late, silent
//! or wrong for a while. Built on the link lane's gateway, link, witness and properties
//! ([`super::lane`]); this module is what it adds — the step [`Op::ReadFault`]'s generators, the
//! properties R1–R4, the findings, the counters. The channel's part is [`super::read_fault`].
//!
//! **The stand.** The tax service's ledger is the truth; a read answer is only a report of it, and
//! a report may be late, missing or broken for a while. A broken report must never cause a decision
//! that a person has to undo, and must never make the register tell the cash-register program
//! something false.
//!
//! **Two alphabets.** [`reads_only`] — documents, shifts, replays, `Reboot`, `Ticks` and read
//! faults; the link is up for the whole case and nobody dies, so every stop, block, manual
//! reconciliation, refused or failed request is unjustified. [`reads_and_link`] — the link lane's
//! whole alphabet and read faults: the only way to the callers that work after a link fault. A
//! quarter of the cases is `bare`: no prefix, the case's first steps are the online shift opens —
//! the tax service holds no document of the register at first (a first shift is never opened
//! offline).
//!
//! **The properties** — the link lane's P1, P2, P3, P6 after every step (P4 in `reads_and_link`),
//! its P12 at the end ([`super::lane::terminal`]: no finding of this lane excuses it, its own masks
//! alone do), and:
//! - R1 [`Case::reads_judge`] (every distorted question: what its caller did with the answer, up to
//!   the gateway's next wire call) and [`Case::reads_state`] (the ledger after every step);
//! - R2 [`Case::reads_after_fresh_answer`] and [`Case::reads_admits_replay`];
//! - R3 — the link lane's settle ([`Case::run`]) with every read fault cleared: at most
//!   [`super::lane::B`] rounds, no `Reboot`; the operator's actions of the link lane's G3 / G4 are
//!   taken over a hold a LINK fault made only (`reads_only` has none). WORKING is the corrected
//!   one: a shift in `ERROR` whose opening the tax service refused stops nothing;
//! - R4 [`print_stats`] — the table: who asked × what was wrong with the answer → what it did.
//!
//! **The findings** ([`KNOWN_READ_FINDINGS`]) — each under the narrowest condition that holds where
//! it was seen; whatever follows from one is admitted by a [`Taint`] naming the register's mode,
//! the document, the shift or the request it left behind, and by nothing else. An entry marked
//! `ordinary` is a RED: it is counted instead of ending the run at its first case, and the run
//! fails at its end if one was seen (there is none now: READ-8 and READ-9 are fixed).
//!
//! **A Z refused over a waiting document** — a rule, not a finding ([`Case::reads_refused_z`]): a Z
//! refused `Z_QUIESCENCE_PENDING` while an earlier document of the same register waits for its
//! confirmation is right. After the faults end and within the settle's bound a Z sent again with a
//! NEW key must be accepted (the refused request is over for good: its own key answers
//! `INBOX_REJECTED`, `inline_map::codes::Z_QUIESCENCE_PENDING`).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Mutex;

use proptest::prelude::*;

use super::gateway::{self, Answer};
use super::lane::{self, Ans, Case, Down, Kind, Op, Shift};
use super::read_fault::{callers, Decision, FaultKind, ReadEvent, ReadFault, KINDS};

// ─── the cases ────────────────────────────────────────────────────────────────────

/// One generated case.
#[derive(Debug, Clone)]
pub struct ReadsCase {
    pub regs: usize,
    /// No prefix: the registers start with no document at all.
    pub bare: bool,
    pub ops: Vec<Op>,
}

fn regs() -> impl Strategy<Value = usize> {
    prop_oneof![6 => Just(1usize), 3 => Just(2usize), 1 => Just(3usize)]
}

fn calls() -> impl Strategy<Value = usize> {
    prop_oneof![4 => Just(1usize), 3 => Just(2usize), 2 => Just(3usize), 2 => Just(5usize)]
}

/// Every kind; `StatusSaysOffline` rarely where nobody asks the status (`reads_only`).
fn fault_kind(link_too: bool) -> impl Strategy<Value = FaultKind> {
    prop_oneof![
        4 => Just(FaultKind::Silent),
        3 => Just(FaultKind::Indeterminate),
        3 => Just(FaultKind::ServerError),
        3 => Just(FaultKind::Undecodable),
        4 => Just(FaultKind::Unopenable),
        if link_too { 4 } else { 1 } => Just(FaultKind::StatusSaysOffline),
        4 => Just(FaultKind::Lag(1)),
        3 => Just(FaultKind::Lag(2)),
        4 => Just(FaultKind::EmptyAnswer),
    ]
}

/// An ordinary fault that leaves the document it meets unconfirmed (its confirmation is asked for
/// later: by the convergence's tick or by the next start).
fn unconfirming() -> impl Strategy<Value = FaultKind> {
    prop_oneof![
        Just(FaultKind::Silent),
        Just(FaultKind::Indeterminate),
        Just(FaultKind::ServerError),
        Just(FaultKind::Undecodable),
    ]
}

fn few_rounds() -> impl Strategy<Value = usize> {
    prop_oneof![5 => Just(1usize), 3 => Just(2usize), 2 => Just(3usize), 1 => Just(5usize), 1 => Just(10usize)]
}

fn quiet_op(regs: usize) -> BoxedStrategy<Op> {
    prop_oneof![
        40 => (0..regs, lane::kind()).prop_map(|(reg, kind)| Op::Doc { reg, kind }),
        3 => (0..regs).prop_map(|reg| Op::ShiftOpen { reg }),
        3 => (0..regs).prop_map(|reg| Op::ZReport { reg }),
        5 => (0..regs, 0..64usize).prop_map(|(reg, i)| Op::Replay { reg, i }),
        3 => (0..regs).prop_map(|reg| Op::ReplayLast { reg }),
        3 => Just(Op::Reboot),
        10 => few_rounds().prop_map(Op::Ticks),
    ]
    .boxed()
}

/// A generated fault, not yet given its register.
#[derive(Debug, Clone, Copy)]
struct Fault(FaultKind, usize);

impl Fault {
    fn on(self, reg: usize) -> Op {
        let Fault(kind, calls) = self;
        Op::ReadFault { reg, kind, calls }
    }
}

fn fault(link_too: bool) -> impl Strategy<Value = Fault> {
    (fault_kind(link_too), calls()).prop_map(|(kind, calls)| Fault(kind, calls))
}

/// The deliberate pairs of the design's §3: a read fault right before a start, before the loops,
/// before a document — and a document left unconfirmed first, so the start's and the loops' own
/// questions about it are the ones the fault meets.
fn fault_block(regs: usize, link_too: bool) -> BoxedStrategy<Vec<Op>> {
    let fault = move || fault(link_too);
    prop_oneof![
        // The inline confirm.
        5 => (0..regs, fault(), lane::kind()).prop_map(|(reg, f, kind)| vec![
            f.on(reg),
            Op::Doc { reg, kind },
        ]),
        2 => (0..regs, fault()).prop_map(|(reg, f)| vec![
            f.on(reg),
            Op::Doc { reg, kind: Kind::Sale },
            Op::ReplayLast { reg },
        ]),
        2 => (0..regs, fault()).prop_map(|(reg, f)| vec![
            Op::ZReport { reg },
            f.on(reg),
            Op::ShiftOpen { reg },
        ]),
        2 => (0..regs, fault()).prop_map(|(reg, f)| vec![
            f.on(reg),
            Op::ZReport { reg },
            Op::ShiftOpen { reg },
        ]),
        // The start.
        5 => (0..regs, fault()).prop_map(|(reg, f)| vec![f.on(reg), Op::Reboot]),
        4 => (0..regs, fault(), unconfirming(), lane::kind()).prop_map(|(reg, f, first, kind)| vec![
            Op::ReadFault { reg, kind: first, calls: 1 },
            Op::Doc { reg, kind },
            f.on(reg),
            Op::Reboot,
        ]),
        1 => (0..regs, fault()).prop_map(|(reg, f)| vec![f.on(reg), Op::Reboot, Op::Reboot]),
        // The loops.
        2 => (0..regs, fault(), few_rounds()).prop_map(|(reg, f, n)| vec![f.on(reg), Op::Ticks(n)]),
        5 => (0..regs, fault(), unconfirming(), lane::kind(), few_rounds()).prop_map(
            |(reg, f, first, kind, n)| vec![
                Op::ReadFault { reg, kind: first, calls: 1 },
                Op::Doc { reg, kind },
                f.on(reg),
                Op::Ticks(n),
            ]
        ),
        2 => (0..regs, fault(), unconfirming(), any::<bool>()).prop_map(|(reg, f, first, open)| {
            let mut ops = vec![
                Op::ReadFault { reg, kind: first, calls: 1 },
                Op::ZReport { reg },
            ];
            if open {
                ops = vec![
                    Op::ZReport { reg },
                    Op::ReadFault { reg, kind: first, calls: 1 },
                    Op::ShiftOpen { reg },
                ];
            }
            ops.extend([f.on(reg), Op::Ticks(1)]);
            ops
        }),
        // A document a start brought to KVT1 only, a newer one sold after it: the tick's question
        // whether a newer check of the register's own chain proves it.
        2 => (0..regs, fault()).prop_map(|(reg, f)| vec![
            Op::ReadFault { reg, kind: FaultKind::Silent, calls: 1 },
            Op::Doc { reg, kind: Kind::Sale },
            Op::Reboot,
            Op::Doc { reg, kind: Kind::Sale },
            f.on(reg),
            Op::Ticks(1),
        ]),
    ]
    .boxed()
}

/// The callers that work after a link fault only: a backlog drained under a read fault, a drain
/// hold (its first document's answer lost, the request taken or not) asked about under one.
fn fault_and_link_block(regs: usize) -> BoxedStrategy<Vec<Op>> {
    let fault = || fault(true);
    prop_oneof![
        5 => (0..regs, fault(), 1..=3usize, few_rounds()).prop_map(|(reg, f, docs, n)| {
            let mut ops = vec![Op::LinkDown(Down::Refused)];
            ops.extend((0..docs).map(|_| Op::Doc { reg, kind: Kind::Sale }));
            ops.extend([f.on(reg), Op::LinkUp, Op::Ticks(n)]);
            ops
        }),
        5 => (0..regs, fault(), 2..=6usize, any::<bool>(), few_rounds()).prop_map(
            |(reg, f, drop, took, n)| vec![
                Op::LinkDown(Down::Refused),
                Op::Doc { reg, kind: Kind::Sale },
                Op::DropAt { n: drop, took },
                Op::Ticks(1),
                f.on(reg),
                Op::LinkUp,
                Op::Ticks(n),
            ]
        ),
        // The drain's own confirms under an ORDINARY fault: the return-online probe asks first and
        // would take the fault, so the register is already on its way (its session's BEGIN held,
        // then accepted by the resolver: GOING_ONLINE) when the fault comes.
        4 => (0..regs, fault(), 0..=2usize, 2..=3usize, few_rounds()).prop_map(
            |(reg, f, docs, drop, n)| {
                let mut ops = vec![Op::LinkDown(Down::Refused)];
                ops.extend((0..=docs).map(|_| Op::Doc { reg, kind: Kind::Sale }));
                ops.extend([
                    Op::DropAt { n: drop, took: true },
                    Op::Ticks(1),
                    Op::LinkUp,
                    Op::Ticks(1),
                    f.on(reg),
                    Op::Ticks(n),
                ]);
                ops
            }
        ),
        // The drain's first confirm lost, the drain interrupted, a start over the OFFLINE register
        // (its SENT probe brings the document to KVT1): the next drain's re-entry.
        3 => (0..regs, fault(), few_rounds()).prop_map(|(reg, f, n)| vec![
            Op::LinkDown(Down::Refused),
            Op::Doc { reg, kind: Kind::Sale },
            Op::DropAt { n: 3, took: true },
            Op::Ticks(1),
            Op::LinkUp,
            Op::Reboot,
            f.on(reg),
            Op::Ticks(n),
        ]),
        3 => (0..regs, fault(), any::<bool>(), few_rounds()).prop_map(|(reg, f, took, n)| vec![
            Op::DropAt { n: 1, took },
            Op::Doc { reg, kind: Kind::Sale },
            f.on(reg),
            Op::LinkUp,
            Op::Ticks(n),
        ]),
        2 => (0..regs, fault(), 2..=4usize, any::<bool>()).prop_map(|(reg, f, drop, took)| vec![
            Op::LinkDown(Down::Refused),
            Op::Doc { reg, kind: Kind::Sale },
            Op::DropAt { n: drop, took },
            Op::Ticks(1),
            f.on(reg),
            Op::Blink(Down::Silent),
            Op::Doc { reg, kind: Kind::Sale },
            Op::LinkUp,
            Op::Reboot,
        ]),
    ]
    .boxed()
}

/// Make a case of its blocks: at most 30 steps and [`lane::MAX_CASE_ROUNDS`] rounds; in a bare case
/// every document is a sale (no float in the drawer: a cash floor would refuse the others) and the
/// first step opens a shift.
fn finish(regs: usize, bare: bool, blocks: Vec<Vec<Op>>, link_too: bool) -> ReadsCase {
    let mut ops: Vec<Op> = blocks.into_iter().flatten().collect();
    if bare {
        for op in ops.iter_mut() {
            if let Op::Doc { kind, .. } = op {
                *kind = Kind::Sale;
            }
        }
        // (A register's first shift is opened online only — no offline entry without an open shift —
        // so the first document the tax service may not hold is an online shift open.)
        let mut first: Vec<Op> = (0..regs).map(|reg| Op::ShiftOpen { reg }).collect();
        first.extend(ops);
        ops = first;
    }
    ops.truncate(30);
    if link_too && !ops.iter().any(Op::is_link_fault) {
        let at = ops.len() / 3;
        ops[at] = Op::LinkDown(Down::Silent);
    }
    if !ops.iter().any(|op| matches!(op, Op::ReadFault { .. })) {
        let at = ops.len() / 2;
        ops[at] = Op::ReadFault {
            reg: 0,
            kind: FaultKind::Silent,
            calls: 1,
        };
    }
    let mut total = 0usize;
    for op in ops.iter_mut() {
        if let Op::Ticks(n) = op {
            if total + *n > lane::MAX_CASE_ROUNDS {
                *n = 1;
            }
            total += *n;
        }
    }
    let ops = lane::rounding::with_rounding(ops);
    ReadsCase { regs, bare, ops }
}

/// Read faults alone (see the module docs).
pub fn reads_only() -> impl Strategy<Value = ReadsCase> {
    (regs(), prop::bool::weighted(0.25)).prop_flat_map(|(regs, bare)| {
        let block = prop_oneof![
            5 => quiet_op(regs).prop_map(|op| vec![op]),
            1 => (0..regs).prop_map(|reg| vec![Op::ZReport { reg }, Op::ShiftOpen { reg }]),
            6 => fault_block(regs, false),
        ];
        proptest::collection::vec(block, 6..=16)
            .prop_map(move |blocks| finish(regs, bare, blocks, false))
    })
}

/// Read faults and the link lane's whole alphabet (see the module docs).
pub fn reads_and_link() -> impl Strategy<Value = ReadsCase> {
    (regs(), prop::bool::weighted(0.25)).prop_flat_map(|(regs, bare)| {
        let block = prop_oneof![
            5 => lane::block(regs),
            3 => fault_block(regs, true),
            4 => fault_and_link_block(regs),
        ];
        proptest::collection::vec(block, 5..=14)
            .prop_map(move |blocks| finish(regs, bare, blocks, true))
    })
}

/// Run one case on a fresh gateway.
pub fn run_case(case: &ReadsCase, link_too: bool) {
    run_case_masked(case, link_too, true);
}

/// `p12_masked`: false — P12 is judged without its masks (the directed tests'). Gives P12's
/// violations, the masked ones too.
pub fn run_case_masked(
    case: &ReadsCase,
    link_too: bool,
    p12_masked: bool,
) -> Vec<lane::terminal::Hit> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let reads = Reads::new(case.bare, link_too);
        let mut run = Case::new(case.regs, &case.ops, Some(reads)).await;
        run.unmasked = !p12_masked;
        run.run().await;
        run.p12_seen
    })
}

// ─── the findings ─────────────────────────────────────────────────────────────────

/// What a finding is about.
#[derive(Debug, Clone, Copy)]
pub enum What<'a> {
    /// A decision of the asker's window (R1).
    Decided(&'a Decision),
    /// The request that asked was refused though the tax service had taken its document (R2).
    RefusedThoughTaken,
}

/// One entry: a known shape production does not (yet) meet.
pub struct ReadFinding {
    pub id: &'static str,
    /// Seen under an ORDINARY fault: a red (the run fails at its end if it was seen).
    pub ordinary: bool,
    pub what: &'static str,
    /// The deciding caller.
    pub place: &'static str,
    pub condition: fn(&ReadEvent, What) -> bool,
}

fn to_manual(what: What) -> bool {
    matches!(
        what,
        What::Decided(Decision::DocumentManual(_) | Decision::ShiftManual)
    )
}

fn is_held_probe(e: &ReadEvent) -> bool {
    e.caller.starts_with("held probe")
}

/// The lane's findings (see the module docs). The conditions name the caller, the decision and —
/// by `ordinary` against the fault's own class ([`known`]) — the kind of the broken answer.
pub const KNOWN_READ_FINDINGS: &[ReadFinding] = &[
    ReadFinding {
        id: "READ-1",
        ordinary: false,
        what: "Lag / EmptyAnswer at the inline confirm: HTTP 500 REPLAY_LEDGER_DRIFT to the \
               program and the request REJECTED (INLINE_CONFIRM_DRIFT), its document taken and \
               resting SENT",
        place: "services/write_path/inline.rs, the arm InlineConfirmOutcome::Drift",
        condition: |e, what| is_inline_confirm(e) && matches!(what, What::RefusedThoughTaken),
    },
    ReadFinding {
        id: "READ-2",
        ordinary: false,
        what: "Lag / EmptyAnswer at the convergence tick's SENT probe: the document to manual \
               reconciliation (BOOT_SENT_LAST_CHK_MISMATCH_RM)",
        place: "services/reconciliation/boot_phase.rs, dispatch_sent_via_probe, the arm Mismatch \
                (not one of our newer documents)",
        condition: |e, what| e.caller.starts_with("tick: SENT probe") && to_manual(what),
    },
    ReadFinding {
        id: START_SENT_PROBE,
        ordinary: false,
        what: "Lag / EmptyAnswer at the start's SENT probe: the document to manual reconciliation \
               (BOOT_SENT_LAST_CHK_MISMATCH_RM)",
        place: "services/reconciliation/boot_phase.rs, dispatch_sent_via_probe, the arm Mismatch \
                (not one of our newer documents)",
        condition: |e, what| e.caller.starts_with("start: SENT probe") && to_manual(what),
    },
    ReadFinding {
        id: "READ-4",
        ordinary: false,
        what: "Lag / EmptyAnswer at the start's tip guard: the register BLOCKED \
               (TIP_GUARD_STALE_LEDGER), lifted by the next start or a person only",
        place: "services/reconciliation/boot_phase.rs, run_boot_tip_guard, the arm Diverged",
        condition: |e, what| {
            e.caller.starts_with("start: tip guard")
                && matches!(what, What::Decided(Decision::Blocked))
        },
    },
    ReadFinding {
        id: "READ-5",
        ordinary: false,
        what: "\"no document\" (EmptyAnswer, or a Lag over that few documents) at the drain's \
               replay confirm: the document and the shift to manual reconciliation, the register \
               STOP_MODE (SENT_NOT_FOUND_ESCALATED_MANUAL)",
        place: "services/offline_sync/kvt2_confirm.rs, classify_check_result, SentReplay + \
                NotFound -> SentNotFoundDowngrade",
        condition: |e, what| {
            e.caller.starts_with("drain: confirm replay")
                && e.said_nothing
                && (to_manual(what) || matches!(what, What::Decided(Decision::Stopped)))
        },
    },
    ReadFinding {
        id: "READ-6",
        ordinary: false,
        what: "Lag / EmptyAnswer at the held resolver over a drain hold: the hold marked for a \
               person (HELD_NEEDS_A_PERSON; monotone: its drain is never interrupted again)",
        place: "services/reconciliation/held_resolution.rs, needs_a_person / kept",
        condition: |e, what| {
            e.caller.starts_with("held ")
                && matches!(what, What::Decided(Decision::MarkedForAPerson))
        },
    },
    ReadFinding {
        id: "READ-7",
        ordinary: false,
        what: "Lag / EmptyAnswer at the held resolver while the register sells offline over an \
               interrupted drain's hold: OFFLINE -> STOP_MODE (OFFLINE_DRAIN_INTERRUPT_ENDED), \
               and the pass ends without resolving the hold",
        place: "services/reconciliation/held_resolution.rs, resolve_held_for_fn -> restore_stop",
        condition: |e, what| {
            is_held_probe(e) && matches!(what, What::Decided(Decision::StopRestored))
        },
    },
    // The four below follow from a finding above without a further broken answer: their conditions
    // are over the ledger ([`Case::reads_explains_rest`], [`Case::manual_tip`],
    // [`Case::dead_session`]), not over an event.
    ReadFinding {
        id: RESTS_AT_KVT2,
        ordinary: false,
        what: "after READ-1: the taken document is confirmed to KVT2 and rests there (the \
               finalize finds its request REJECTED, not in progress); no loop looks at a KVT2 \
               document",
        place: "services/reconciliation/online_convergence.rs, run_tick_for_fn (SENT / KVT1 / \
                ERROR_RETRYABLE only); services/write_path/stage_finalize.rs, InboxDoneMissing",
        condition: |_, _| false,
    },
    ReadFinding {
        id: MANUAL_TIP,
        ordinary: false,
        what: "after READ-2 / READ-3 / READ-5: the document in manual reconciliation is the tax \
               service's latest check, and is not taken for ours any more: on TRUE answers the \
               next start BLOCKS the register (TIP_GUARD_STALE_LEDGER), older SENT documents \
               follow it to manual reconciliation, older KVT1 ones rest for good",
        place: "services/reconciliation/boot_phase.rs, run_boot_tip_guard (the expected tip is \
                the newest of SENT / KVT1 / KVT2 / ACK) and dispatch_sent_via_probe, the arm \
                Mismatch",
        condition: |_, _| false,
    },
    ReadFinding {
        id: DEAD_SESSION,
        ordinary: false,
        what: "after READ-3 / READ-12 over a drained document of the live offline session: its \
               BEGIN in manual reconciliation — every offline sale refused (503 \
               OFFLINE_SESSION_BEGIN_PENDING); its last document so — the drain skips the empty \
               backlog and never ends the session: GOING_ONLINE for good (503 NODE_GOING_ONLINE)",
        place: "services/write_path/inline.rs, ensure_offline_session_begin; \
                services/offline_sync/backlog_drain.rs, OFFLINE_DRAIN_SKIPPED_EMPTY_BACKLOG",
        condition: |_, _| false,
    },
    // Its condition is over the ledger too ([`Case::offline_over_a_lost_begin`]), and only after
    // an EMPTY answer: one that named an older document of ours leaves the BEGIN `SENT`
    // (bd `PRRO_GATE-l78f`).
    ReadFinding {
        id: LOST_BEGIN,
        ordinary: false,
        what: "an empty answer (EmptyAnswer, or a Lag past the register's first document) at the \
               start's SENT probe sent the session's BEGIN to manual reconciliation: OFFLINE for \
               good; no ruling applies to such a document; open item",
        place: "services/reconciliation/boot_phase.rs, dispatch_sent_via_probe, the arm Mismatch \
                over an empty id; services/offline_sync/return_online_probe.rs, \
                own_session_at_tax_service",
        condition: |_, _| false,
    },
];

const Z_PENDING: &str = "Z_QUIESCENCE_PENDING";

const RESTS_AT_KVT2: &str = "READ-11";
const MANUAL_TIP: &str = "READ-12";
const DEAD_SESSION: &str = "READ-13";
const LOST_BEGIN: &str = "READ-14";
/// The one finding READ-14 follows from.
const START_SENT_PROBE: &str = "READ-3";

fn known(e: &ReadEvent, what: What) -> Option<&'static ReadFinding> {
    KNOWN_READ_FINDINGS
        .iter()
        .find(|f| f.ordinary == e.kind.ordinary() && (f.condition)(e, what))
}

/// What a finding left behind: the only things admitted after it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Mark {
    /// The register's mode, until it changes.
    Mode(String),
    /// A document in manual reconciliation / dead.
    Document(String),
    /// The register's shift in manual reconciliation / `ERROR`.
    Shift,
    /// A request refused though its document is taken (its key).
    Request(String),
}

#[derive(Debug, Clone)]
struct Taint {
    reg: usize,
    finding: &'static str,
    mark: Mark,
}

// ─── the lane's part of a case ────────────────────────────────────────────────────

/// The "read answers" part of a [`Case`].
pub struct Reads {
    pub bare: bool,
    pub link_too: bool,
    taints: Vec<Taint>,
    /// Documents READ-3 sent to manual reconciliation on an EMPTY answer.
    lost_to_nothing: HashSet<String>,
    /// The distorted questions of the last request.
    last: Vec<ReadEvent>,
    /// Critical rows written inside a finding's window.
    rows: HashSet<i64>,
    /// The register's last shift command answered "pending" (the witness then says `Unknown`; the
    /// tax service took it, so the shift is what it says).
    pending_shift: HashMap<usize, &'static str>,
    /// Taken documents left unconfirmed by a broken answer to their inline confirm.
    unconfirmed: HashMap<String, ReadEvent>,
    /// Registers a finding blocked (the row that lifts the block at a later start is theirs).
    blocked: HashSet<usize>,
    /// Registers whose Z was refused over a waiting document, and the shift it was to close.
    refused_z: HashMap<usize, String>,
    stats: Stats,
}

impl Reads {
    pub fn new(bare: bool, link_too: bool) -> Reads {
        Reads {
            bare,
            link_too,
            taints: Vec::new(),
            lost_to_nothing: HashSet::new(),
            last: Vec::new(),
            rows: HashSet::new(),
            pending_shift: HashMap::new(),
            unconfirmed: HashMap::new(),
            blocked: HashSet::new(),
            refused_z: HashMap::new(),
            stats: Stats::default(),
        }
    }

    fn taint(&mut self, reg: usize, finding: &'static str, mark: Mark) {
        if mark == Mark::Mode("BLOCKED".into()) {
            self.blocked.insert(reg);
        }
        if !self.taints.iter().any(|t| t.reg == reg && t.mark == mark) {
            self.taints.push(Taint { reg, finding, mark });
        }
    }

    /// The distorted questions of the last request (P12's record).
    pub fn last_events(&self) -> &[ReadEvent] {
        &self.last
    }

    fn mode_taint(&self, reg: usize) -> Option<&Taint> {
        self.taints
            .iter()
            .find(|t| t.reg == reg && matches!(t.mark, Mark::Mode(_)))
    }

    fn shift_taint(&self, reg: usize) -> Option<&Taint> {
        self.taints
            .iter()
            .find(|t| t.reg == reg && t.mark == Mark::Shift)
    }

    /// The finding that left document `id` where it is (P12's record).
    pub fn finding_over(&self, id: &str) -> Option<&'static str> {
        self.taints
            .iter()
            .find(|t| matches!(&t.mark, Mark::Document(d) if d == id))
            .map(|t| t.finding)
    }

    fn document_taint(&self, id: &str) -> bool {
        self.taints
            .iter()
            .any(|t| matches!(&t.mark, Mark::Document(d) if d == id))
    }

    fn request_taint(&self, idem: &str) -> bool {
        self.taints
            .iter()
            .any(|t| matches!(&t.mark, Mark::Request(r) if r == idem))
    }
}

/// The name of the program's answer for the table.
fn answer_text(answer: Option<&Answer>) -> String {
    match answer {
        None => "the program not answered (the process died)".into(),
        Some(a) if a.done() => "answered 200 done".into(),
        Some(a) if (200..300).contains(&a.status) => format!("answered {} pending", a.status),
        Some(a) => format!("refused to the program ({} {})", a.status, a.code),
    }
}

fn is_inline_confirm(e: &ReadEvent) -> bool {
    e.caller.starts_with("inline confirm")
}

const R1: &str = "R1 (no final decision from a broken report)";
const R2: &str = "R2 (the truth to the cash-register program under a read fault)";

impl Case {
    fn r(&mut self) -> &mut Reads {
        self.reads.as_mut().expect("a read-answers case")
    }

    /// The step `ReadFault`.
    pub fn reads_fault(&mut self, reg: usize, kind: FaultKind, calls: usize) {
        let fn_id = self.lane.registers[reg].fn_id.clone();
        let replaced = self.lane.link.set_read_fault(&fn_id, kind, calls);
        let stats = &mut self.r().stats;
        *stats.steps.entry(kind).or_insert(0) += 1;
        if let Some(old) = replaced {
            stats.ended(&old);
        }
    }

    /// Before a clean restart: is a fault live over it?
    pub fn reads_before_reboot(&mut self) {
        let live = (self.lane.fns().iter()).any(|f| self.lane.link.read_fault(f).is_some());
        if let Some(reads) = self.reads.as_mut() {
            reads.stats.reboot_under_fault |= live;
        }
    }

    /// R3's all-clear: no read fault left.
    pub fn reads_all_clear(&mut self) {
        let left = self.lane.link.clear_read_faults();
        if let Some(reads) = self.reads.as_mut() {
            for fault in &left {
                reads.stats.ended(fault);
            }
        }
    }

    /// R1, first half: every distorted question since the last look — what its caller did with the
    /// answer. A decision a person (or a later start) has to undo is a finding of the table or the
    /// end of the case. `asked`: the register whose request was just answered, and the answer.
    pub async fn reads_judge(&mut self, asked: Option<(usize, Option<&Answer>)>) {
        if self.reads.is_none() {
            return;
        }
        self.lane.link.close_reads().await;
        let mut events = self.lane.link.take_reads();
        let fns = self.lane.fns();
        for e in &mut events {
            let reg = fns
                .iter()
                .position(|f| *f == e.fn_id)
                .expect("a register of the case");
            if let Some((of, answer)) = asked {
                if of == reg && is_inline_confirm(e) {
                    e.answered = Some(answer_text(answer));
                }
            }
            self.note(format!(
                "   r{reg} asked by {}: {} -> {}",
                e.caller,
                e.kind.label(),
                e.did()
            ));
            self.r().stats.event(e);
            for d in e.decisions() {
                // Told the truth it would have done the same (`Unopenable` keeps the true id).
                let followed = matches!(d, Decision::Blocked | Decision::DocumentManual(_))
                    && (e.caller.contains("tip guard") || e.caller.contains("SENT probe"))
                    && self.manual_tip(reg);
                let finding = known(e, What::Decided(&d))
                    .map(|f| f.id)
                    .or(followed.then_some(MANUAL_TIP));
                let Some(id) = finding else {
                    self.fail(
                        R1,
                        format!(
                            "register {reg}: {} got {} and {}\nTRACE   the rows it wrote: {:?}",
                            e.caller,
                            e.kind.label(),
                            d.label(),
                            e.rows
                        ),
                    );
                };
                let mark = match &d {
                    Decision::Blocked => Some(Mark::Mode("BLOCKED".into())),
                    Decision::CryptoDegraded => Some(Mark::Mode("CRYPTO_DEGRADED".into())),
                    Decision::Stopped | Decision::StopRestored => {
                        Some(Mark::Mode("STOP_MODE".into()))
                    }
                    Decision::DocumentManual(id) | Decision::DocumentDead(id) => {
                        Some(Mark::Document(id.clone()))
                    }
                    Decision::ShiftManual => Some(Mark::Shift),
                    Decision::MarkedForAPerson => None,
                };
                let reads = self.r();
                if let (START_SENT_PROBE, true, Decision::DocumentManual(doc)) =
                    (id, e.said_nothing, &d)
                {
                    reads.lost_to_nothing.insert(doc.clone());
                }
                if let Some(mark) = mark {
                    reads.taint(reg, id, mark);
                }
                reads.rows.extend(e.rows.iter().map(|(row, _, _)| *row));
                reads.stats.finding(id);
            }
        }
        if asked.is_some() {
            self.r().last = events;
        }
        // A mode that has changed since is no longer the finding's.
        let mut modes = Vec::new();
        for fn_id in &fns {
            modes.push(gateway::node_mode(self.lane.db(), fn_id).await);
        }
        self.r()
            .taints
            .retain(|t| !matches!(&t.mark, Mark::Mode(m) if *m != modes[t.reg]));
    }

    /// R1, second half: the ledger after every step. Nothing is confirmed (`SENT` and on) that the
    /// tax service does not hold; no register is `BLOCKED` / `CRYPTO_DEGRADED`; with read faults
    /// alone every register is `ONLINE` and no document and no shift is in manual reconciliation or
    /// refused.
    pub async fn reads_state(&mut self) {
        if self.reads.is_none() {
            return;
        }
        self.reads_follow_a_manual_tip().await;
        let reads = self.reads.as_ref().expect("a read-answers case");
        for (reg, r) in self.lane.registers.iter().enumerate() {
            let held: HashSet<String> = (self.lane.link.peer(&r.fn_id).wire_issues().into_iter())
                .filter_map(|w| w.document_id)
                .collect();
            let docs = gateway::ledger(self.lane.db(), &r.fn_id).await;
            for d in &docs {
                if matches!(d.state.as_str(), "SENT" | "KVT1" | "KVT2" | "ACK")
                    && !held.contains(&d.document_id)
                {
                    self.fail(
                        R1,
                        format!(
                            "register {reg}: marked accepted, and the tax service does not hold \
                             it: {d:?}"
                        ),
                    );
                }
                if !reads.link_too
                    && matches!(
                        d.state.as_str(),
                        "REQUIRES_MANUAL_RECONCILIATION" | "REJECTED" | "ABORTED" | "CANCELLED"
                    )
                    && !reads.document_taint(&d.document_id)
                {
                    self.fail(
                        R1,
                        format!("register {reg}: under read faults alone, a document is {d:?}"),
                    );
                }
            }
            let mode = gateway::node_mode(self.lane.db(), &r.fn_id).await;
            let wrong = if reads.link_too {
                matches!(mode.as_str(), "BLOCKED" | "CRYPTO_DEGRADED")
            } else {
                mode != "ONLINE"
            };
            if wrong && reads.mode_taint(reg).is_none() {
                self.fail(
                    R1,
                    format!("register {reg} is {mode}, and no broken answer it was given says why"),
                );
            }
            let shifts: Vec<String> = sqlx::query_scalar(
                "SELECT state FROM shifts WHERE fiscal_number = ? \
                   AND state IN ('REQUIRES_MANUAL_RECONCILIATION', 'ERROR')",
            )
            .bind(&r.fn_id)
            .fetch_all(self.lane.db())
            .await
            .unwrap();
            if !reads.link_too && !shifts.is_empty() && reads.shift_taint(reg).is_none() {
                self.fail(
                    R1,
                    format!("register {reg}: under read faults alone, a shift is {shifts:?}"),
                );
            }
        }
    }

    /// Is the tax service's latest check of the register a document a finding sent to manual
    /// reconciliation?
    fn manual_tip(&self, reg: usize) -> bool {
        let Some(reads) = &self.reads else {
            return false;
        };
        let peer = self.lane.link.peer(&self.lane.registers[reg].fn_id);
        (peer.wire_issues().last())
            .and_then(|w| w.document_id.clone())
            .is_some_and(|id| reads.document_taint(&id))
    }

    /// READ-12, on true answers: under a [`Case::manual_tip`] the register blocked by a start and
    /// the documents that followed the tip to manual reconciliation. And the Critical row a later
    /// start lifts a finding's block with.
    async fn reads_follow_a_manual_tip(&mut self) {
        for reg in 0..self.lane.registers.len() {
            let fn_id = self.lane.registers[reg].fn_id.clone();
            let mut admitted: Vec<&str> = Vec::new();
            if self.manual_tip(reg) {
                if gateway::node_mode(self.lane.db(), &fn_id).await == "BLOCKED" {
                    // (A block lifted and set again within the step has its mark already.)
                    admitted.push("TIP_GUARD_STALE_LEDGER");
                    if self.r().mode_taint(reg).is_none() {
                        let reads = self.r();
                        reads.taint(reg, MANUAL_TIP, Mark::Mode("BLOCKED".into()));
                        reads.stats.finding(MANUAL_TIP);
                        self.note(format!(
                            "   {MANUAL_TIP} on r{reg}: BLOCKED on a true answer"
                        ));
                    }
                }
                for d in gateway::ledger(self.lane.db(), &fn_id).await {
                    if d.state == "REQUIRES_MANUAL_RECONCILIATION"
                        && !self.r().document_taint(&d.document_id)
                    {
                        let reads = self.r();
                        reads.taint(reg, MANUAL_TIP, Mark::Document(d.document_id.clone()));
                        reads.stats.finding(MANUAL_TIP);
                        self.note(format!(
                            "   {MANUAL_TIP} on r{reg}: lnd {} to manual reconciliation on a true \
                             answer",
                            d.lnd
                        ));
                    }
                }
            }
            if self.r().blocked.contains(&reg) {
                admitted.push("TIP_GUARD_BLOCK_LIFTED_AT_BOOT");
            }
            for event in admitted {
                let rows: Vec<i64> = sqlx::query_scalar(
                    "SELECT audit_id FROM audit_log \
                     WHERE audit_id > ? AND event_type = ? AND entity_id = ?",
                )
                .bind(self.audit_mark)
                .bind(event)
                .bind(&fn_id)
                .fetch_all(self.lane.db())
                .await
                .unwrap();
                self.r().rows.extend(rows);
            }
        }
    }

    /// READ-13: the live offline session of the register holds a document a finding sent to manual
    /// reconciliation. Gives the refusal this explains: `OFFLINE` over its BEGIN, or
    /// `GOING_ONLINE` with nothing of the session left to deliver.
    async fn dead_session(&self, reg: usize) -> Option<&'static str> {
        let reads = self.reads.as_ref()?;
        let fn_id = self.lane.registers[reg].fn_id.as_str();
        let docs: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT lower(hex(fd.document_id)), fd.doc_type, fd.state FROM fiscal_documents fd \
               JOIN offline_sessions s ON s.offline_session_id = fd.offline_session_id \
             WHERE s.fiscal_number = ? AND s.state IN ('OPENING', 'OPEN', 'DRAINING')",
        )
        .bind(fn_id)
        .fetch_all(self.lane.db())
        .await
        .unwrap();
        let manual: Vec<&str> = (docs.iter())
            .filter(|(id, _, state)| {
                state == "REQUIRES_MANUAL_RECONCILIATION" && reads.document_taint(id)
            })
            .map(|(_, doc_type, _)| doc_type.as_str())
            .collect();
        let delivered = (docs.iter()).all(|(_, _, s)| !lane::RESTING.contains(&s.as_str()));
        match gateway::node_mode(self.lane.db(), fn_id).await.as_str() {
            "OFFLINE" if manual.contains(&"OFFLINE_SESSION_BEGIN") => {
                Some("OFFLINE_SESSION_BEGIN_PENDING")
            }
            "GOING_ONLINE" if !manual.is_empty() && delivered => Some("NODE_GOING_ONLINE"),
            _ => None,
        }
    }

    /// READ-14: the node is `OFFLINE` over a live offline session whose BEGIN is in manual
    /// reconciliation because READ-3 sent it there on an empty answer.
    async fn offline_over_a_lost_begin(&self, reg: usize) -> bool {
        let Some(reads) = &self.reads else {
            return false;
        };
        let begins: Vec<String> = sqlx::query_scalar(
            "SELECT lower(hex(fd.document_id)) FROM fiscal_documents fd \
               JOIN offline_sessions s ON s.offline_session_id = fd.offline_session_id \
               JOIN node_state ns ON ns.fiscal_number = s.fiscal_number \
             WHERE s.fiscal_number = ? AND ns.mode = 'OFFLINE' \
               AND s.state IN ('OPENING', 'OPEN', 'DRAINING') \
               AND fd.doc_type = 'OFFLINE_SESSION_BEGIN' \
               AND fd.state = 'REQUIRES_MANUAL_RECONCILIATION'",
        )
        .bind(&self.lane.registers[reg].fn_id)
        .fetch_all(self.lane.db())
        .await
        .unwrap();
        begins.iter().any(|d| reads.lost_to_nothing.contains(d))
    }

    /// P4: is this refusal, with the link down, READ-13's?
    pub async fn reads_admits_refusal(&mut self, reg: usize, ans: &Ans) -> bool {
        let Ans::Refused(code) = ans else {
            return false;
        };
        let admitted = self.dead_session(reg).await == Some(code.as_str());
        if admitted {
            self.r().stats.finding(DEAD_SESSION);
        }
        admitted
    }

    /// READ-11 / READ-12 / READ-13 at the settle: the register works and every document of it still
    /// resting is one READ-1 refused to the program, in `KVT2` — or one in `KVT1` under a
    /// [`Case::manual_tip`] (every tick's confirm of it is a structural drift); or it is
    /// `GOING_ONLINE` over a [`Case::dead_session`]; or READ-14
    /// ([`Case::offline_over_a_lost_begin`]).
    pub async fn reads_explains_rest(&self, reg: usize) -> Option<&'static str> {
        let reads = self.reads.as_ref()?;
        let fn_id = self.lane.registers[reg].fn_id.clone();
        if gateway::node_mode(self.lane.db(), &fn_id).await != "ONLINE" {
            let dead = self.dead_session(reg).await == Some("NODE_GOING_ONLINE");
            if !dead && self.offline_over_a_lost_begin(reg).await {
                return Some(LOST_BEGIN);
            }
            return dead.then_some(DEAD_SESSION);
        }
        let mut refused: HashSet<String> = HashSet::new();
        for q in self.w.reqs.iter().filter(|q| q.reg == reg) {
            if reads.request_taint(&q.idem) {
                let docs = lane::documents_of(self.lane.db(), &fn_id, &q.idem).await;
                refused.extend(docs.into_iter().map(|(id, _, _)| id));
            }
        }
        let resting: Vec<gateway::LedgerDoc> = gateway::ledger(self.lane.db(), &fn_id)
            .await
            .into_iter()
            .filter(|d| lane::RESTING.contains(&d.state.as_str()))
            .collect();
        let at_kvt2 =
            |d: &gateway::LedgerDoc| d.state == "KVT2" && refused.contains(&d.document_id);
        let under_the_tip = self.manual_tip(reg);
        if resting.is_empty()
            || !(resting.iter()).all(|d| at_kvt2(d) || (under_the_tip && d.state == "KVT1"))
        {
            return None;
        }
        Some(if resting.iter().all(at_kvt2) {
            RESTS_AT_KVT2
        } else {
            MANUAL_TIP
        })
    }

    /// The settle stopped for `finding`: the ones that rest until then are counted here.
    pub fn reads_settled_over(&mut self, finding: &'static str) {
        if [RESTS_AT_KVT2, MANUAL_TIP, DEAD_SESSION, LOST_BEGIN].contains(&finding) {
            self.r().stats.finding(finding);
        }
    }

    /// The document of request `idem` the tax service took, if it did.
    async fn taken(&self, reg: usize, idem: &str) -> Option<String> {
        let fn_id = self.lane.registers[reg].fn_id.as_str();
        let held: Vec<String> = (self.lane.link.peer(fn_id).wire_issues().into_iter())
            .filter_map(|w| w.document_id)
            .collect();
        lane::documents_of(self.lane.db(), fn_id, idem)
            .await
            .into_iter()
            .map(|(id, _, _)| id)
            .find(|id| held.contains(id))
    }

    /// R2 on the answer of the request just asked; and in `reads_only` no request is refused
    /// unless the program itself asked out of turn. Gives the answer as the witness keeps it: a
    /// taken document's request that a finding refused has no true answer yet (`NoAnswer`).
    pub async fn reads_after_fresh_answer(&mut self, ans: Ans) -> Ans {
        let Some(reads) = &self.reads else {
            return ans;
        };
        let idx = self.w.reqs.len() - 1;
        let (reg, command, idem) = {
            let q = &self.w.reqs[idx];
            (q.reg, q.command, q.idem.clone())
        };
        let asked = reads.last.iter().find(|e| is_inline_confirm(e)).cloned();
        let link_too = reads.link_too;
        let is_shift = matches!(command, "SHIFT_OPEN" | "Z_REPORT");
        match &ans {
            Ans::Refused(code) => {
                if let Some(doc) = self.taken(reg, &idem).await {
                    let finding = asked
                        .as_ref()
                        .and_then(|e| known(e, What::RefusedThoughTaken).map(|f| (e, f)));
                    let Some((e, f)) = finding else {
                        self.fail(
                            R2,
                            format!(
                                "{idem} {command} answered refused ({code}); the tax service took \
                                 its document {doc}; the broken answer: {:?}",
                                asked.as_ref().map(|e| (e.caller, e.kind.label()))
                            ),
                        );
                    };
                    let e = e.clone();
                    let reads = self.r();
                    reads.taint(reg, f.id, Mark::Request(idem));
                    reads.rows.extend(e.rows.iter().map(|(id, _, _)| *id));
                    reads.stats.finding(f.id);
                    if is_shift {
                        reads.pending_shift.insert(reg, command);
                    }
                    reads.unconfirmed.insert(doc, e);
                    self.w.reqs[idx].ans = Ans::NoAnswer;
                    return Ans::NoAnswer;
                }
                if !link_too && self.reads_explains(reg).is_none() {
                    self.refused_in_its_turn(reg, &idem, command, code).await;
                }
                if command == "Z_REPORT" && code == Z_PENDING {
                    let (shift, _) = self.current_shift(reg).await;
                    let reads = self.r();
                    reads.refused_z.insert(reg, shift.unwrap_or_default());
                    reads.stats.z("refused over a waiting document");
                }
            }
            Ans::NoAnswer => {
                if !link_too && asked.is_none() {
                    self.fail(
                        R2,
                        format!(
                            "under read faults alone {idem} {command} is not confirmed, and no \
                             broken answer it was given says why"
                        ),
                    );
                }
                let doc = self.taken(reg, &idem).await;
                let reads = self.r();
                if is_shift && doc.is_some() {
                    reads.pending_shift.insert(reg, command);
                }
                if let (Some(doc), Some(e)) = (doc, asked) {
                    reads.unconfirmed.insert(doc, e);
                }
            }
            Ans::Done { .. } => {}
        }
        ans
    }

    /// `reads_only`: a request the tax service was not even sent was refused. Out of turn (the
    /// program opens an open shift, sells with none) it is the program's own; in its turn it is
    /// unjustified — but a Z, and no other request, over a document that waits for its confirmation
    /// (the module docs' rule) or over what a finding left behind.
    async fn refused_in_its_turn(&mut self, reg: usize, idem: &str, command: &str, code: &str) {
        let reads = self.reads.as_ref().expect("a read-answers case");
        let open = match self.w.regs[reg].shift {
            Shift::Open => true,
            Shift::Closed => false,
            Shift::Unknown => reads.pending_shift.get(&reg) == Some(&"SHIFT_OPEN"),
        };
        if open == (command == "SHIFT_OPEN") {
            return;
        }
        let internal = code == "Z_DISPATCH_INTERNAL";
        if command != "Z_REPORT" || !(internal || code == Z_PENDING) {
            self.fail(
                R1,
                format!("under read faults alone {idem} {command} is refused: {code}"),
            );
        }
        let docs = gateway::ledger(self.lane.db(), &self.lane.registers[reg].fn_id).await;
        let mut waiting: Vec<(String, String, &ReadEvent)> = Vec::new();
        for d in &docs {
            if reads.document_taint(&d.document_id) {
                let line = format!(
                    "{command} refused ({code}) over a {} a finding left {}",
                    d.doc_type, d.state
                );
                *self.r().stats.follow_ups.entry(line).or_insert(0) += 1;
                return;
            }
            if let Some(e) = reads.unconfirmed.get(&d.document_id) {
                if matches!(d.state.as_str(), "SENT" | "KVT1" | "KVT2") {
                    waiting.push((d.doc_type.clone(), d.state.clone(), e));
                }
            }
        }
        // An ordinary fault's document is named first. (The internal refusal is READ-11's
        // document's only: it cannot be finalized.)
        if internal {
            waiting.retain(|(_, state, e)| state == "KVT2" && !e.kind.ordinary());
        }
        waiting.sort_by_key(|(_, _, e)| !e.kind.ordinary());
        let Some((doc_type, state, e)) = waiting.first() else {
            self.fail(
                R1,
                format!("under read faults alone {idem} {command} is refused: {code}"),
            );
        };
        let line = format!(
            "{command} refused ({code}) over a {doc_type} waiting in {state} after {}",
            if e.kind.ordinary() {
                "an ordinary fault"
            } else {
                "Lag / EmptyAnswer"
            }
        );
        *self.r().stats.follow_ups.entry(line).or_insert(0) += 1;
    }

    /// The register's current shift (its id) and that shift's state.
    async fn current_shift(&self, reg: usize) -> (Option<String>, String) {
        sqlx::query_as(
            "SELECT lower(hex(current_shift_id)), shift_state FROM node_state \
             WHERE fiscal_number = ?",
        )
        .bind(&self.lane.registers[reg].fn_id)
        .fetch_one(self.lane.db())
        .await
        .unwrap()
    }

    /// The rule on a Z refused over a waiting document (the module docs), the settle's question
    /// about a WORKING register: is a Z to be asked again, with a new key? Not once the shift it
    /// was to close is closed.
    pub async fn reads_refused_z(&mut self, reg: usize) -> bool {
        let Some(shift) = (self.reads.as_ref()).and_then(|r| r.refused_z.get(&reg).cloned()) else {
            return false;
        };
        let (now, state) = self.current_shift(reg).await;
        let the_same = now.as_deref() == Some(shift.as_str());
        if !the_same || state == "CLOSED" {
            let reads = self.r();
            reads.refused_z.remove(&reg);
            reads.stats.z("the shift closed by a later Z");
        }
        the_same && state == "OPENED"
    }

    /// The answer of the Z asked again. `Some(why)`: refused still — a finding if it is so at the
    /// settle's bound. Over a document a finding sent to manual reconciliation (it waits for a
    /// person, not for its confirmation) the refusal is that finding's.
    pub async fn reads_z_asked_again(&mut self, reg: usize, ans: &Ans) -> Option<String> {
        match ans {
            Ans::Done { .. } => {
                let reads = self.r();
                reads.refused_z.remove(&reg);
                reads.stats.z("asked again with a new key: accepted");
                None
            }
            // It died, or is on its way: the next round looks at the shift again.
            Ans::NoAnswer => None,
            Ans::Refused(code) => {
                let of_the_shift: Vec<String> = sqlx::query_scalar(
                    "SELECT lower(hex(fd.document_id)) FROM fiscal_documents fd \
                       JOIN node_state ns ON ns.current_shift_id = fd.shift_id \
                     WHERE ns.fiscal_number = ? AND fd.state = 'REQUIRES_MANUAL_RECONCILIATION'",
                )
                .bind(&self.lane.registers[reg].fn_id)
                .fetch_all(self.lane.db())
                .await
                .unwrap();
                let reads = self.r();
                if of_the_shift.iter().any(|id| reads.document_taint(id)) {
                    reads.refused_z.remove(&reg);
                    reads
                        .stats
                        .z("asked again: refused over a finding's document");
                    return None;
                }
                Some(format!(
                    "a Z refused over a waiting document, asked again with a new key, is refused: \
                     {code}"
                ))
            }
        }
    }

    /// R2 on a replay (`ans` — its answer): a request whose document the tax service took is never
    /// refused, unless a finding left it so (`true`: admitted, the witness keeps what it had).
    pub async fn reads_admits_replay(&mut self, idx: usize, ans: &Ans) -> bool {
        let Some(reads) = &self.reads else {
            return false;
        };
        let q = self.w.reqs[idx].clone();
        let Ans::Refused(code) = ans else {
            return false;
        };
        // A recorded request is answered before the cash floor: no finding admits its refusal.
        if code.starts_with("CASH_INSUFFICIENT") {
            return false;
        }
        // Answered done, and a finding sent its document to manual reconciliation since.
        if let Ans::Done { doc, .. } = &q.ans {
            if !reads.document_taint(doc) {
                return false;
            }
            let line = format!(
                "the replay of a {} answered done before, its document in manual reconciliation \
                 since ({code})",
                q.command
            );
            self.note(format!(
                "the replay of {} refused ({code}): admitted",
                q.idem
            ));
            *self.r().stats.follow_ups.entry(line).or_insert(0) += 1;
            return true;
        }
        let Some(doc) = self.taken(q.reg, &q.idem).await else {
            return false;
        };
        if reads.request_taint(&q.idem)
            || reads.document_taint(&doc)
            || reads.mode_taint(q.reg).is_some()
        {
            self.note(format!(
                "the replay of {} refused ({code}): admitted",
                q.idem
            ));
            self.r().stats.replays_refused += 1;
            return true;
        }
        self.fail(
            R2,
            format!(
                "the replay of {} {} (answered \"pending\" before) is refused ({code}); the tax \
                 service holds its document {doc}",
                q.idem, q.command
            ),
        );
    }

    /// The finding that keeps register `reg` from working (its mode, or its shift), if one does.
    pub fn reads_explains(&self, reg: usize) -> Option<&'static str> {
        let reads = self.reads.as_ref()?;
        (reads.mode_taint(reg).or(reads.shift_taint(reg))).map(|t| t.finding)
    }

    /// Is a document the tax service holds, and no request was answered done with, one a finding
    /// left so?
    pub async fn reads_admits_at_server(&self, reg: usize, id: &str) -> bool {
        let Some(reads) = &self.reads else {
            return false;
        };
        if reads.document_taint(id) {
            return true;
        }
        let fn_id = self.lane.registers[reg].fn_id.as_str();
        for q in self.w.reqs.iter().filter(|q| q.reg == reg) {
            if q.ans == Ans::NoAnswer
                && reads.request_taint(&q.idem)
                && lane::documents_of(self.lane.db(), fn_id, &q.idem)
                    .await
                    .iter()
                    .any(|(d, _, _)| d == id)
            {
                return true;
            }
        }
        false
    }

    /// Was the row written inside a finding's window (P6)?
    pub fn reads_admits_row(&self, audit_id: i64) -> bool {
        (self.reads.as_ref()).is_some_and(|r| r.rows.contains(&audit_id))
    }

    /// The case ran to its end: its numbers into the run's.
    pub async fn reads_record(&mut self) {
        let Some(mut reads) = self.reads.take() else {
            return;
        };
        reads.stats.cases = 1;
        reads.stats.bare = usize::from(reads.bare);
        for _ in 0..reads.refused_z.len() {
            (reads.stats).z("not asked again: a finding keeps the register, or no shift is open");
        }
        reads.stats.settle.push(self.settle_rounds);
        let mut run = RUN.lock().unwrap();
        run.get_or_insert_with(Stats::default).add(&reads.stats);
    }
}

// ─── the counters and R4's table ──────────────────────────────────────────────────

#[derive(Debug, Default)]
struct Stats {
    cases: usize,
    bare: usize,
    /// Steps generated and run.
    steps: BTreeMap<FaultKind, usize>,
    /// Questions answered under the fault, and those where the gateway was handed something else
    /// than the truth.
    used: BTreeMap<FaultKind, usize>,
    distorted: BTreeMap<FaultKind, usize>,
    /// Faults that ended (replaced, or the all-clear) with no question met / with some of their
    /// calls left.
    unmet: BTreeMap<FaultKind, usize>,
    partly: BTreeMap<FaultKind, usize>,
    reboot_under_fault: bool,
    cases_reboot_under_fault: usize,
    /// R4: `(caller, kind)` → what it did → how often.
    table: BTreeMap<(&'static str, FaultKind), BTreeMap<String, usize>>,
    /// Findings: times seen, and cases they were seen in.
    findings: BTreeMap<&'static str, usize>,
    finding_cases: BTreeMap<&'static str, usize>,
    replays_refused: usize,
    /// `reads_only`: requests refused in their turn, by what was in the way.
    follow_ups: BTreeMap<String, usize>,
    /// The Zs refused over a waiting document, and what became of them.
    refused_z: BTreeMap<&'static str, usize>,
    settle: Vec<usize>,
}

fn add_all<K: Ord + Copy>(to: &mut BTreeMap<K, usize>, from: &BTreeMap<K, usize>) {
    for (k, n) in from {
        *to.entry(*k).or_insert(0) += n;
    }
}

impl Stats {
    fn ended(&mut self, fault: &ReadFault) {
        if fault.used == 0 {
            *self.unmet.entry(fault.kind).or_insert(0) += 1;
        } else if fault.calls_left > 0 {
            *self.partly.entry(fault.kind).or_insert(0) += 1;
        }
    }

    fn event(&mut self, e: &ReadEvent) {
        *self.used.entry(e.kind).or_insert(0) += 1;
        if e.distorted {
            *self.distorted.entry(e.kind).or_insert(0) += 1;
        }
        let row = self.table.entry((e.caller, e.kind)).or_default();
        *row.entry(e.did()).or_insert(0) += 1;
    }

    fn finding(&mut self, id: &'static str) {
        *self.findings.entry(id).or_insert(0) += 1;
    }

    fn z(&mut self, what: &'static str) {
        *self.refused_z.entry(what).or_insert(0) += 1;
    }

    fn add(&mut self, one: &Stats) {
        self.cases += one.cases;
        self.bare += one.bare;
        add_all(&mut self.steps, &one.steps);
        add_all(&mut self.used, &one.used);
        add_all(&mut self.distorted, &one.distorted);
        add_all(&mut self.unmet, &one.unmet);
        add_all(&mut self.partly, &one.partly);
        self.cases_reboot_under_fault += usize::from(one.reboot_under_fault);
        for (at, row) in &one.table {
            for (did, n) in row {
                *(self.table.entry(*at).or_default())
                    .entry(did.clone())
                    .or_insert(0) += n;
            }
        }
        add_all(&mut self.findings, &one.findings);
        for id in one.findings.keys() {
            *self.finding_cases.entry(id).or_insert(0) += 1;
        }
        self.replays_refused += one.replays_refused;
        for (line, n) in &one.follow_ups {
            *self.follow_ups.entry(line.clone()).or_insert(0) += n;
        }
        add_all(&mut self.refused_z, &one.refused_z);
        self.settle.extend(&one.settle);
    }
}

/// The run's numbers (each test function is its own process under nextest).
static RUN: Mutex<Option<Stats>> = Mutex::new(None);

/// Print the run's numbers and R4's table; give what makes the run red at its end: a fault that
/// was used and changed nothing (the lane's own defect), a finding under an ordinary fault.
pub fn print_stats(title: &str, asked: u32, fuzz_cases: u32) -> Vec<String> {
    lane::terminal::print_p12();
    let guard = RUN.lock().unwrap();
    let empty = Stats::default();
    let s = guard.as_ref().unwrap_or(&empty);
    let mut red = Vec::new();
    eprintln!(
        "TRACE READ LANE {title}: {} cases ran to their end ({} bare; {asked} new ones asked for, \
         FUZZ_CASES = {fuzz_cases}); {} with a Reboot under a live read fault",
        s.cases, s.bare, s.cases_reboot_under_fault
    );
    let of = |m: &BTreeMap<FaultKind, usize>, k: FaultKind| m.get(&k).copied().unwrap_or(0);
    for k in KINDS {
        let (steps, used, distorted) = (of(&s.steps, k), of(&s.used, k), of(&s.distorted, k));
        let mut mark = "";
        if used != distorted {
            mark = "   <-- MISMATCH: a fault that changed nothing";
            red.push(format!(
                "MISMATCH {}: {used} questions answered under it, {distorted} read calls actually \
                 distorted",
                k.label()
            ));
        } else if distorted == 0 {
            mark = "   <-- ZERO: no question distorted";
        }
        eprintln!(
            "TRACE   fault {:<20} steps {steps:>4}, questions under it {used:>4}, actually \
             distorted {distorted:>4}; ended unmet {}, ended partly used {}{mark}",
            k.label(),
            of(&s.unmet, k),
            of(&s.partly, k),
        );
    }
    for caller in callers() {
        let rows: Vec<_> = s.table.iter().filter(|((c, _), _)| *c == caller).collect();
        if rows.is_empty() {
            eprintln!("TRACE   R4 {caller} | ZERO: never given a broken answer");
        }
        for ((_, kind), row) in rows {
            let cells: Vec<String> = row.iter().map(|(did, n)| format!("{n} x {did}")).collect();
            eprintln!(
                "TRACE   R4 {caller} | {} | {}",
                kind.label(),
                cells.join("; ")
            );
        }
    }
    for f in KNOWN_READ_FINDINGS {
        let n = s.findings.get(f.id).copied().unwrap_or(0);
        let cases = s.finding_cases.get(f.id).copied().unwrap_or(0);
        let class = if f.ordinary {
            "RED (ordinary)"
        } else {
            "finding"
        };
        eprintln!(
            "TRACE   {} {class}: {n} times in {cases} cases — {}",
            f.id, f.what
        );
        if f.ordinary && n > 0 {
            red.push(format!(
                "{} ({n} times in {cases} cases): {} — {}",
                f.id, f.what, f.place
            ));
        }
    }
    eprintln!(
        "TRACE   replays of a taken document refused after a finding: {}",
        s.replays_refused
    );
    for (line, n) in &s.follow_ups {
        eprintln!("TRACE   refused: {n} x {line}");
    }
    for (what, n) in &s.refused_z {
        eprintln!("TRACE   Z over a waiting document: {n} x {what}");
    }
    let max = s.settle.iter().copied().max().unwrap_or(0);
    let within = |hi: usize| s.settle.iter().filter(|r| **r <= hi).count();
    eprintln!(
        "TRACE   settle rounds: max {max}; <=2: {}, <=8: {}, <=30: {}, <=90: {}",
        within(2),
        within(8),
        within(30),
        within(90)
    );
    red
}

/// Every id once, every finding's fields filled in.
pub fn findings_are_well_formed() {
    let ids: BTreeSet<&str> = KNOWN_READ_FINDINGS.iter().map(|f| f.id).collect();
    assert_eq!(ids.len(), KNOWN_READ_FINDINGS.len(), "an id twice");
    for f in KNOWN_READ_FINDINGS {
        assert!(f.id.starts_with("READ-") && !f.what.is_empty() && !f.place.is_empty());
    }
}
