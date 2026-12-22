//! The link lane itself: its operations and generator, its witness, the six properties, the gaps.
//!
//! The ONLY trouble the lane generates is the link and restarts: no scripted refusal, no foreign
//! document, no operator action as a step, no `AdvanceClock` (the clock moves only inside rounds).
//! So every stopped register, every shift in manual reconciliation, every lost or doubled receipt
//! is a finding — except the gaps of [`KNOWN_GAPS`], each under its exact condition.
//!
//! **The operations** ([`Op`]), per register `r` of 1–3: a document (`Doc`: a sale, a return,
//! service cash in / out, a cash advance), `ShiftOpen`, `ZReport`, `Replay` (an earlier request of
//! the register sent again byte for byte); `LinkDown(Refused | Silent | HalfOpen)`, `LinkUp`,
//! `Blink(kind)` (the link up for ONE round — long enough for the resolver's pass to get an answer
//! about a resting hold — then down again), `DropAt{n, took}`, `Kill{n, took}`, `Reboot`;
//! `Ticks(n)`, n ∈ {1, 2, 3, 5, 10, 60, 120} rounds of the supervisor's loops
//! (`gateway::Lane::ticks`); and two the design does not name: `RefuseAt{n}` (the link breaks
//! at the n-th call with a connection that cannot be opened — the only way to a never-left send
//! while the gateway believes the tax service reachable) and `ReplayLast` (the register's latest
//! request again). Now and then a block of steps is one of §6's short sequences ([`block`]). A
//! case is 12–30 steps after a prefix that opens every register's
//! shift online and puts a large float in its drawer (the register keeps its cash across shifts,
//! so no cash floor can refuse); every case has at least one link fault; a case runs at most
//! [`MAX_CASE_ROUNDS`] rounds (the time limits are the next lane's).
//!
//! **The witness** ([`Witness`]) — what the lane knows from the ops and the answers, never from the
//! database: per register its shift (`Open` / `Closed` / `Unknown`, moved only by an answered
//! `ShiftOpen` / `ZReport`; a request with no answer makes it `Unknown` until a `Replay` of it is
//! answered), every request with its answer (`Done{the document as answered}` / `Refused{code}` /
//! `NoAnswer` — no answer: the process died, or the gateway answered "in flight", 202), the link's
//! state and the whole rounds since it last changed; and whether the register had something in
//! delivery when it changed (an offline receipt or an unanswered request since its last fresh
//! online receipt — an online `ACK` proves the register `ONLINE` with nothing waiting).
//!
//! **The properties** — each its own function with its own failure text:
//! - P1 [`Case::p1_ledger`]: `invariant_scan` clean after every step (a start included);
//! - P2 [`Case::p2_server_holds_what_was_issued`] after every step, [`Case::p2_final`] at the end;
//! - P3 [`Case::p3_answer_is_the_truth`] after every answer, and the final replay of every request;
//! - P4 [`Case::p4_sells_while_down`] on every document asked while the link is not up;
//! - P5 [`Case::p5_comes_back`]: the settle, at most [`B`] rounds, until every register WORKING;
//! - P6 [`Case::p6_no_critical_row`] after every step.
//!
//! The numbers are the planner's: [`K`] = 8 rounds, [`B`] = 90 rounds, G4's wait 8 rounds, G3's
//! count 3. P3's "issued" is production's one definition (`fiscal_documents::is_issued`); P2's is
//! the design's ("not ABORTED, CANCELLED, REJECTED"). An answer `202` (in flight) is the witness's
//! `NoAnswer`, as a death is.
//!
//! **The gaps** ([`KNOWN_GAPS`]) — G1–G4 the design's table, each under its exact condition; and
//! the lane's findings, each masked under the narrowest condition that holds where it was seen
//! (so the same defect elsewhere is still caught): FINDING-3 (the resolver's automatic acceptance
//! writes CRITICAL rows), FINDING-4 (the replay of an issued return / service cash-out / cash
//! advance is refused by the pre-inbox cash floor), FINDING-5 (G2's P5 part: a session END with no answer stops the register for a person),
//! FINDING-6 (an online document's hold whose three resends were lost stays stopped: «Передати ще
//! раз» is for drain holds only), FINDING-7 (an older shift's unconfirmed Z sends the open shift to
//! manual reconciliation). The masked findings are counted and printed at the end of each test with
//! the reach counters and the settle's distribution.
//!
//! **What this lane does not reach** — a green run says nothing about these (R1–R6: the points of
//! the interrupted drain's review round, each with its own test in `tests/drain_interrupted.rs`;
//! R3 — a half-open link must not cycle the drain to its Tier-2 stop — is within reach: `HalfOpen`
//! for 60 and 120 rounds):
//!
//! | what | why not reachable here | which lane covers it |
//! |---|---|---|
//! | R1: no interrupt over a hold the tax service answered about for a person | needs a foreign or unreadable latest check, or a definite refusal of the resend; the server holds only this gateway's documents, and a resend goes out only when its latest check is the predecessor, where no rule refuses it | foreign documents and scripted refusals |
//! | R2: the drain tick's interrupt waits for the register's write lease | a race; the lane runs one step at a time, never a sale beside a tick | concurrency |
//! | R4: the close's code reserve over a held BEGIN | needs 0–3 free codes; [`gateway::CODES`] = 300, a case has at most 30 steps | limits × link |
//! | R5: the oracle's arm for a hold under an interrupted drain, exact | a property of `invariant_scan`, not of the gateway: only a deliberately wrong ledger shows it, the lane reads the ledgers production writes | none: a directed test (B13) |
//! | R6: a crash in the middle of a sale issued during an interruption | an offline sale makes no wire call, and [`Op::Kill`] kills only at one | kill points (a death after any commit) |
//! | #608: a session finalized over an END never minted, or minted and not sent | needs a death between the last receipt's `ACK` and the END's send — commits with no wire call between them; killed AT the END's send, the register is stopped over the END (FINDING-5) and the drain does not run | kill points |
//! | an offline session closed in the ledger and open at the server, at the very end of a case | WORKING reads the ledger only; the server refuses the next online document, but only if the case still sends one | a rule for P5 / P2's end (the planner's) |
//! | the first passes of the return-online probe, the drain and the convergence at a start | production fires them at once too (`tokio::time::interval`: the first tick is immediate); the lane's start runs only the held loop's, and the others come with the next round, a minute of the clock later. Unseen: a defect of the first minute after a start — a request asked right after it that meets what those passes have just done (the register already `GOING_ONLINE`, its session `DRAINING`), a death at a wire call of one of them, a wrong result of the four first passes meeting each other | a start as production runs it (all the loops' first passes), with concurrency |

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::Mutex;

use proptest::prelude::*;
use sqlx::SqlitePool;

use super::gateway::{self, Answer, Lane};
use super::link::{CallKind, Fate, LinkState};
use super::read_fault::FaultKind;
use super::reads::Reads;

/// P4's bound: whole rounds after the link last changed by which a register that had something in
/// delivery must sell again (the planner's: the held probe's longest back-off, 5 min, plus a drain
/// tick, plus slack).
pub const K: usize = 8;

/// P5's bound: rounds after the final `LinkUp` within which every register must be WORKING.
pub const B: usize = 90;

/// G4's wait: rounds of `Up` in the settle before the lane gives the operator's ruling.
pub const G4_WAIT: usize = 8;

/// G3's count: the resolver's wire attempts on one held document.
pub const G3_ATTEMPTS: usize = 3;

/// The most rounds one case runs before the settle (2 × 60 + … ≤ 10 h: no time limit is reached).
pub const MAX_CASE_ROUNDS: usize = 600;

/// The float the prefix puts in every drawer (kopecks).
const FLOAT_KOP: u64 = 4_000_000;

// ─── the operations ───────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Down {
    Refused,
    Silent,
    HalfOpen,
}

impl Down {
    fn state(self) -> LinkState {
        match self {
            Down::Refused => LinkState::Refused,
            Down::Silent => LinkState::Silent,
            Down::HalfOpen => LinkState::HalfOpen,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Sale,
    Return,
    ServiceIn,
    ServiceOut,
    CashAdvance,
}

impl Kind {
    fn command(self) -> &'static str {
        match self {
            Kind::Sale => "SELL",
            Kind::Return => "RETURN",
            Kind::ServiceIn => "SERVICE_IN",
            Kind::ServiceOut => "SERVICE_OUT",
            Kind::CashAdvance => "CASH_ADVANCE_EPZ",
        }
    }

    fn payload(self) -> &'static str {
        match self {
            Kind::Sale => gateway::CASH_SALE,
            Kind::Return => gateway::CASH_RETURN,
            Kind::ServiceIn => gateway::SERVICE_IN,
            Kind::ServiceOut => gateway::SERVICE_OUT,
            Kind::CashAdvance => gateway::CASH_ADVANCE,
        }
    }
}

/// One step of a case (see the module docs).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Op {
    Doc {
        reg: usize,
        kind: Kind,
    },
    ShiftOpen {
        reg: usize,
    },
    ZReport {
        reg: usize,
    },
    Replay {
        reg: usize,
        i: usize,
    },
    LinkDown(Down),
    LinkUp,
    Blink(Down),
    DropAt {
        n: usize,
        took: bool,
    },
    /// The lane's extension of the design's link table: the link is `Up` until the `n`-th wire
    /// call from now, which cannot open its connection (never left); `Refused` from then on. Under
    /// the table alone no send can ever be never-left while the gateway thinks the tax service
    /// reachable (`Refused` makes the reachability check say no first), so two of §6's items — a
    /// never-left drain send, a never-left online sale re-issued offline — would be unreachable.
    RefuseAt {
        n: usize,
    },
    Kill {
        n: usize,
        took: bool,
    },
    Reboot,
    Ticks(usize),
    /// The register's latest request sent again (a `Replay` of the last one).
    ReplayLast {
        reg: usize,
    },
    /// The "read answers" lane's step (`reads`; never generated by this lane): the tax service's
    /// answers to the register's next `calls` questions are broken (see `read_fault`).
    ReadFault {
        reg: usize,
        kind: FaultKind,
        calls: usize,
    },
}

impl Op {
    pub fn is_link_fault(&self) -> bool {
        matches!(
            self,
            Op::LinkDown(_) | Op::Blink(_) | Op::DropAt { .. } | Op::RefuseAt { .. }
        )
    }
}

pub fn down() -> impl Strategy<Value = Down> {
    prop_oneof![
        Just(Down::Refused),
        Just(Down::Silent),
        Just(Down::HalfOpen)
    ]
}

pub fn kind() -> impl Strategy<Value = Kind> {
    prop_oneof![
        6 => Just(Kind::Sale),
        1 => Just(Kind::Return),
        1 => Just(Kind::ServiceIn),
        1 => Just(Kind::ServiceOut),
        1 => Just(Kind::CashAdvance),
    ]
}

fn round_counts() -> impl Strategy<Value = usize> {
    prop_oneof![
        4 => Just(1usize),
        3 => Just(2usize),
        3 => Just(3usize),
        3 => Just(5usize),
        3 => Just(10usize),
        1 => Just(60usize),
        1 => Just(120usize),
    ]
}

/// One step for a gateway of `regs` registers. About half are documents.
pub fn op(regs: usize) -> BoxedStrategy<Op> {
    prop_oneof![
        44 => (0..regs, kind()).prop_map(|(reg, kind)| Op::Doc { reg, kind }),
        3 => (0..regs).prop_map(|reg| Op::ShiftOpen { reg }),
        3 => (0..regs).prop_map(|reg| Op::ZReport { reg }),
        5 => (0..regs, 0..64usize).prop_map(|(reg, i)| Op::Replay { reg, i }),
        7 => down().prop_map(Op::LinkDown),
        5 => Just(Op::LinkUp),
        3 => down().prop_map(Op::Blink),
        6 => (1..=6usize, any::<bool>()).prop_map(|(n, took)| Op::DropAt { n, took }),
        2 => (1..=6usize).prop_map(|n| Op::RefuseAt { n }),
        5 => (1..=6usize, any::<bool>()).prop_map(|(n, took)| Op::Kill { n, took }),
        2 => Just(Op::Reboot),
        17 => round_counts().prop_map(Op::Ticks),
    ]
    .boxed()
}

/// A block of steps: one step, or now and then one of the short sequences the design's §6 needs
/// and a flat stream of single steps meets too rarely — a one-document outage with the drop late
/// in the drain (its END), a kill on a shift open, the resolver's resends lost three times over,
/// a send that never leaves in the middle of a drain, a never-left online sale and its replay, a
/// kill on a Z, a backlog under a half-open link for an hour.
pub fn block(regs: usize) -> BoxedStrategy<Vec<Op>> {
    prop_oneof![
        44 => op(regs).prop_map(|op| vec![op]),
        1 => (0..regs, 4..=6usize, any::<bool>()).prop_map(|(reg, n, took)| vec![
            Op::LinkDown(Down::Refused),
            Op::Doc { reg, kind: Kind::Sale },
            Op::DropAt { n, took },
            Op::Ticks(2),
        ]),
        1 => (0..regs, 1..=3usize, any::<bool>()).prop_map(|(reg, n, took)| vec![
            Op::ZReport { reg },
            Op::Kill { n, took },
            Op::ShiftOpen { reg },
        ]),
        1 => any::<bool>().prop_map(|took| vec![
            Op::DropAt { n: 2, took },
            Op::Ticks(4),
            Op::DropAt { n: 2, took },
            Op::Ticks(4),
            Op::DropAt { n: 2, took },
            Op::Ticks(4),
        ]),
        1 => (0..regs, 2..=5usize).prop_map(|(reg, n)| vec![
            Op::LinkDown(Down::Silent),
            Op::Doc { reg, kind: Kind::Sale },
            Op::Doc { reg, kind: Kind::Sale },
            Op::RefuseAt { n },
            Op::Ticks(2),
        ]),
        1 => (0..regs).prop_map(|reg| vec![
            Op::RefuseAt { n: 1 },
            Op::Doc { reg, kind: Kind::Sale },
            Op::ReplayLast { reg },
        ]),
        1 => (0..regs, 1..=3usize, any::<bool>()).prop_map(|(reg, n, took)| vec![
            Op::Kill { n, took },
            Op::ZReport { reg },
            Op::ShiftOpen { reg },
        ]),
        1 => (0..regs).prop_map(|reg| vec![
            Op::LinkDown(Down::Refused),
            Op::Doc { reg, kind: Kind::Sale },
            Op::Doc { reg, kind: Kind::Sale },
            Op::LinkDown(Down::HalfOpen),
            Op::Ticks(60),
        ]),
    ]
    .boxed()
}

/// A case: 12–30 steps, at least one link fault, at most [`MAX_CASE_ROUNDS`] rounds.
pub fn case(regs: usize) -> impl Strategy<Value = Vec<Op>> {
    proptest::collection::vec(block(regs), 12..=24).prop_map(|blocks| {
        let mut ops: Vec<Op> = blocks.into_iter().flatten().collect();
        ops.truncate(30);
        if !ops.iter().any(Op::is_link_fault) {
            let at = ops.len() / 3;
            ops[at] = Op::LinkDown(Down::Silent);
        }
        let mut total = 0usize;
        for op in ops.iter_mut() {
            if let Op::Ticks(n) = op {
                if total + *n > MAX_CASE_ROUNDS {
                    *n = 1;
                }
                total += *n;
            }
        }
        ops
    })
}

// ─── the gaps ─────────────────────────────────────────────────────────────────────

/// One entry of the lane's gaps: a known shape production does not (yet) meet, with its
/// decision, its exact condition (as [`Gaps`] computes it) and what the lane does instead.
pub struct Gap {
    pub id: &'static str,
    pub decision: &'static str,
    pub condition: &'static str,
    pub admitted: &'static str,
    pub still_demanded: &'static str,
}

/// The gaps of the planner's design §5 (G rows) and the lane's findings (FINDING rows).
pub const KNOWN_GAPS: &[Gap] = &[
    Gap {
        id: "G1",
        decision: "the operator's ruling of 2026-12-14: re-issue after a lost answer on an online \
                   document is built after the pilot",
        condition: "the register holds an unresolved reservation of an ONLINE-origin document \
                    (not a shift open, a Z or a session END) whose send got no answer",
        admitted: "P4: the refusal NODE_STOP_MODE while it rests and the link is not Up (and the \
                   unanswered request itself)",
        still_demanded: "P5 whole; P6",
    },
    Gap {
        id: "G2",
        decision: "no design yet (PRRO_GATE-e69, the END-held case)",
        condition: "the live offline session's END document exists and is not delivered",
        admitted: "P4: a refusal while so; P6",
        still_demanded: "P5 whole",
    },
    Gap {
        id: "G3",
        decision: "the resolver's cap (HELD_RESEND_MAX_WIRE_ATTEMPTS)",
        condition: "the held document's sends the link delivered or lost number 3 or more",
        admitted:
            "P5: the lane presses «Передати ще раз» once per round until WORKING, link Up; P6",
        still_demanded: "P5's bound; P2",
    },
    Gap {
        id: "G4",
        decision: "online shift documents are a person's (AUTO_RESOLVABLE_DOC_TYPES)",
        condition: "an ONLINE shift open or Z whose send got no answer rests (the register's \
                    unresolved reservation is of it)",
        admitted: "P4: a refusal while it rests; P5: after 8 rounds of Up the lane gives the \
                   truthful ruling (took → accepted with the server's id; not → not accepted); P6",
        still_demanded: "WORKING after the truthful ruling, the shift as the truth implies",
    },
    Gap {
        id: "FINDING-3",
        decision: "none — the held resolver's automatic acceptance writes CRITICAL rows \
                   (held_resolution::accept_with_tax_service_id: HELD_AUTO_RESOLVED and the \
                   orchestrator's OPERATOR_COMPLETION, actor system:held-resolver)",
        condition: "a Critical row of event HELD_AUTO_RESOLVED, or OPERATOR_COMPLETION by the \
                    actor system:held-resolver",
        admitted: "P6 for those rows only",
        still_demanded: "everything else",
    },
    Gap {
        id: "FINDING-5",
        decision: "G2's P5 part (G2 still demands P5): a session END whose send got no answer \
                   holds the register in STOP_MODE for a person — the held resolver leaves the \
                   END to the operator (services/reconciliation/held_resolution.rs, scope: \
                   \"not the session's END, an online issuance whose type stays the \
                   operator's\"); PRRO_GATE-e69, the END-held case, has no design yet",
        condition: "at the end of the settle the register is STOP_MODE over an unresolved \
                    reservation of its OFFLINE_SESSION_END document",
        admitted: "P5 for that register (the settle stops: nothing in production resolves it; \
                   seen with its shift in manual reconciliation too); P2's end only for a \
                   document at the server of a request with no answer, whose final replay the \
                   stopped register answers \"in flight\"",
        still_demanded: "P1, P3, P6, the rest of P2; P5 for every other register",
    },
    Gap {
        id: "FINDING-6",
        decision: "none — a defect: an ONLINE document's hold whose resolver resends are spent \
                   (3, their answers lost) and that the tax service does not hold stays stopped \
                   for a person; the resolver then only asks lastChk, and G3's action «Передати \
                   ще раз» refuses it (DELIVERY_RETRY_NOT_A_DRAIN_HOLD: it is for an offline \
                   drain hold only — services/reconciliation/delivery_retry.rs), though \
                   held_resolution.rs's docs name it as the way on after the cap",
        condition: "at the end of the settle the register is STOP_MODE over an unresolved \
                    reservation of an ONLINE-origin sale / return / service cash / cash advance \
                    whose sends the link delivered or lost number 3 or more, and the tax \
                    service does not hold it",
        admitted: "P5 for that register (the settle stops after G4's wait: nothing in \
                   production resolves it)",
        still_demanded: "P1, P2, P3, P6; P5 for every other register",
    },
    Gap {
        id: "FINDING-4",
        decision: "none — a defect: the replay of a RETURN / SERVICE_OUT / cash advance that WAS \
                   issued is refused by the pre-inbox cash floor (runtime/ingress/convert.rs, \
                   the INV-21 guards, ConvertError::CashInsufficient) when the drawer has moved \
                   since (seen: no shift open any more), instead of being answered from the \
                   ledger with the document it made",
        condition:
            "a replay of a request of command RETURN / SERVICE_OUT / CASH_ADVANCE_EPZ whose \
                    own document is issued (answered done, or not answered and issued since), \
                    answered CASH_INSUFFICIENT or CASH_INSUFFICIENT_IN_LEASE",
        admitted: "P3 for that replay only (the witness keeps what it had)",
        still_demanded: "everything else; P2's end holds the document at the server once",
    },
    // Hides the open shift sent to manual reconciliation over an older shift's Z; removed by the
    // fix (the reproduction: `a_flapping_link_over_an_old_z_leaves_the_open_shift_alone`).
    Gap {
        id: "FINDING-7",
        decision: "none — a defect: an older shift's Z in KVT1, its second lastChk dropped in \
                   five rounds, and online_convergence::handle_superseded_shift_hold sends the \
                   register's CURRENT shift to manual reconciliation",
        condition: "the two Critical rows of that escalation (CONVERGE_SUPERSEDED_SHIFT_BOUND_CAS \
                    / _ESCALATE_MANUAL) when the document they name is not of the register's \
                    current shift; the register's current shift in manual reconciliation by such \
                    a row",
        admitted: "P6 for those rows; P4: a refusal while so; P5 for that register, P2's end only \
                   for a document at the server of a request with no answer (the stopped register \
                   answers it \"in flight\")",
        still_demanded: "P1, P3, the rest of P2; everything for every other register",
    },
];

/// The Critical rows of FINDING-7's one escalation.
const SUPERSEDED_BOUND_ROWS: [&str; 2] = [
    "CONVERGE_SUPERSEDED_SHIFT_BOUND_CAS",
    "CONVERGE_SUPERSEDED_SHIFT_BOUND_ESCALATE_MANUAL",
];

/// FINDING-4's exact condition: a replay of a request that was answered done, its command one the
/// pre-inbox cash floor guards, answered by that floor's refusal.
pub fn replay_refused_by_cash_floor(command: &str, answer: &Ans) -> bool {
    matches!(command, "RETURN" | "SERVICE_OUT" | "CASH_ADVANCE_EPZ")
        && matches!(answer, Ans::Refused(code) if code == "CASH_INSUFFICIENT" || code == "CASH_INSUFFICIENT_IN_LEASE")
}

/// FINDING-3's exact condition on one Critical row (`event`, `actor`).
fn critical_row_finding(event: &str, actor: Option<&str>) -> Option<&'static str> {
    match (event, actor) {
        ("HELD_AUTO_RESOLVED", _) => Some("FINDING-3"),
        ("OPERATOR_COMPLETION", Some("system:held-resolver")) => Some("FINDING-3"),
        _ => None,
    }
}

/// The register's unresolved reservation and its document.
#[derive(Debug, Clone)]
pub struct Hold {
    pub reservation_hex: String,
    pub document_id: String,
    pub doc_type: String,
    pub online: bool,
    pub hash: Option<Vec<u8>>,
}

/// Which gaps are open for one register now (from the ledger and the link).
#[derive(Debug, Clone, Default)]
pub struct Gaps {
    pub g1: bool,
    pub g2: bool,
    pub g3: bool,
    pub g4: bool,
    pub hold: Option<Hold>,
}

impl Gaps {
    fn any(&self) -> bool {
        self.g1 || self.g2 || self.g3 || self.g4
    }

    /// A gap under which a Critical row is admitted (P6): G2, G3, G4 (G1 still demands P6).
    fn admits_critical(&self) -> bool {
        self.g2 || self.g3 || self.g4
    }

    fn drain_hold(&self) -> bool {
        self.hold.as_ref().is_some_and(|h| !h.online)
    }
}

/// One `audit_log` row: `(audit_id, event_type, severity, payload, actor)`.
type AuditRow = (i64, String, String, String, Option<String>);

fn is_shift_doc(doc_type: &str) -> bool {
    matches!(doc_type, "SHIFT_OPEN" | "Z_REPORT" | "SHIFT_CLOSE")
}

async fn active_hold(pool: &SqlitePool, fn_id: &str) -> Option<Hold> {
    #[allow(clippy::type_complexity)]
    let row: Option<(String, String, String, bool, Option<Vec<u8>>)> = sqlx::query_as(
        "SELECT lower(hex(r.reservation_id)), lower(hex(fd.document_id)), fd.doc_type, \
                fd.offline_fiscal_no IS NULL, fd.unsigned_xml_sha256 \
         FROM node_state ns \
         JOIN delivery_reservation r ON r.reservation_id = ns.active_delivery_reservation_id \
         JOIN fiscal_documents fd ON fd.document_id = r.document_id \
         WHERE ns.fiscal_number = ?",
    )
    .bind(fn_id)
    .fetch_optional(pool)
    .await
    .unwrap();
    row.map(
        |(reservation_hex, document_id, doc_type, online, hash)| Hold {
            reservation_hex,
            document_id,
            doc_type,
            online,
            hash,
        },
    )
}

async fn live_sessions(pool: &SqlitePool, fn_id: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM offline_sessions WHERE fiscal_number = ? \
           AND state IN ('OPENING', 'OPEN', 'DRAINING')",
    )
    .bind(fn_id)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// The register's offline receipts not yet delivered.
async fn backlog(pool: &SqlitePool, fn_id: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM fiscal_documents WHERE fiscal_number = ? \
           AND state = 'OFFLINE_LOCAL_ACK'",
    )
    .bind(fn_id)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// The documents of the request with key `idem` (the re-issue of a send that never left
/// included): `(document id, state, issued)` — `issued` by production's one definition of
/// issuance, `fiscal_documents::is_issued` (an online document: its server number stamped; an
/// offline one: at `OFFLINE_LOCAL_ACK` or beyond). P3 reads it: a document the operator ruled not
/// accepted rests `REQUIRES_MANUAL_RECONCILIATION` with no number, and is not issued.
pub async fn documents_of(
    pool: &SqlitePool,
    fn_id: &str,
    idem: &str,
) -> Vec<(String, String, bool)> {
    let rows: Vec<(String, String, Option<i64>, Option<String>)> = sqlx::query_as(
        "SELECT lower(hex(fd.document_id)), fd.state, fd.offline_fiscal_no, fd.server_fiscal_no \
         FROM fiscal_documents fd \
         JOIN ingress_inbox i ON i.request_id = fd.request_id \
         WHERE fd.fiscal_number = ?1 AND (i.idempotency_key = ?2 OR i.idempotency_key IN ( \
               SELECT 'offline-reissue-' || lower(hex(i2.request_id)) FROM ingress_inbox i2 \
               WHERE i2.idempotency_key = ?2))",
    )
    .bind(fn_id)
    .bind(idem)
    .fetch_all(pool)
    .await
    .unwrap();
    rows.into_iter()
        .map(|(id, state, offline, sfn)| {
            let issued = prro::db::repositories::fiscal_documents::is_issued(
                &state,
                offline,
                sfn.as_deref(),
            );
            (id, state, issued)
        })
        .collect()
}

fn not_issued(state: &str) -> bool {
    matches!(state, "ABORTED" | "CANCELLED" | "REJECTED")
}

// ─── the witness ──────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shift {
    Open,
    Closed,
    Unknown,
}

/// What a request was answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ans {
    Done { doc: String, offline: bool },
    Refused(String),
    NoAnswer,
}

#[derive(Debug, Clone)]
pub struct Req {
    pub reg: usize,
    pub idem: String,
    pub body: String,
    pub command: &'static str,
    pub ans: Ans,
    /// Its send never left and it was re-issued offline.
    pub reissued: bool,
}

#[derive(Debug, Clone)]
pub struct RegW {
    pub shift: Shift,
    /// The shift before a request of it went unanswered (what a refused replay leaves).
    in_delivery: bool,
    in_delivery_at_change: bool,
    /// The reservation the resolver got an answer about (the held pass's `lastChk` served).
    answered_hold: Option<String>,
    halfopen_rounds: usize,
    halfopen_backlog: bool,
}

/// The lane's witness (see the module docs).
pub struct Witness {
    pub regs: Vec<RegW>,
    pub reqs: Vec<Req>,
    pub rounds_since_change: usize,
}

// ─── the lane's statistics, printed at the end of a test ─────────────────────────

#[derive(Default)]
struct Stats {
    cases: usize,
    reach: BTreeMap<&'static str, usize>,
    settle: Vec<usize>,
    provisional: BTreeMap<String, usize>,
    findings: BTreeMap<&'static str, usize>,
}

static STATS: Mutex<Option<Stats>> = Mutex::new(None);

/// Every reach counter the design's §6 asks for: a zero after a run of at least 256 new cases is a
/// generator defect and fails it; on a smaller sample it is marked in the summary.
pub const REACH: &[&str] = &[
    "drop: a drained document at position 1",
    "drop: a drained document at position >= 2",
    "drop: the session's END",
    "a drain send that never left",
    "interrupt: lastchk_unreachable",
    "interrupt: held_lastchk_unreachable",
    "restore_stop",
    "a sale issued while a drain hold rests",
    "the resolver's resend of a drain hold accepted",
    "the resolver found the held document at the server",
    "a kill inside a drain tick",
    "a kill inside a held-probe tick",
    "a kill on a ShiftOpen",
    "a kill on a ZReport",
    "a boot with the link down",
    "the link answered the resolver about a hold, then dropped",
    "HalfOpen for >= 60 rounds over a backlog",
    "an automatic offline entry",
    "a never-left online sale re-issued offline",
    "... and its Replay",
    "G1 entered",
    "G2 entered",
    "G3 entered",
    "G4 entered",
];

/// Print the lane's statistics (how many cases ran to their end, the reach counters, the settle's
/// rounds, the provisional list). `asked` — the new cases the harness asked for out of
/// `fuzz_cases`; the committed regression seeds run besides them. Gives the reach counters at zero,
/// each marked in its line; whether they fail the run is the harness's (`reach_is_demanded`).
pub fn print_stats(title: &str, asked: u32, fuzz_cases: u32) -> Vec<&'static str> {
    let guard = STATS.lock().unwrap();
    let ran = guard.as_ref().map_or(0, |s| s.cases);
    eprintln!(
        "TRACE LINK LANE {title}: {ran} cases ran ({asked} new ones asked for, FUZZ_CASES = \
         {fuzz_cases}; the rest: the regression seeds)"
    );
    let Some(s) = guard.as_ref() else {
        return REACH.to_vec();
    };
    let mut not_reached = Vec::new();
    for name in REACH {
        let n = s.reach.get(name).copied().unwrap_or(0);
        let mark = if n == 0 {
            not_reached.push(*name);
            "   <-- ZERO: not reached in this run"
        } else {
            ""
        };
        eprintln!("TRACE   reach {n:>5}  {name}{mark}");
    }
    let max = s.settle.iter().copied().max().unwrap_or(0);
    let bucket = |lo: usize, hi: usize| s.settle.iter().filter(|r| **r > lo && **r <= hi).count();
    eprintln!(
        "TRACE   settle rounds: max {max}; <=2: {}, <=8: {}, <=30: {}, <=90: {}",
        s.settle.iter().filter(|r| **r <= 2).count(),
        bucket(2, 8),
        bucket(8, 30),
        bucket(30, 90),
    );
    for (what, n) in &s.provisional {
        eprintln!("TRACE   PROVISIONAL {n:>5}  {what}");
    }
    for (what, n) in &s.findings {
        eprintln!("TRACE   masked {n:>5}  {what}");
    }
    not_reached
}

// ─── a case ───────────────────────────────────────────────────────────────────────

/// The fuzzer's knob `FUZZ_CASES` (PR 256, nightly 4096), default 256.
pub fn fuzz_cases() -> u32 {
    std::env::var("FUZZ_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(256)
}

/// How many NEW cases each generated harness over this gateway runs (the link lane's two, the
/// "read answers" lane's two) — decided here only. A case costs seconds, not milliseconds (a whole
/// gateway, hundreds of rounds), so on a PR it is a quarter of `FUZZ_CASES`, never below 32 (the
/// default 256 → 64); the nightly value (`FUZZ_CASES` ≥ 1024) runs in full. The committed
/// regression seeds run besides.
pub fn link_cases(fuzz_cases: u32) -> u32 {
    if fuzz_cases >= 1024 {
        fuzz_cases
    } else {
        (fuzz_cases / 4).max(32)
    }
}

/// Run one case on a fresh gateway of `regs` registers.
pub fn run_case(regs: usize, ops: &[Op]) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let mut case = Case::new(regs, ops, None).await;
        case.run().await;
    });
}

pub struct Case {
    pub lane: Lane,
    pub w: Witness,
    pub ops: Vec<Op>,
    step: usize,
    seq: usize,
    trace: Vec<String>,
    reach: BTreeSet<&'static str>,
    provisional: Vec<String>,
    findings: BTreeSet<&'static str>,
    pub audit_mark: i64,
    pub settle_rounds: usize,
    /// Registers a FINDING row masks P5 / P2's end for.
    masked_regs: HashSet<usize>,
    /// Registers FINDING-5 left stopped over their END.
    stopped_regs: HashSet<usize>,
    /// The "read answers" lane's part of the case (`None`: this lane's own case).
    pub reads: Option<Reads>,
}

impl Case {
    /// `reads`: the "read answers" lane's part, if the case is that lane's.
    pub async fn new(regs: usize, ops: &[Op], reads: Option<Reads>) -> Case {
        let lane = Lane::new(regs).await;
        let bare = reads.as_ref().is_some_and(|r| r.bare);
        if reads.is_some() {
            lane.link.speak_as_production();
        }
        let n = lane.registers.len();
        let mut case = Case {
            lane,
            w: Witness {
                regs: vec![
                    RegW {
                        shift: Shift::Closed,
                        in_delivery: false,
                        in_delivery_at_change: false,
                        answered_hold: None,
                        halfopen_rounds: 0,
                        halfopen_backlog: false,
                    };
                    n
                ],
                reqs: Vec::new(),
                rounds_since_change: 0,
            },
            ops: ops.to_vec(),
            step: 0,
            seq: 0,
            trace: Vec::new(),
            reach: BTreeSet::new(),
            provisional: Vec::new(),
            findings: BTreeSet::new(),
            audit_mark: 0,
            settle_rounds: 0,
            masked_regs: HashSet::new(),
            stopped_regs: HashSet::new(),
            reads,
        };
        // The prefix: every shift open online, a float in every drawer (a "read answers" case may
        // go without it: the server then holds no document of the register).
        for reg in 0..if bare { 0 } else { n } {
            let open = case.request(reg, "SHIFT_OPEN", gateway::NO_GOODS).await;
            assert!(
                matches!(open, Ans::Done { .. }),
                "LANE BUG: the prefix's shift open of register {reg}: {open:?}"
            );
            let float = format!(
                r#"{{"direction":"SALE","goods":[],"payments":[],"totals":{{"sale_kopecks":{FLOAT_KOP},"return_kopecks":0}}}}"#
            );
            let got = case.request(reg, "SERVICE_IN", &float).await;
            assert!(
                matches!(got, Ans::Done { .. }),
                "LANE BUG: the prefix's float of register {reg}: {got:?}"
            );
        }
        case.audit_mark = case.audit_max().await;
        case
    }

    /// A property failed: its name and what was seen, the step, the case op by op and the trace
    /// (every line marked `TRACE` so a filtered log keeps it).
    pub fn fail(&self, property: &str, what: String) -> ! {
        let from = self.trace.len().saturating_sub(40);
        let ops: Vec<String> = self
            .ops
            .iter()
            .enumerate()
            .map(|(i, op)| format!("TRACE   op {i:>2}: {op:?}"))
            .collect();
        panic!(
            "\nTRACE {property} — {what}\nTRACE at step {} of {}: {:?}\nTRACE the case:\n{}\nTRACE \
             the trace (last 40):\nTRACE   {}",
            self.step,
            self.ops.len(),
            self.ops.get(self.step),
            ops.join("\n"),
            self.trace[from..].join("\nTRACE   "),
        );
    }

    pub fn note(&mut self, line: String) {
        self.trace.push(format!("[{}] {line}", self.step));
    }

    async fn audit_max(&self) -> i64 {
        sqlx::query_scalar("SELECT COALESCE(MAX(audit_id), 0) FROM audit_log")
            .fetch_one(self.lane.db())
            .await
            .unwrap()
    }

    /// Which gaps are open for register `reg` now.
    async fn gaps(&self, reg: usize) -> Gaps {
        let pool = self.lane.db();
        let fn_id = self.lane.registers[reg].fn_id.as_str();
        let hold = active_hold(pool, fn_id).await;
        let mut g = Gaps {
            hold: hold.clone(),
            ..Gaps::default()
        };
        if let Some(h) = &hold {
            if h.online && h.doc_type != "OFFLINE_SESSION_END" {
                if is_shift_doc(&h.doc_type) {
                    g.g4 = true;
                } else {
                    g.g1 = true;
                }
            }
            if let Some(hash) = h.hash.as_deref().and_then(|v| <[u8; 32]>::try_from(v).ok()) {
                g.g3 = self.lane.link.attempts(&hash).delivered_or_lost >= G3_ATTEMPTS;
            }
        }
        let undelivered_end: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM fiscal_documents WHERE fiscal_number = ? \
               AND doc_type = 'OFFLINE_SESSION_END' \
               AND state NOT IN ('ACK', 'ABORTED', 'CANCELLED', 'REJECTED')",
        )
        .bind(fn_id)
        .fetch_one(pool)
        .await
        .unwrap();
        g.g2 = undelivered_end > 0 && live_sessions(pool, fn_id).await > 0;
        g
    }

    async fn all_gaps(&self) -> Vec<Gaps> {
        let mut out = Vec::new();
        for reg in 0..self.lane.registers.len() {
            out.push(self.gaps(reg).await);
        }
        out
    }

    /// Send one fresh request; record it and its answer in the witness.
    async fn request(&mut self, reg: usize, command: &'static str, payload: &str) -> Ans {
        self.seq += 1;
        let idem = format!("r{reg}-{}", self.seq);
        let body = self.lane.body(reg, command, &idem, payload);
        let ans = self.send(reg, command, &body).await;
        self.w.reqs.push(Req {
            reg,
            idem,
            body,
            command,
            ans: ans.clone(),
            reissued: false,
        });
        let ans = self.reads_after_fresh_answer(ans).await;
        self.witness_after_answer(reg, command, &ans, true);
        ans
    }

    /// Send `body` and classify the answer (a refusal by a cash floor or a payment guard is the
    /// lane's own bug).
    async fn send(&mut self, reg: usize, command: &'static str, body: &str) -> Ans {
        let phase: &'static str = match command {
            "SHIFT_OPEN" => "pos:SHIFT_OPEN",
            "Z_REPORT" => "pos:Z_REPORT",
            _ => "pos:doc",
        };
        self.lane.link.set_phase(phase);
        let answer = self.lane.submit(reg, body).await;
        self.lane.link.set_phase("idle");
        let ans = classify(answer.as_ref());
        self.reads_judge(Some((reg, answer.as_ref()))).await;
        if let Some(a) = &answer {
            // The cash floor reads the OPEN shift's drawer: with no shift open (as the witness
            // knows it) it reads 0, and its refusal is the closed shift's, not the lane's bug.
            let cash_floor = matches!(
                a.code.as_str(),
                "CASH_INSUFFICIENT" | "CASH_INSUFFICIENT_IN_LEASE"
            );
            // Only to tell the lane's bug from a shift that is not open in fact (the witness may
            // believe it open while production put it in manual reconciliation): the ledger.
            let shift_state: String =
                sqlx::query_scalar("SELECT shift_state FROM node_state WHERE fiscal_number = ?")
                    .bind(&self.lane.registers[reg].fn_id)
                    .fetch_one(self.lane.db())
                    .await
                    .unwrap();
            let shift_open = self.w.regs[reg].shift == Shift::Open
                && matches!(
                    shift_state.as_str(),
                    "OPENED" | "OPENED_LOCAL_PENDING_DRAIN"
                );
            if cash_floor && !shift_open {
                self.note(format!(
                    "the cash floor refused r{reg} {command} with the shift {shift_state}"
                ));
            }
            if lane_bug_code(&a.code) && (shift_open || !cash_floor) {
                panic!(
                    "\nTRACE LANE BUG: a cash floor or a payment guard refused {command}: {a:?}\n\
                     TRACE the trace:\nTRACE   {}",
                    self.trace[self.trace.len().saturating_sub(30)..].join("\nTRACE   ")
                );
            }
        }
        self.note(format!(
            "r{reg} {command} -> {}",
            match &answer {
                Some(a) => format!("{} {} {}", a.status, a.code, a.message),
                None => "the process died".into(),
            }
        ));
        ans
    }

    fn witness_after_answer(&mut self, reg: usize, command: &str, ans: &Ans, fresh: bool) {
        let r = &mut self.w.regs[reg];
        match ans {
            Ans::Done { offline, .. } => {
                match command {
                    "SHIFT_OPEN" => r.shift = Shift::Open,
                    "Z_REPORT" => r.shift = Shift::Closed,
                    _ => {}
                }
                if *offline {
                    r.in_delivery = true;
                } else if fresh {
                    r.in_delivery = false;
                }
            }
            Ans::Refused(_) => {}
            Ans::NoAnswer => {
                r.in_delivery = true;
                if matches!(command, "SHIFT_OPEN" | "Z_REPORT") {
                    r.shift = Shift::Unknown;
                }
            }
        }
    }

    // ── the run ──────────────────────────────────────────────────────────────────

    pub async fn run(&mut self) {
        let ops = self.ops.clone();
        for (i, op) in ops.iter().enumerate() {
            self.step = i;
            let before = (self.lane.link.state(), self.lane.link.drops());
            let gaps_before = self.all_gaps().await;
            self.note(format!("{op:?} (link {:?})", before.0));
            self.exec(op, &gaps_before).await;
            if !matches!(op, Op::Kill { .. }) {
                self.lane.link.disarm_kill();
            }
            let after = (self.lane.link.state(), self.lane.link.drops());
            if before != after {
                self.link_changed(before.0, &gaps_before).await;
            }
            self.after_step(&gaps_before).await;
        }
        self.step = ops.len();
        self.p5_comes_back().await;
        self.final_replays().await;
        self.p2_final().await;
        self.record_stats();
        self.reads_record().await;
    }

    async fn exec(&mut self, op: &Op, gaps_before: &[Gaps]) {
        match op {
            Op::Doc { reg, kind } => {
                let reg = *reg;
                let asked_with = self.lane.link.state();
                let down = asked_with != LinkState::Up;
                let shift = self.w.regs[reg].shift;
                let reissued_before = self.count_audit("SEND_NEVER_LEFT_REISSUED").await;
                let ans = self.request(reg, kind.command(), kind.payload()).await;
                if self.count_audit("SEND_NEVER_LEFT_REISSUED").await > reissued_before {
                    self.reach
                        .insert("a never-left online sale re-issued offline");
                    if let Some(last) = self.w.reqs.last_mut() {
                        last.reissued = true;
                    }
                }
                if *kind == Kind::Sale
                    && matches!(ans, Ans::Done { .. })
                    && gaps_before[reg].drain_hold()
                {
                    self.reach.insert("a sale issued while a drain hold rests");
                }
                let idx = self.w.reqs.len() - 1;
                self.p3_answer_is_the_truth(idx, None).await;
                if down && shift == Shift::Open {
                    self.p4_sells_while_down(reg, &ans, &gaps_before[reg], asked_with)
                        .await;
                }
            }
            Op::ShiftOpen { reg } | Op::ZReport { reg } => {
                let reg = *reg;
                let command = if matches!(op, Op::ShiftOpen { .. }) {
                    "SHIFT_OPEN"
                } else {
                    "Z_REPORT"
                };
                let down = self.lane.link.state() != LinkState::Up;
                let ans = self.request(reg, command, gateway::NO_GOODS).await;
                let idx = self.w.reqs.len() - 1;
                self.p3_answer_is_the_truth(idx, None).await;
                if down {
                    if let Ans::Refused(code) = &ans {
                        // P4 for a shift document with the link down: PROVISIONAL — listed, the
                        // planner rules on each refusal.
                        self.provisional
                            .push(format!("{command} refused with the link down: {code}"));
                    }
                }
            }
            Op::Replay { reg, i } => {
                let reg = *reg;
                let mine: Vec<usize> = (0..self.w.reqs.len())
                    .filter(|&k| self.w.reqs[k].reg == reg)
                    .collect();
                if mine.is_empty() {
                    return;
                }
                let idx = mine[i % mine.len()];
                self.replay(idx).await;
            }
            Op::LinkDown(kind) => self.lane.link.set(kind.state()),
            Op::LinkUp => self.lane.link.set(LinkState::Up),
            Op::Blink(kind) => {
                let was = self.lane.link.state();
                self.lane.link.set(LinkState::Up);
                if was != LinkState::Up {
                    self.link_changed(was, gaps_before).await;
                }
                self.rounds(1).await;
                let gaps = self.all_gaps().await;
                self.lane.link.set(kind.state());
                self.link_changed(LinkState::Up, &gaps).await;
            }
            Op::DropAt { n, took } => self.lane.link.drop_at(*n, *took),
            Op::RefuseAt { n } => self.lane.link.refuse_at(*n),
            Op::ReplayLast { reg } => {
                if let Some(idx) = (0..self.w.reqs.len())
                    .rev()
                    .find(|&k| self.w.reqs[k].reg == *reg)
                {
                    self.replay(idx).await;
                }
            }
            Op::Kill { n, took } => self.lane.link.kill_at(*n, *took),
            Op::Reboot => {
                self.reads_before_reboot();
                self.lane.reboot().await
            }
            Op::Ticks(n) => self.rounds(*n).await,
            Op::ReadFault { reg, kind, calls } => self.reads_fault(*reg, *kind, *calls),
        }
    }

    /// `n` rounds, one at a time (the reach counters look between them).
    async fn rounds(&mut self, n: usize) {
        for _ in 0..n {
            let holds: Vec<Option<Hold>> = {
                let mut v = Vec::new();
                for reg in 0..self.lane.registers.len() {
                    let fn_id = self.lane.registers[reg].fn_id.clone();
                    v.push(active_hold(self.lane.db(), &fn_id).await);
                }
                v
            };
            let state = self.lane.link.state();
            let alive = self.lane.ticks(1).await;
            let events = self.lane.link.take_events();
            self.look_at_events(&events).await;
            for (reg, hold) in holds.iter().enumerate() {
                let fn_id = self.lane.registers[reg].fn_id.clone();
                if let Some(h) = hold {
                    let answered = events.iter().any(|e| {
                        e.phase == "held"
                            && e.kind == CallKind::LastChk
                            && e.fate == Fate::Served
                            && e.fn_id.as_deref() == Some(fn_id.as_str())
                    });
                    if answered {
                        self.w.regs[reg].answered_hold = Some(h.reservation_hex.clone());
                    }
                }
                if state == LinkState::HalfOpen && self.lane.link.state() == LinkState::HalfOpen {
                    let r = &mut self.w.regs[reg];
                    r.halfopen_rounds += 1;
                    if r.halfopen_rounds >= 60 && r.halfopen_backlog {
                        self.reach
                            .insert("HalfOpen for >= 60 rounds over a backlog");
                    }
                }
            }
            if !alive {
                self.w.rounds_since_change = 0;
                return;
            }
            self.w.rounds_since_change += 1;
        }
    }

    /// The link changed during the step (from `was`).
    #[allow(clippy::needless_range_loop)]
    async fn link_changed(&mut self, was: LinkState, gaps_before: &[Gaps]) {
        self.w.rounds_since_change = 0;
        let now = self.lane.link.state();
        for reg in 0..self.lane.registers.len() {
            let fn_id = self.lane.registers[reg].fn_id.clone();
            let r = &mut self.w.regs[reg];
            r.in_delivery_at_change = r.in_delivery;
            r.halfopen_rounds = 0;
            r.halfopen_backlog = false;
            if was == LinkState::Up && now != LinkState::Up {
                if let (Some(answered), Some(h)) = (&r.answered_hold, &gaps_before[reg].hold) {
                    if answered == &h.reservation_hex {
                        self.reach
                            .insert("the link answered the resolver about a hold, then dropped");
                    }
                }
            }
            if now == LinkState::HalfOpen {
                let b = backlog(self.lane.db(), &fn_id).await;
                self.w.regs[reg].halfopen_backlog = b > 0;
            }
        }
    }

    async fn replay(&mut self, idx: usize) {
        let (reg, command, body, reissued) = {
            let r = &self.w.reqs[idx];
            (r.reg, r.command, r.body.clone(), r.reissued)
        };
        let ans = self.send(reg, command, &body).await;
        if reissued {
            self.reach.insert("... and its Replay");
        }
        let before = self.w.reqs[idx].ans.clone();
        if self.reads_admits_replay(idx, &ans).await {
            return;
        }
        if let Some(finding) = self.p3_answer_is_the_truth(idx, Some(&ans)).await {
            self.findings.insert(finding);
            self.note(format!(
                "{finding}: the replay of r{reg} {command} answered {ans:?}"
            ));
            // FINDING-4 masks the replay's answer, not the truth: the request's document is
            // issued, and P2's end holds it at the server once.
            if !matches!(before, Ans::Done { .. }) {
                let fn_id = self.lane.registers[reg].fn_id.clone();
                let idem = self.w.reqs[idx].idem.clone();
                if let Some((doc, _, _)) = documents_of(self.lane.db(), &fn_id, &idem)
                    .await
                    .into_iter()
                    .find(|d| d.2)
                {
                    self.w.reqs[idx].ans = Ans::Done {
                        doc,
                        offline: false,
                    };
                }
            }
            return;
        }
        let new = match (&before, &ans) {
            (_, Ans::NoAnswer) => before.clone(),
            (Ans::Done { .. }, _) => before.clone(),
            (_, a) => a.clone(),
        };
        self.w.reqs[idx].ans = new.clone();
        // Not answered done before: nothing came back, or it was refused (a shift opened with the
        // link down: 503) and the same request, asked again with the link up, is done now.
        if !matches!(before, Ans::Done { .. }) {
            match &ans {
                Ans::Done { .. } => {
                    // A late answer about an OLD shift document does not move the shift past a
                    // newer one of the register (answered done, or not answered: then `Unknown`).
                    let newer = self.w.reqs[idx + 1..].iter().any(|q| {
                        q.reg == reg
                            && matches!(q.command, "SHIFT_OPEN" | "Z_REPORT")
                            && !matches!(q.ans, Ans::Refused(_))
                    });
                    let shift = self.w.regs[reg].shift;
                    self.witness_after_answer(reg, command, &ans, false);
                    if newer {
                        self.w.regs[reg].shift = shift;
                    }
                }
                Ans::Refused(_) | Ans::NoAnswer => {}
            }
        }
    }

    async fn count_audit(&self, event: &str) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM audit_log WHERE event_type = ?")
            .bind(event)
            .fetch_one(self.lane.db())
            .await
            .unwrap()
    }

    /// The reach counters fed by the link's events.
    async fn look_at_events(&mut self, events: &[super::link::LinkEvent]) {
        for e in events {
            match (e.fate, e.kind) {
                (Fate::Killed, _) => match e.phase {
                    "drain" => {
                        self.reach.insert("a kill inside a drain tick");
                    }
                    "held" => {
                        self.reach.insert("a kill inside a held-probe tick");
                    }
                    "pos:SHIFT_OPEN" => {
                        self.reach.insert("a kill on a ShiftOpen");
                    }
                    "pos:Z_REPORT" => {
                        self.reach.insert("a kill on a ZReport");
                    }
                    _ => {}
                },
                (Fate::Dropped, CallKind::Send) | (Fate::NeverLeft, CallKind::Send) => {
                    let (Some(fn_id), Some(hash)) = (&e.fn_id, &e.hash) else {
                        continue;
                    };
                    let Some((doc_type, offline, position)) =
                        position_in_session(self.lane.db(), fn_id, hash).await
                    else {
                        continue;
                    };
                    if e.fate == Fate::NeverLeft {
                        if offline {
                            self.reach.insert("a drain send that never left");
                        }
                        continue;
                    }
                    if doc_type == "OFFLINE_SESSION_END" {
                        self.reach.insert("drop: the session's END");
                    } else if offline && position == 1 {
                        self.reach.insert("drop: a drained document at position 1");
                    } else if offline {
                        self.reach
                            .insert("drop: a drained document at position >= 2");
                    }
                }
                _ => {}
            }
        }
    }

    /// After every step: the reach counters from the audit log, the gaps entered, P1, P2, P6.
    async fn after_step(&mut self, gaps_before: &[Gaps]) {
        let events = self.lane.link.take_events();
        self.look_at_events(&events).await;
        if self.lane.boots_link_down > 0 {
            self.reach.insert("a boot with the link down");
        }
        let rows: Vec<AuditRow> = sqlx::query_as(
            "SELECT audit_id, event_type, severity, COALESCE(event_payload_json, ''), actor \
             FROM audit_log WHERE audit_id > ? ORDER BY audit_id",
        )
        .bind(self.audit_mark)
        .fetch_all(self.lane.db())
        .await
        .unwrap();
        self.reads_judge(None).await;
        let gaps_after = self.all_gaps().await;
        for g in &gaps_after {
            for (open, name) in [
                (g.g1, "G1 entered"),
                (g.g2, "G2 entered"),
                (g.g3, "G3 entered"),
                (g.g4, "G4 entered"),
            ] {
                if open {
                    self.reach.insert(name);
                }
            }
        }
        for (_, event, _, payload, _) in &rows {
            let p: serde_json::Value = serde_json::from_str(payload).unwrap_or_default();
            match event.as_str() {
                "OFFLINE_DRAIN_INTERRUPTED" => match p["cause"].as_str() {
                    Some("lastchk_unreachable") => {
                        self.reach.insert("interrupt: lastchk_unreachable");
                    }
                    Some("held_lastchk_unreachable") => {
                        self.reach.insert("interrupt: held_lastchk_unreachable");
                    }
                    _ => {}
                },
                "OFFLINE_DRAIN_INTERRUPT_ENDED" => {
                    self.reach.insert("restore_stop");
                }
                "AUTO_GO_OFFLINE" => {
                    self.reach.insert("an automatic offline entry");
                }
                "HELD_AUTO_RESOLVED" => match p["proof"].as_str() {
                    Some("last_chk") => {
                        self.reach
                            .insert("the resolver found the held document at the server");
                    }
                    Some(_) => {
                        self.reach
                            .insert("the resolver's resend of a drain hold accepted");
                    }
                    None => {}
                },
                _ => {}
            }
        }
        self.p1_ledger("after the step").await;
        self.p2_server_holds_what_was_issued().await;
        self.reads_state().await;
        self.p6_no_critical_row(&rows, gaps_before, &gaps_after)
            .await;
        if let Some((last, ..)) = rows.last() {
            self.audit_mark = *last;
        }
    }

    // ── the properties ───────────────────────────────────────────────────────────

    /// P1 — the ledger oracle is clean.
    async fn p1_ledger(&self, at: &str) {
        let violations = gateway::scan(self.lane.db()).await;
        if !violations.is_empty() {
            self.fail(
                "P1 (the ledger)",
                format!("invariant_scan is not clean {at}: {violations:#?}"),
            );
        }
        if let Some(e) = self.lane.start_errors.first() {
            self.fail(
                "P1 (the ledger)",
                format!("a start's boot reconciliation failed: {e}"),
            );
        }
    }

    /// P2 (every step) — every document the server accepted is a row of the ledger in an issued
    /// state, once, in the ledger's `lnd` order per register.
    async fn p2_server_holds_what_was_issued(&self) {
        for r in &self.lane.registers {
            let docs = gateway::ledger(self.lane.db(), &r.fn_id).await;
            let mut seen = HashSet::new();
            let mut last = 0;
            for issue in self.lane.link.peer(&r.fn_id).wire_issues() {
                let Some(doc_id) = issue.document_id.clone() else {
                    self.fail(
                        "P2 (the server holds what was issued, once)",
                        format!(
                            "{}: the server issued {} for a document it could not name",
                            r.fn_id, issue.id
                        ),
                    );
                };
                let Some(doc) = docs.iter().find(|d| d.document_id == doc_id) else {
                    self.fail(
                        "P2 (the server holds what was issued, once)",
                        format!(
                            "{}: the server holds {} ({doc_id}), not a row of the ledger",
                            r.fn_id, issue.id
                        ),
                    );
                };
                if not_issued(&doc.state) {
                    self.fail(
                        "P2 (the server holds what was issued, once)",
                        format!("{}: the server holds {} but the ledger has it {} — a lost receipt: {doc:?}", r.fn_id, issue.id, doc.state),
                    );
                }
                if !seen.insert(doc_id.clone()) {
                    self.fail(
                        "P2 (the server holds what was issued, once)",
                        format!("{}: registered twice at the server: {doc:?}", r.fn_id),
                    );
                }
                if doc.lnd <= last {
                    self.fail(
                        "P2 (the server holds what was issued, once)",
                        format!(
                            "{}: the server's order is not the ledger's: {doc:?} after lnd {last}",
                            r.fn_id
                        ),
                    );
                }
                last = doc.lnd;
            }
        }
    }

    /// P3 — an answer is the truth. `replayed`: the answer of a replay of request `idx` (`None`:
    /// its first answer, already recorded). `Some(finding)`: a FINDING row's exact condition
    /// held and masked what would have failed.
    async fn p3_answer_is_the_truth(
        &self,
        idx: usize,
        replayed: Option<&Ans>,
    ) -> Option<&'static str> {
        let req = &self.w.reqs[idx];
        let fn_id = self.lane.registers[req.reg].fn_id.as_str();
        let docs = documents_of(self.lane.db(), fn_id, &req.idem).await;
        let issued: Vec<&(String, String, bool)> = docs.iter().filter(|d| d.2).collect();
        if issued.len() > 1 {
            self.fail(
                "P3 (an answer is the truth)",
                format!("two documents for one request {}: {docs:?}", req.idem),
            );
        }
        let now = replayed.unwrap_or(&req.ans);
        if let Ans::Refused(code) = now {
            if replayed.is_none() || !matches!(req.ans, Ans::Done { .. }) {
                if !issued.is_empty()
                    && replayed.is_some()
                    && replay_refused_by_cash_floor(req.command, now)
                {
                    return Some("FINDING-4");
                }
                if !issued.is_empty() {
                    self.fail(
                        "P3 (an answer is the truth)",
                        format!(
                            "{} answered refused ({code}) but a document of it is issued: {docs:?}",
                            req.idem
                        ),
                    );
                }
                let at_server: Vec<String> = self
                    .lane
                    .link
                    .peer(fn_id)
                    .wire_issues()
                    .into_iter()
                    .filter_map(|w| w.document_id)
                    .collect();
                if docs.iter().any(|(d, _, _)| at_server.contains(d)) {
                    self.fail(
                        "P3 (an answer is the truth)",
                        format!("{} answered refused ({code}) but the server holds a document of it: {docs:?}", req.idem),
                    );
                }
            }
        }
        if let (Some(new), Ans::Done { doc, .. }) = (replayed, &req.ans) {
            match new {
                Ans::Done { doc: again, .. } if again == doc => {}
                Ans::NoAnswer => {}
                other if replay_refused_by_cash_floor(req.command, other) => {
                    return Some("FINDING-4");
                }
                other => self.fail(
                    "P3 (an answer is the truth)",
                    format!(
                        "{} was done ({doc}); its replay answered {other:?}",
                        req.idem
                    ),
                ),
            }
        }
        if let (Some(Ans::Done { doc, .. }), Ans::Refused(_) | Ans::NoAnswer) = (replayed, &req.ans)
        {
            if issued.len() == 1 && &issued[0].0 != doc {
                self.fail(
                    "P3 (an answer is the truth)",
                    format!(
                        "{} replayed done with {doc}, but its document is {}",
                        req.idem, issued[0].0
                    ),
                );
            }
        }
        None
    }

    /// P4 — with the link down the register sells (see the design's §4 and [`KNOWN_GAPS`]).
    async fn p4_sells_while_down(
        &mut self,
        reg: usize,
        ans: &Ans,
        before: &Gaps,
        asked_with: LinkState,
    ) {
        if matches!(ans, Ans::Done { .. }) {
            return;
        }
        let now = self.gaps(reg).await;
        let link_up = self.lane.link.state() == LinkState::Up;
        let idem = self
            .w
            .reqs
            .last()
            .map(|r| r.idem.clone())
            .unwrap_or_default();
        // G1: NODE_STOP_MODE while the online hold rests and the link is not up; and the
        // unanswered request whose own send made the hold — only where G1's cause can be: a
        // half-open link (its reachability check says yes). Asked over a `Refused` / `Silent`
        // link the automatic entry must have taken the request offline before any send.
        let own_hold = match (&now.hold, ans) {
            (Some(_), Ans::NoAnswer) if asked_with != LinkState::HalfOpen => false,
            (Some(h), Ans::NoAnswer) => {
                let fn_id = self.lane.registers[reg].fn_id.clone();
                documents_of(self.lane.db(), &fn_id, &idem)
                    .await
                    .iter()
                    .any(|(d, _, _)| d == &h.document_id)
            }
            _ => false,
        };
        let refused_code = match ans {
            Ans::Refused(code) => Some(code.as_str()),
            _ => None,
        };
        let g1 = (before.g1 || now.g1)
            && !link_up
            && (refused_code == Some("NODE_STOP_MODE") || own_hold);
        let g2 = before.g2 && refused_code.is_some();
        let g4 = before.g4 && refused_code.is_some();
        let g4_own = now.g4 && own_hold;
        if g1 || g2 || g4 || g4_own || self.reads_explains(reg).is_some() {
            return;
        }
        if self.reads_admits_refusal(reg, ans).await {
            return;
        }
        if refused_code.is_some() && self.finding_7(reg).await {
            self.findings.insert("FINDING-7");
            return;
        }
        let r = &self.w.regs[reg];
        let demanded = self.w.rounds_since_change >= K || !r.in_delivery_at_change;
        if demanded {
            // What production recorded about the register's holds, newest first.
            let recent: Vec<String> = sqlx::query_scalar(
                "SELECT event_type || ' ' || substr(COALESCE(event_payload_json, ''), 1, 220) \
                 FROM audit_log \
                 WHERE (entity_id = ?1 OR instr(COALESCE(event_payload_json, ''), ?1) > 0) \
                   AND (event_type LIKE 'HELD%' OR event_type LIKE 'OFFLINE_DRAIN%' \
                        OR event_type LIKE 'DELIVERY%') \
                 ORDER BY audit_id DESC LIMIT 6",
            )
            .bind(&self.lane.registers[reg].fn_id)
            .fetch_all(self.lane.db())
            .await
            .unwrap_or_default();
            self.fail(
                "P4 (with the link down the register sells)",
                format!(
                    "register {reg}: a document asked with the link {:?}, {} whole rounds after it \
                     changed (in delivery then: {}), answered {ans:?}; no gap open\nTRACE   the \
                     hold now: {:?}\nTRACE   {}",
                    self.lane.link.state(),
                    self.w.rounds_since_change,
                    r.in_delivery_at_change,
                    now.hold.as_ref().map(|h| (&h.doc_type, h.online)),
                    recent.join("\nTRACE   "),
                ),
            );
        }
    }

    /// P5 — it comes back by itself: `LinkUp`, then rounds until every register is WORKING, at
    /// most [`B`]; G3 and G4 as the table says.
    async fn p5_comes_back(&mut self) {
        let was = self.lane.link.state();
        let gaps_before = self.all_gaps().await;
        self.lane.link.set(LinkState::Up);
        if was != LinkState::Up {
            self.link_changed(was, &gaps_before).await;
        }
        self.note("the settle: LinkUp".into());
        self.reads_all_clear();
        let mut ruled: HashSet<String> = HashSet::new();
        let mut rounds = 0;
        loop {
            let mut not_working = self.ask_refused_z_again().await;
            for reg in 0..self.lane.registers.len() {
                if let Err(why) = self.working(reg).await {
                    not_working.push((reg, why));
                }
            }
            if not_working.is_empty() {
                break;
            }
            // FINDING-5 / FINDING-6: states nothing in production leaves; the settle stops for
            // them (after G4_WAIT rounds of Up, so a register that heals by itself has).
            if rounds >= G4_WAIT {
                let mut masked: Vec<(usize, &'static str)> = Vec::new();
                for (reg, _) in &not_working {
                    if self.finding_5(*reg).await {
                        masked.push((*reg, "FINDING-5"));
                    } else if self.finding_6(*reg).await {
                        masked.push((*reg, "FINDING-6"));
                    } else if self.finding_7(*reg).await {
                        masked.push((*reg, "FINDING-7"));
                    } else if let Some(finding) = self.reads_explains(*reg) {
                        masked.push((*reg, finding));
                    } else if let Some(finding) = self.reads_explains_rest(*reg).await {
                        masked.push((*reg, finding));
                    }
                }
                if masked.len() == not_working.len() {
                    for ((reg, finding), (_, why)) in masked.iter().zip(&not_working) {
                        // A READ finding admits P2's end for the register too; FINDING-5 does not
                        // (the session's documents were delivered).
                        if finding.starts_with("READ-") {
                            self.masked_regs.insert(*reg);
                        } else {
                            self.stopped_regs.insert(*reg);
                        }
                        self.findings.insert(finding);
                        self.reads_settled_over(finding);
                        self.note(format!("{finding} on r{reg}: {why}"));
                    }
                    break;
                }
            }
            if rounds == B {
                let (reg, why) = &not_working[0];
                let gaps = self.gaps(*reg).await;
                self.fail(
                    if self.reads.is_some() {
                        "R3 (it ends by itself)"
                    } else {
                        "P5 (it comes back by itself)"
                    },
                    format!(
                        "register {reg} is not WORKING {B} rounds after the link came back: {why}; \
                         gaps {gaps:?}; all: {not_working:?}"
                    ),
                );
            }
            // The gaps open as this round starts (the operator's action below is taken under them).
            let gaps_round = self.all_gaps().await;
            for reg in 0..self.lane.registers.len() {
                let gaps = self.gaps(reg).await;
                if gaps.g3 {
                    let report = self.lane.press_retry(reg).await;
                    self.note(format!("G3: «Передати ще раз» r{reg}: {report:?}"));
                }
                if let (true, Some(h)) = (gaps.g4, &gaps.hold) {
                    if rounds >= G4_WAIT && !ruled.contains(&h.reservation_hex) {
                        ruled.insert(h.reservation_hex.clone());
                        self.rule_truthfully(reg, h.clone()).await;
                    }
                }
            }
            self.rounds(1).await;
            self.after_step(&gaps_round).await;
            rounds += 1;
        }
        self.settle_rounds = rounds;
    }

    /// The settle's part of the "read answers" lane's rule on a Z refused over a waiting document
    /// ([`Case::reads_refused_z`]): once its register is WORKING, a Z with a NEW key. Gives the
    /// registers whose Z is refused still, and why.
    async fn ask_refused_z_again(&mut self) -> Vec<(usize, String)> {
        let mut refused = Vec::new();
        for reg in 0..self.lane.registers.len() {
            if self.working(reg).await.is_err() || !self.reads_refused_z(reg).await {
                continue;
            }
            let gaps_before = self.all_gaps().await;
            let ans = self.request(reg, "Z_REPORT", gateway::NO_GOODS).await;
            let idx = self.w.reqs.len() - 1;
            self.p3_answer_is_the_truth(idx, None).await;
            self.after_step(&gaps_before).await;
            if let Some(why) = self.reads_z_asked_again(reg, &ans).await {
                refused.push((reg, why));
            }
        }
        refused
    }

    /// FINDING-5's exact condition for register `reg` now.
    async fn finding_5(&self, reg: usize) -> bool {
        let pool = self.lane.db();
        let fn_id = self.lane.registers[reg].fn_id.as_str();
        gateway::node_mode(pool, fn_id).await == "STOP_MODE"
            && active_hold(pool, fn_id)
                .await
                .is_some_and(|h| h.doc_type == "OFFLINE_SESSION_END")
    }

    /// FINDING-7's exact condition for register `reg` now: its current shift is in manual
    /// reconciliation by the superseded bound over a document of another shift.
    async fn finding_7(&self, reg: usize) -> bool {
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM node_state ns \
               JOIN audit_log a ON a.event_type = ?2 \
                AND a.entity_id = lower(hex(ns.current_shift_id)) \
               JOIN fiscal_documents fd ON lower(hex(fd.document_id)) = \
                    json_extract(a.event_payload_json, '$.document_id') \
             WHERE ns.fiscal_number = ?1 AND fd.shift_id <> ns.current_shift_id \
               AND ns.shift_state = 'REQUIRES_MANUAL_RECONCILIATION')",
        )
        .bind(&self.lane.registers[reg].fn_id)
        .bind(SUPERSEDED_BOUND_ROWS[0])
        .fetch_one(self.lane.db())
        .await
        .unwrap()
    }

    /// Is the Critical row one of FINDING-7's two, over a document that is not of its register's
    /// current shift?
    async fn finding_7_row(&self, row: &AuditRow) -> bool {
        if !SUPERSEDED_BOUND_ROWS.contains(&row.1.as_str()) {
            return false;
        }
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM audit_log a \
               JOIN fiscal_documents fd ON lower(hex(fd.document_id)) = \
                    json_extract(a.event_payload_json, '$.document_id') \
               JOIN node_state ns ON ns.fiscal_number = fd.fiscal_number \
             WHERE a.audit_id = ? AND fd.shift_id <> ns.current_shift_id)",
        )
        .bind(row.0)
        .fetch_one(self.lane.db())
        .await
        .unwrap()
    }

    /// FINDING-6's exact condition for register `reg` now.
    async fn finding_6(&self, reg: usize) -> bool {
        let pool = self.lane.db();
        let fn_id = self.lane.registers[reg].fn_id.as_str();
        if gateway::node_mode(pool, fn_id).await != "STOP_MODE" {
            return false;
        }
        let gaps = self.gaps(reg).await;
        let Some(h) = &gaps.hold else {
            return false;
        };
        let at_server = self
            .lane
            .link
            .peer(fn_id)
            .wire_issues()
            .iter()
            .any(|w| w.document_id.as_deref() == Some(h.document_id.as_str()));
        gaps.g1 && gaps.g3 && !at_server
    }

    /// G4's settle action: the operator's ruling that matches the truth the link knows.
    async fn rule_truthfully(&mut self, reg: usize, hold: Hold) {
        let fn_id = self.lane.registers[reg].fn_id.clone();
        let taken = self
            .lane
            .link
            .peer(&fn_id)
            .wire_issues()
            .into_iter()
            .find(|w| w.document_id.as_deref() == Some(hold.document_id.as_str()));
        let report = match &taken {
            Some(w) => {
                self.lane
                    .rule(reg, &hold.reservation_hex, "accepted", Some(w.id.clone()))
                    .await
            }
            None => {
                self.lane
                    .rule(reg, &hold.reservation_hex, "not-accepted", None)
                    .await
            }
        };
        self.note(format!(
            "G4: the truthful ruling on r{reg} {} (taken: {}): {report:?}",
            hold.doc_type,
            taken.is_some()
        ));
        // The shift as the truth implies.
        let r = &mut self.w.regs[reg];
        r.shift = match (hold.doc_type.as_str(), taken.is_some()) {
            ("SHIFT_OPEN", true) => Shift::Open,
            ("SHIFT_OPEN", false) => r.shift,
            (_, true) => Shift::Closed,
            (_, false) => r.shift,
        };
    }

    /// WORKING (the design's §4, P5) for register `reg`, or why not.
    async fn working(&self, reg: usize) -> Result<(), String> {
        let pool = self.lane.db();
        let fn_id = self.lane.registers[reg].fn_id.as_str();
        let (mode, shift_state, active): (String, String, bool) = sqlx::query_as(
            "SELECT mode, shift_state, active_delivery_reservation_id IS NOT NULL \
             FROM node_state WHERE fiscal_number = ?",
        )
        .bind(fn_id)
        .fetch_one(pool)
        .await
        .unwrap();
        if mode != "ONLINE" {
            return Err(format!("the node is {mode}"));
        }
        let pending: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM delivery_reservation WHERE fiscal_number = ? \
               AND apply_state = 'PENDING_APPLY'",
        )
        .bind(fn_id)
        .fetch_one(pool)
        .await
        .unwrap();
        if active || pending > 0 {
            return Err("an unresolved delivery reservation".into());
        }
        if live_sessions(pool, fn_id).await > 0 {
            return Err("a live offline session".into());
        }
        let resting: Vec<String> = sqlx::query_scalar(
            "SELECT lnd || ':' || doc_type || ':' || state FROM fiscal_documents \
             WHERE fiscal_number = ? AND state IN ('PREPARED', 'SIGNED', 'ENCRYPTED', 'SENDING', \
               'SENT', 'KVT1', 'KVT2', 'ERROR_RETRYABLE', 'OFFLINE_LOCAL_ACK')",
        )
        .bind(fn_id)
        .fetch_all(pool)
        .await
        .unwrap();
        if !resting.is_empty() {
            return Err(format!("documents not delivered: {resting:?}"));
        }
        // The "read answers" lane's WORKING is the corrected one: a shift in ERROR whose opening
        // the tax service refused (its document REJECTED) stops nothing.
        let stuck: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM shifts s WHERE s.fiscal_number = ?1 \
               AND s.state IN ('REQUIRES_MANUAL_RECONCILIATION', 'ERROR') \
               AND NOT (?2 AND s.state = 'ERROR' AND EXISTS ( \
                     SELECT 1 FROM fiscal_documents fd WHERE fd.shift_id = s.shift_id \
                       AND fd.doc_type = 'SHIFT_OPEN' AND fd.state = 'REJECTED'))",
        )
        .bind(fn_id)
        .bind(self.reads.is_some())
        .fetch_one(pool)
        .await
        .unwrap();
        if stuck > 0 {
            return Err("a shift in manual reconciliation or ERROR".into());
        }
        let want = match self.w.regs[reg].shift {
            Shift::Open => Some(prro::db::models::enums::ShiftState::Opened.as_str()),
            Shift::Closed => Some(prro::db::models::enums::ShiftState::Closed.as_str()),
            Shift::Unknown => None,
        };
        if let Some(want) = want {
            if shift_state != want {
                return Err(format!(
                    "the shift is {shift_state}, the witness says {:?}",
                    self.w.regs[reg].shift
                ));
            }
        }
        Ok(())
    }

    /// The final replay of every request (P3), resolving the unanswered ones.
    async fn final_replays(&mut self) {
        for idx in 0..self.w.reqs.len() {
            self.replay(idx).await;
        }
        self.p1_ledger("after the final replays").await;
    }

    /// P2 (the end) — every `Done` answer's document is at the server exactly once; every
    /// document at the server is a `Done` answer's, or a session BEGIN / END.
    async fn p2_final(&self) {
        for (reg, r) in self.lane.registers.iter().enumerate() {
            if self.masked_regs.contains(&reg) {
                continue;
            }
            let issues = self.lane.link.peer(&r.fn_id).wire_issues();
            let docs = gateway::ledger(self.lane.db(), &r.fn_id).await;
            let done: Vec<&String> = self
                .w
                .reqs
                .iter()
                .filter(|q| q.reg == reg)
                .filter_map(|q| match &q.ans {
                    Ans::Done { doc, .. } => Some(doc),
                    _ => None,
                })
                .collect();
            for doc in &done {
                let n = issues
                    .iter()
                    .filter(|w| w.document_id.as_deref() == Some(doc.as_str()))
                    .count();
                if n != 1 {
                    self.fail(
                        "P2 (the server holds what was issued, once)",
                        format!(
                            "{}: a done receipt {doc} is at the server {n} times",
                            r.fn_id
                        ),
                    );
                }
            }
            for w in &issues {
                let id = w.document_id.clone().unwrap_or_default();
                if done.iter().any(|d| **d == id) {
                    continue;
                }
                let doc_type = docs
                    .iter()
                    .find(|d| d.document_id == id)
                    .map(|d| d.doc_type.as_str())
                    .unwrap_or("?");
                if matches!(doc_type, "OFFLINE_SESSION_BEGIN" | "OFFLINE_SESSION_END") {
                    continue;
                }
                // FINDING-5: on a register left stopped over its END, the final replay of a
                // request with no answer cannot be answered (in flight): its document at the
                // server is admitted.
                if self.stopped_regs.contains(&reg) {
                    let mut of_unanswered = false;
                    for q in self
                        .w
                        .reqs
                        .iter()
                        .filter(|q| q.reg == reg && q.ans == Ans::NoAnswer)
                    {
                        of_unanswered |= documents_of(self.lane.db(), &r.fn_id, &q.idem)
                            .await
                            .iter()
                            .any(|(d, _, _)| *d == id);
                    }
                    if of_unanswered {
                        continue;
                    }
                }
                if self.reads_admits_at_server(reg, &id).await {
                    continue;
                }
                {
                    self.fail(
                        "P2 (the server holds what was issued, once)",
                        format!(
                            "{}: the server holds {} ({id}, {doc_type}), no request was answered \
                             done with it",
                            r.fn_id, w.id
                        ),
                    );
                }
            }
        }
    }

    /// P6 — no Critical row outside an open gap (G2, G3, G4) or a FINDING row's condition.
    async fn p6_no_critical_row(&mut self, rows: &[AuditRow], before: &[Gaps], after: &[Gaps]) {
        let mut critical = Vec::new();
        for row in rows.iter().filter(|r| r.2 == "CRITICAL") {
            if self.reads_admits_row(row.0) {
                continue;
            }
            if self.finding_7_row(row).await {
                self.findings.insert("FINDING-7");
                continue;
            }
            match critical_row_finding(&row.1, row.4.as_deref()) {
                Some(finding) => {
                    self.findings.insert(finding);
                }
                None => critical.push(row),
            }
        }
        if critical.is_empty() {
            return;
        }
        let admitted = before.iter().chain(after).any(Gaps::admits_critical);
        if !admitted {
            self.fail(
                "P6 (a link fault alone never writes a Critical row)",
                format!("{critical:?}"),
            );
        }
    }

    fn record_stats(&self) {
        let mut guard = STATS.lock().unwrap();
        let s = guard.get_or_insert_with(Stats::default);
        s.cases += 1;
        for name in &self.reach {
            *s.reach.entry(name).or_insert(0) += 1;
        }
        s.settle.push(self.settle_rounds);
        for p in &self.provisional {
            *s.provisional.entry(p.clone()).or_insert(0) += 1;
        }
        for f in &self.findings {
            *s.findings.entry(f).or_insert(0) += 1;
        }
    }
}

/// The states a document still on its way rests in (as in [`Case::working`]).
pub const RESTING: [&str; 9] = [
    "PREPARED",
    "SIGNED",
    "ENCRYPTED",
    "SENDING",
    "SENT",
    "KVT1",
    "KVT2",
    "ERROR_RETRYABLE",
    "OFFLINE_LOCAL_ACK",
];

/// The document's type, origin and position in its offline session (1 = the first).
async fn position_in_session(
    pool: &SqlitePool,
    fn_id: &str,
    hash: &[u8; 32],
) -> Option<(String, bool, i64)> {
    let row: Option<(String, bool, Option<Vec<u8>>, i64)> = sqlx::query_as(
        "SELECT doc_type, offline_fiscal_no IS NOT NULL, offline_session_id, lnd \
         FROM fiscal_documents WHERE fiscal_number = ? AND unsigned_xml_sha256 = ? \
         ORDER BY lnd DESC LIMIT 1",
    )
    .bind(fn_id)
    .bind(hash.to_vec())
    .fetch_optional(pool)
    .await
    .ok()
    .flatten();
    let (doc_type, offline, session, lnd) = row?;
    let position: i64 = match session {
        Some(session) => sqlx::query_scalar(
            "SELECT COUNT(*) FROM fiscal_documents WHERE offline_session_id = ? AND lnd <= ?",
        )
        .bind(session)
        .bind(lnd)
        .fetch_one(pool)
        .await
        .unwrap_or(0),
        None => 0,
    };
    Some((doc_type, offline, position))
}

/// The witness's reading of an answer: done (a receipt issued), refused, or no answer (the
/// process died; or 202 — in flight).
fn classify(answer: Option<&Answer>) -> Ans {
    match answer {
        None => Ans::NoAnswer,
        Some(a) if a.done() => Ans::Done {
            doc: a.document_id.clone().unwrap_or_default(),
            offline: a.code == "OFFLINE_LOCAL_ACK",
        },
        Some(a) if a.status == 202 || (200..300).contains(&a.status) => Ans::NoAnswer,
        Some(a) => Ans::Refused(a.code.clone()),
    }
}

/// A refusal no link fault can cause: the lane's own bug (a cash floor, a payment guard, a
/// payload the gateway does not take).
fn lane_bug_code(code: &str) -> bool {
    matches!(
        code,
        "CASH_INSUFFICIENT"
            | "CASH_INSUFFICIENT_IN_LEASE"
            | "CASH_CAP_EXCEEDED"
            | "MISSING_PAYMENT_METHOD"
            | "PAYMENT_FORM_INDEX_INVALID"
            | "INACTIVE_PAYMENT_METHOD"
            | "PAYMENT_SLOT_KIND_MISMATCH"
            | "ACQUIRER_SLIP_ON_CASH"
            | "ACQUIRER_SLIP_FORM_MISMATCH"
            | "EPZ_PAYMENT_ID_TOO_LOW"
            | "EPZ_MALFORMED_CARD_LEG"
            | "UNDERPAYMENT_REFUSED"
            | "CHANGE_EXCEEDS_CASH"
            | "RETURN_PAYMENTS_MISMATCH"
            | "EMPTY_GOODS"
            | "ZERO_PRICE_LINE"
            | "ZERO_PAYMENT_AMOUNT"
            | "TAX_GROUP_NOT_ALLOWED"
            | "INVALID_PAYLOAD"
            | "SCHEMA_VERSION_MISMATCH"
    )
}
