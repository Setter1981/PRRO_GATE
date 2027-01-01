//! The link lane itself: its operations and generator, its witness, the properties, the gaps.
//!
//! The ONLY trouble the lane generates is the link, restarts and the support person ([`person`]):
//! no scripted refusal, no foreign document but another program's before the first shift
//! ([`Op::OtherProgramBefore`]), no `AdvanceClock` (the clock moves only inside rounds).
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
//! case is 12–30 steps, and up to four blocks of the person's among them ([`person::additions`];
//! drawn AFTER the lane's own steps, so a committed regression seed still draws those), after a
//! prefix that opens every register's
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
//! - P2 [`Case::p2_server_holds_what_was_issued`] after every step, [`Case::p2_final`] at the end —
//!   the server's id of a document is the ledger's number of it too;
//! - P3 [`Case::p3_answer_is_the_truth`] after every answer, and the final replay of every request;
//! - P4 [`Case::p4_sells_while_down`] on every document asked while the link is not up;
//! - P5 [`Case::p5_comes_back`]: the settle, at most [`B`] rounds, until every register WORKING;
//! - P6 [`Case::p6_no_critical_row`] after every step (a person's action writes its own);
//! - P7, P8 (a refused and a read-only action change nothing) and P9 (every stop that needs a
//!   person has a remedy that works; the table [`person::REMEDIES`], G3 and G4 its first rows):
//!   [`person`];
//! - P10 (offline codes) and P11 (printed hashes), and the findings CODES-1 and -4, each under
//!   its exact condition ([`codes::CODES_FINDINGS`]): [`codes`] (CODES-2, a death at a taken codes
//!   request, is fixed: bd `PRRO_GATE-ch3j`; so is CODES-5, the Critical row of a death before the
//!   document: bd `PRRO_GATE-dc34`; so is REST-1: bd `PRRO_GATE-dv7n`; so is CODES-3, a
//!   document in `KVT1` shut behind our own codes request: rule G9 of the one reading of the tax
//!   service's answer);
//! - P12 (no terminal refusal for a document the tax service took), at the end of every case, the
//!   "read answers" lanes' too: [`terminal`];
//! - P13 [`Case::p13_ask`] before every request sent: `GET /v1/request/:fn` about its key writes
//!   nothing and, for a request on record, answers what the repeat is then answered;
//! - P14 [`Case::p14_told_later_is_never_refused_for_good`] on every repeat: a request answered
//!   `503` with no document made is not on record. The witness reads such a repeat as the gateway
//!   does — a new request ([`Case::key_was_free`]: its key was not on record when it was sent);
//! - P15 (the cash line), after every answer and every step, the "read answers" lanes' too: what a
//!   receipt settled in cash states in its signed XML — the goods, the rounding and the money — is
//!   one arithmetic with what was asked, answered, and counted in the shift's Z, and no later
//!   signature changes it: [`rounding`], `cash_line`;
//! - P16 (a ruling is stored only when the tax service was asked and did not disprove it), after
//!   every ruling pressed: [`person`];
//! - B1, B2 (a ruling over a refused document of the backlog gives every shift back and names the Z
//!   that still counts the document), demanded where a shift closed offline stands beside the next
//!   one: [`boundary`].
//!
//! The numbers are the planner's: [`K`] = 8 rounds, [`B`] = 90 rounds, G4's wait 8 rounds, G3's
//! count 3. P3's "issued" is production's one definition (`fiscal_documents::is_issued`); P2's is
//! the design's ("not ABORTED, CANCELLED, REJECTED"). An answer `202` (in flight) is the witness's
//! `NoAnswer`, as a death is.
//!
//! **The gaps** ([`KNOWN_GAPS`]) — G1–G4 the design's table, each under its exact condition. The
//! lane's findings, FINDING-1 … FINDING-7, are fixed: none is masked. The end of each
//! test prints the reach counters and the settle's distribution.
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
//! | R4: the close's code reserve over a held BEGIN | the pool runs short here since step 5 ([`Op::Codes`]), but nothing demands that it does so with the BEGIN held | limits × link |
//! | R5: the oracle's arm for a hold under an interrupted drain, exact | a property of `invariant_scan`, not of the gateway: only a deliberately wrong ledger shows it, the lane reads the ledgers production writes | none: a directed test (B13) |
//! | R6: a crash in the middle of a sale issued during an interruption | an offline sale makes no wire call, and [`Op::Kill`] kills only at one | kill points (a death after any commit) |
//! | #608: a session finalized over an END never minted, or minted and not sent | needs a death between the last receipt's `ACK` and the END's send — commits with no wire call between them; killed AT the END's send, the END is held and the resolver settles it before the drain runs | kill points |
//! | an offline session closed in the ledger and open at the server, at the very end of a case | WORKING reads the ledger only; the server refuses the next online document, but only if the case still sends one | a rule for P5 / P2's end (the planner's) |
//! | the first passes of the return-online probe, the drain and the convergence at a start | production fires them at once too (`tokio::time::interval`: the first tick is immediate); the lane's start runs only the held loop's, and the others come with the next round, a minute of the clock later. Unseen: a defect of the first minute after a start — a request asked right after it that meets what those passes have just done (the register already `GOING_ONLINE`, its session `DRAINING`), a death at a wire call of one of them, a wrong result of the four first passes meeting each other | a start as production runs it (all the loops' first passes), with concurrency |

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Mutex;

use proptest::prelude::*;
use sqlx::SqlitePool;

use super::gateway::{self, Answer, Lane};
use super::link::{CallKind, CodesFault, Fate, LinkState};
use super::read_fault::FaultKind;
use super::reads::Reads;

#[path = "boundary.rs"]
pub mod boundary;
#[path = "codes.rs"]
pub mod codes;
#[path = "person.rs"]
pub mod person;
#[path = "registration.rs"]
pub mod registration;
#[path = "rounding.rs"]
pub mod rounding;
#[path = "session_end.rs"]
pub mod session_end;
#[path = "signing.rs"]
pub mod signing;
#[path = "terminal.rs"]
pub mod terminal;

use super::rounded_request::RoundedReceipt;
use codes::Codes;
use person::{Person, Press};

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
    /// The support person presses one button on the register (see [`person`]).
    Person {
        reg: usize,
        press: Press,
    },
    /// The start variant: the register worked under another program before — the server holds its
    /// documents, the ledger none — and the person adopts it before its first shift. Taken by
    /// [`Case::new`], wherever it stands; as a step it does nothing.
    OtherProgramBefore {
        reg: usize,
    },
    /// The start variant: the registers' offline codes begin as `Pool` says, and the automatic
    /// request for more is on. Taken by [`Case::new`], wherever it stands.
    Codes(gateway::Pool),
    /// `fault` happens to the next request for offline codes, whenever the loop makes it
    /// (`link::LinkChannel::on_codes`); `down`: a kill takes the link down with it, so the next
    /// start and what follows find it so.
    OnCodes {
        fault: CodesFault,
        down: bool,
    },
    /// A sale or a return of a kopeck total settled in cash with a rounding, or a wrong such
    /// request ([`rounding`]).
    Rounded {
        reg: usize,
        receipt: RoundedReceipt,
    },
    /// The register's last [`Op::Rounded`] request under its key with another rounding.
    OtherRounding {
        reg: usize,
    },
    /// The tax service takes a register off its books, or says so by mistake ([`registration`]).
    /// With one of these in it the case has the registration check running.
    Registration(registration::Step),
    /// The register's next `answers` ENDs are refused `code` ([`session_end`]).
    EndRefused {
        reg: usize,
        answers: usize,
        code: i32,
    },
    /// The `nth` (modulo) undelivered document of the register's backlog is definitely refused the
    /// next time it is sent ([`boundary`]).
    DocRefused {
        reg: usize,
        nth: usize,
    },
    /// The start variant: the config's `[offline] auto_enter_on_not_registered` is on
    /// ([`registration`]). Taken by [`Case::new`], wherever it stands.
    OfflineOnNotRegistered,
    /// The register's key signs `signs` more documents, does not sign the next one, and works again
    /// ([`signing`]).
    KeyFails {
        reg: usize,
        signs: u8,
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
/// kill on a Z, a backlog under a half-open link for an hour. The "read answers" lanes draw from
/// here; the person's steps only with [`person::PERSON_STEPS_IN_READ_LANES`].
pub fn block(regs: usize) -> BoxedStrategy<Vec<Op>> {
    if person::PERSON_STEPS_IN_READ_LANES {
        prop_oneof![9 => own_block(regs), 1 => person::person_block(regs)].boxed()
    } else {
        own_block(regs)
    }
}

fn own_block(regs: usize) -> BoxedStrategy<Vec<Op>> {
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

/// A case: 12–30 steps, at least one link fault, the person's blocks among them, at most
/// [`MAX_CASE_ROUNDS`] rounds.
pub fn case(regs: usize) -> impl Strategy<Value = Vec<Op>> {
    let own = proptest::collection::vec(own_block(regs), 12..=24).prop_map(|blocks| {
        let mut ops: Vec<Op> = blocks.into_iter().flatten().collect();
        ops.truncate(30);
        if !ops.iter().any(Op::is_link_fault) {
            let at = ops.len() / 3;
            ops[at] = Op::LinkDown(Down::Silent);
        }
        ops
    });
    // The lane's own steps are drawn first, then the person's, then the codes': a committed seed
    // keeps drawing the same ones of each.
    (own, person::additions(regs), codes::additions(regs)).prop_map(|(own, additions, codes)| {
        let (pool, blocks) = codes;
        let steps = person::with_the_person(own, additions);
        let mut ops = person::with_the_person(steps, (None, blocks));
        if pool != gateway::Pool::Plenty {
            ops.insert(0, Op::Codes(pool));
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
        let ops = signing::with_a_failing_key(ops);
        rounding::with_rounding(ops)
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

/// The gaps of the planner's design §5.
pub const KNOWN_GAPS: &[Gap] = &[
    Gap {
        id: "G1",
        decision: "closed 2026-12-27 (PRRO_GATE-hdgz): the register sells offline over the \
                   document; what is left is where it may not",
        condition: "the register holds an unresolved reservation of an ONLINE-origin document \
                    (not a shift open, a Z or a session END) whose send got no answer",
        admitted: "P4, the link not Up: the unanswered request itself; the refusal \
                   NODE_WAITS_TAX_SERVICE (a person's hold: NODE_STOP_MODE) for K rounds after \
                   the hold is first seen, with too few free codes for the first offline sale, \
                   with the month's offline hours spent, or with the resolver's attempts spent \
                   (G3)",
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
];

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
    /// Its place among the register's requests by the moment the gateway took it: when it was
    /// first asked, or — refused then — when it was asked again and not refused.
    taken: usize,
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
    /// Whole rounds since a person's press took the register's mode where it does not sell
    /// (`GOING_ONLINE`, the classic stop put back): P4 gives it [`K`] of them, as after the link
    /// changed.
    rounds_since_press: Option<usize>,
    /// The unresolved reservation at the end of the last round, and the whole rounds it rested.
    hold_rested: Option<(String, usize)>,
}

/// The lane's witness (see the module docs).
pub struct Witness {
    pub regs: Vec<RegW>,
    pub reqs: Vec<Req>,
    /// The last [`Req::taken`] given.
    takes: usize,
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
    /// The person's presses and the faults counted only (see [`person`]).
    person: BTreeMap<String, usize>,
}

static STATS: Mutex<Option<Stats>> = Mutex::new(None);

/// What [`Person::count`] counted under `name` in this process (one test).
pub fn counted(name: &str) -> usize {
    let guard = STATS.lock().unwrap();
    (guard.as_ref())
        .and_then(|s| s.person.get(name).copied())
        .unwrap_or(0)
}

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
    "a sale issued offline while an online hold rests",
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
    "a Z over a held receipt",
    "a never-left online sale re-issued offline",
    "... and its Replay",
    "G1 entered",
    "G2 entered",
    "G3 entered",
    "G4 entered",
];

/// The third cause of an interrupted drain (bd `PRRO_GATE-acif`): the tax service named an older
/// document of ours about the drain's head. Not in [`REACH`]: this lane's server always answers
/// with its latest check. `harness_reads_and_link` breaks that answer, and demands it.
pub const ANSWER_BEHIND: &str = "interrupt: answer_behind";

/// In how many cases of the run `name` was reached.
pub fn reached(name: &str) -> usize {
    let guard = STATS.lock().unwrap();
    let s = guard.as_ref();
    s.and_then(|s| s.reach.get(name)).copied().unwrap_or(0)
}

/// Print the lane's statistics (how many cases ran to their end, the reach counters, the settle's
/// rounds, the provisional list). `asked` — the new cases the harness asked for out of
/// `fuzz_cases`; the committed regression seeds run besides them. Gives the reach counters at zero,
/// each marked in its line; whether they fail the run is the harness's (`reach_is_demanded`).
pub fn print_stats(title: &str, asked: u32, fuzz_cases: u32) -> Vec<&'static str> {
    terminal::print_p12();
    let guard = STATS.lock().unwrap();
    let ran = guard.as_ref().map_or(0, |s| s.cases);
    eprintln!(
        "TRACE LINK LANE {title}: {ran} cases ran ({asked} new ones asked for, FUZZ_CASES = \
         {fuzz_cases}; the rest: the regression seeds)"
    );
    let Some(s) = guard.as_ref() else {
        return [
            REACH,
            codes::CODES_REACH,
            rounding::ROUNDING_REACH,
            person::PERSON_REACH,
        ]
        .concat();
    };
    // First: a log cut short keeps them.
    for (what, n) in &s.findings {
        eprintln!("TRACE   masked {n:>5}  {what}");
    }
    let mut not_reached = Vec::new();
    let demanded = REACH.iter().chain(codes::CODES_REACH);
    for name in demanded.chain(rounding::ROUNDING_REACH) {
        let n = s.reach.get(name).copied().unwrap_or(0);
        let mark = if n == 0 {
            not_reached.push(*name);
            "   <-- ZERO: not reached in this run"
        } else {
            ""
        };
        eprintln!("TRACE   reach {n:>5}  {name}{mark}");
    }
    eprintln!(
        "TRACE   reach {:>5}  {ANSWER_BEHIND}   (not demanded: this lane's server is never behind)",
        s.reach.get(ANSWER_BEHIND).copied().unwrap_or(0)
    );
    let count = |name: &str| s.person.get(name).copied().unwrap_or(0);
    for name in person::PERSON_REACH {
        let mark = if count(name) == 0 {
            not_reached.push(*name);
            "   <-- ZERO: not reached in this run"
        } else {
            ""
        };
        eprintln!("TRACE   person {:>5}  {name}{mark}", count(name));
    }
    for (name, why) in person::PERSON_NOT_DEMANDED {
        eprintln!(
            "TRACE   person {:>5}  {name}   (not demanded: {why})",
            count(name)
        );
    }
    for name in person::FAULT_COUNTERS {
        eprintln!("TRACE   fault {:>5}  {name}", count(name));
    }
    for (name, n) in &s.person {
        let printed = person::PERSON_REACH.contains(&name.as_str())
            || person::FAULT_COUNTERS.contains(&name.as_str())
            || person::PERSON_NOT_DEMANDED.iter().any(|(p, _)| p == name);
        if !printed {
            eprintln!("TRACE   other {n:>5}  {name}");
        }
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
    run_case_masked(regs, ops, true);
}

/// `masked`: false — P12 is judged without its masks (the directed tests'). Gives P12's
/// violations, the masked ones too.
pub fn run_case_masked(regs: usize, ops: &[Op], masked: bool) -> Vec<terminal::Hit> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let mut case = Case::new(regs, ops, None).await;
        case.unmasked = !masked;
        case.run().await;
        case.p12_seen
    })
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
    /// Registers a READ finding masks P5 / P2's end for.
    masked_regs: HashSet<usize>,
    /// The "read answers" lane's part of the case (`None`: this lane's own case).
    pub reads: Option<Reads>,
    /// The support person's part.
    pub person: Person,
    /// The offline codes' part.
    codes: Codes,
    /// The rounded receipts' part.
    rounding: rounding::Desk,
    /// The registration part (`None`: the case has none).
    books: Option<registration::Books>,
    /// What the last fresh request found, for D2 (the registration part's cases only).
    stood: registration::Stood,
    /// A register's last END, when it was refused: its hash and when ([`session_end`]).
    refused_ends: HashMap<String, ([u8; 32], u64)>,
    /// The registers an END of which was refused.
    had_a_refused_end: HashSet<String>,
    /// A register's last END, when nobody signed it: how many were made, and when the key last did
    /// not sign.
    unsigned_ends: HashMap<String, (i64, u64)>,
    /// The ENDs refused `-5` in this step: the send stage writes one Critical row for each.
    refused_in_this_step: usize,
    /// A register's shifts before the round in which a document of its backlog may be refused
    /// ([`boundary`]).
    before_the_stop: HashMap<String, Vec<(String, String)>>,
    /// The registers stopped over a refused document, until a person settles it.
    stops: HashMap<String, boundary::Stop>,
    /// The documents refused in this step.
    documents_refused_now: usize,
    /// The command of the step's last request (the fault counters').
    asked: &'static str,
    /// Every answer given, for P12 ([`terminal`]).
    given: Vec<terminal::Given>,
    /// The key of the request last sent was on no record when it was sent: the gateway took it as a
    /// new one, a repeat too.
    key_was_free: bool,
    /// P12 judged without its masks (the directed tests').
    pub unmasked: bool,
    /// The violations P12 judged at the end of the case.
    pub p12_seen: Vec<terminal::Hit>,
    /// The last request was refused because the key did not sign its document ([`signing`]): an
    /// offline one, or not.
    nobody_signed_it: Option<bool>,
}

impl Case {
    /// `reads`: the "read answers" lane's part, if the case is that lane's.
    pub async fn new(regs: usize, ops: &[Op], reads: Option<Reads>) -> Case {
        let pool = ops
            .iter()
            .find_map(|op| match op {
                Op::Codes(pool) => Some(*pool),
                _ => None,
            })
            .unwrap_or(gateway::Pool::Plenty);
        let more = if registration::goes_offline_by_itself(ops) {
            "auto_enter_on_not_registered = true\n"
        } else {
            ""
        };
        let lane = Lane::configured(regs, pool, more).await;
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
                        rounds_since_press: None,
                        hold_rested: None,
                    };
                    n
                ],
                reqs: Vec::new(),
                takes: 0,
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
            reads,
            person: Person::default(),
            codes: Codes::default(),
            rounding: rounding::Desk::default(),
            books: None,
            stood: registration::Stood::default(),
            refused_ends: HashMap::new(),
            had_a_refused_end: HashSet::new(),
            unsigned_ends: HashMap::new(),
            refused_in_this_step: 0,
            before_the_stop: HashMap::new(),
            stops: HashMap::new(),
            documents_refused_now: 0,
            asked: "",
            given: Vec::new(),
            key_was_free: false,
            unmasked: false,
            p12_seen: Vec::new(),
            nobody_signed_it: None,
        };
        signing::every_key_works();
        let elsewhere: BTreeSet<usize> = ops
            .iter()
            .filter_map(|op| match op {
                Op::OtherProgramBefore { reg } => Some(*reg),
                _ => None,
            })
            .collect();
        for reg in elsewhere {
            case.after_another_program(reg).await;
        }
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
        case.codes_begin().await;
        case.books = registration::Books::of(n, ops);
        if case.books.is_some() {
            case.lane.ask_about_registration();
        }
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

    /// Before a failure of the settle: the audit log's last rows, the repeated ones once.
    async fn note_the_last_rows(&mut self) {
        let rows: Vec<String> = sqlx::query_scalar(
            "SELECT row FROM (SELECT MAX(audit_id) AS last, event_type || ' ' || \
                                     substr(COALESCE(event_payload_json, ''), 1, 230) AS row \
                              FROM audit_log GROUP BY event_type) ORDER BY last DESC LIMIT 16",
        )
        .fetch_all(self.lane.db())
        .await
        .unwrap_or_default();
        for row in rows.into_iter().rev() {
            self.note(format!("row {row}"));
        }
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
        self.request_under(reg, command, payload, idem).await
    }

    async fn request_under(
        &mut self,
        reg: usize,
        command: &'static str,
        payload: &str,
        idem: String,
    ) -> Ans {
        let body = self.lane.body(reg, command, &idem, payload);
        self.stood_before(reg, command, payload).await;
        let ans = self.send(reg, command, &idem, &body).await;
        self.died_before_its_document(&idem);
        self.w.takes += 1;
        self.w.reqs.push(Req {
            reg,
            idem,
            body,
            command,
            ans: ans.clone(),
            reissued: false,
            taken: self.w.takes,
        });
        self.reads_after_fresh_answer(&ans).await;
        self.witness_after_answer(reg, command, &ans, true);
        ans
    }

    /// Send `body` and classify the answer (a refusal by a cash floor or a payment guard is the
    /// lane's own bug).
    async fn send(&mut self, reg: usize, command: &'static str, idem: &str, body: &str) -> Ans {
        let phase: &'static str = match command {
            "SHIFT_OPEN" => "pos:SHIFT_OPEN",
            "Z_REPORT" => "pos:Z_REPORT",
            _ => "pos:doc",
        };
        self.asked = command;
        self.lane.link.set_phase(phase);
        let before = self.lane.link.events_so_far();
        let taken_before = self.taken_by_the_server(reg).len();
        let asked_with = format!("{:?}", self.lane.link.state());
        let told = self.p13_ask(reg, idem).await;
        let before_the_note = self.before_the_note(reg, idem).await;
        let stood = self.before_the_signature(reg).await;
        let answer = self.lane.submit(reg, body).await;
        self.the_off_table_note(reg, body, before_the_note, answer.is_some())
            .await;
        self.p13_the_repeat_answers_what_was_told(idem, &told, answer.as_ref());
        self.p14_told_later_is_never_refused_for_good(idem, &told, answer.as_ref());
        self.key_was_free = told.status == 404;
        self.lane.link.set_phase("idle");
        self.look_at_the_death(reg, answer.as_ref(), before);
        let ans = classify(answer.as_ref());
        self.p15_answer(body, answer.as_ref()).await;
        self.reads_judge(Some((reg, answer.as_ref()))).await;
        self.p12_write_down(reg, idem, answer.as_ref(), taken_before, asked_with)
            .await;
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
        self.s1_s2_nobody_signed(reg, stood, answer.as_ref()).await;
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
        self.steps().await;
        self.p5_comes_back().await;
        self.d5_everybody_else_sells().await;
        self.final_replays().await;
        self.p15_cash_lines().await;
        self.p12_no_terminal_refusal_for_a_taken_document().await;
        self.p2_final().await;
        self.record_stats();
        self.reads_record().await;
    }

    /// The case's steps, each judged.
    async fn steps(&mut self) {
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
    }

    async fn exec(&mut self, op: &Op, gaps_before: &[Gaps]) {
        match op {
            Op::Rounded { reg, receipt } if receipt.wrong.is_some() => {
                self.a_wrong_rounding(*reg, receipt).await;
            }
            Op::OtherRounding { reg } => self.another_rounding(*reg).await,
            Op::Doc { reg, .. } | Op::Rounded { reg, .. } => {
                let reg = *reg;
                let asked_with = self.lane.link.state();
                let down = asked_with != LinkState::Up;
                let shift = self.w.regs[reg].shift;
                let reissued_before = self.count_audit("SEND_NEVER_LEFT_REISSUED").await;
                let (command, ans) = match op {
                    Op::Rounded { receipt, .. } => {
                        let (command, payload) = receipt.wire(false);
                        let key = self.rounded_key(reg, receipt);
                        let payload = payload.to_string();
                        let ans = self.request_under(reg, command, &payload, key).await;
                        (command, ans)
                    }
                    Op::Doc { kind, .. } => {
                        let command = kind.command();
                        (command, self.request(reg, command, kind.payload()).await)
                    }
                    _ => unreachable!("the arm's two"),
                };
                let reissued = self.count_audit("SEND_NEVER_LEFT_REISSUED").await > reissued_before;
                if let Op::Rounded { receipt, .. } = op {
                    self.rounded_answered(receipt, &ans, reissued);
                }
                if reissued {
                    self.reach
                        .insert("a never-left online sale re-issued offline");
                    if let Some(last) = self.w.reqs.last_mut() {
                        last.reissued = true;
                    }
                }
                if command == "SELL"
                    && matches!(ans, Ans::Done { .. })
                    && gaps_before[reg].drain_hold()
                {
                    self.reach.insert("a sale issued while a drain hold rests");
                }
                if command == "SELL"
                    && matches!(ans, Ans::Done { offline: true, .. })
                    && gaps_before[reg].g1
                {
                    self.reach
                        .insert("a sale issued offline while an online hold rests");
                }
                self.d2_d4_the_request(reg, &ans).await;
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
                self.d2_d4_the_request(reg, &ans).await;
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
            Op::Person { reg, press } => {
                self.person_presses(*reg, *press).await;
            }
            Op::OnCodes { fault, down } => {
                self.lane.link.on_codes(*fault);
                self.lane.link.down_after_a_codes_kill(*down);
            }
            Op::Registration(step) => self.registration_step(*step).await,
            Op::EndRefused { reg, answers, code } => {
                let fn_id = self.lane.registers[*reg].fn_id.clone();
                self.lane.link.refuse_ends(&fn_id, *answers, *code);
            }
            Op::DocRefused { reg, nth } => self.a_document_will_be_refused(*reg, *nth).await,
            Op::OtherProgramBefore { .. } | Op::Codes(_) | Op::OfflineOnNotRegistered => {}
            Op::KeyFails { reg, signs } => self.key_fails(*reg, *signs),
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
            let returning = self.returning_under_a_suspicion().await;
            self.before_a_refusal().await;
            let alive = self.lane.ticks(1).await;
            self.refusals_met();
            let events = self.lane.link.take_events();
            self.look_at_events(&events).await;
            self.registration_look(&events).await;
            if alive {
                self.d2_a_round_leaves_none_returning(&returning).await;
            }
            self.e1_the_next_end().await;
            self.unsigned_by_the_gateway_itself().await;
            self.the_glitches_pass();
            self.p11_printed_hashes(&events).await;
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
            for reg in self.person.sent_offline.clone() {
                let fn_id = self.lane.registers[reg].fn_id.clone();
                if gateway::node_mode(self.lane.db(), &fn_id).await == "ONLINE" {
                    self.person.sent_offline.remove(&reg);
                }
            }
            if !alive {
                self.w.rounds_since_change = 0;
                return;
            }
            self.w.rounds_since_change += 1;
            for reg in 0..self.lane.registers.len() {
                let fn_id = self.lane.registers[reg].fn_id.clone();
                let hold = active_hold(self.lane.db(), &fn_id).await;
                let r = &mut self.w.regs[reg];
                r.rounds_since_press = r.rounds_since_press.map(|n| n + 1);
                r.hold_rested = hold.map(|h| match r.hold_rested.take() {
                    Some((known, rounds)) if known == h.reservation_hex => (known, rounds + 1),
                    _ => (h.reservation_hex, 1),
                });
            }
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
        let idem = self.w.reqs[idx].idem.clone();
        let ans = self.send(reg, command, &idem, &body).await;
        self.rounded_again(&idem, &ans);
        self.p3_a_dead_request_is_refused_by_name(&idem, &ans);
        self.died_before_its_document(&idem);
        if reissued {
            self.reach.insert("... and its Replay");
        }
        let before = self.w.reqs[idx].ans.clone();
        self.p3_undecided_is_never_refused(idx, &ans).await;
        if self.reads_admits_replay(idx, &ans).await {
            return;
        }
        self.p3_answer_is_the_truth(idx, Some(&ans)).await;
        // Refused before (a shift opened with the link down: 503) and not now: the gateway takes
        // the request only now — it is the register's newest, whatever its place in the list.
        let taken_now = matches!(before, Ans::Refused(_)) && !matches!(ans, Ans::Refused(_));
        if taken_now {
            self.w.takes += 1;
            self.w.reqs[idx].taken = self.w.takes;
        }
        let new = match (&before, &ans) {
            (Ans::Done { .. }, _) => before.clone(),
            (Ans::Refused(_), Ans::NoAnswer) => Ans::NoAnswer,
            (_, Ans::NoAnswer) => before.clone(),
            (_, a) => a.clone(),
        };
        self.w.reqs[idx].ans = new.clone();
        // Not answered done before: nothing came back, or it was refused and is done now.
        if !matches!(before, Ans::Done { .. }) {
            match &ans {
                Ans::Done { .. } => {
                    // A late answer about an OLD shift document does not move the shift past a
                    // newer one of the register (answered done, or not answered: then `Unknown`).
                    let taken = self.w.reqs[idx].taken;
                    let newer = self.w.reqs.iter().any(|q| {
                        q.reg == reg
                            && q.taken > taken
                            && matches!(q.command, "SHIFT_OPEN" | "Z_REPORT")
                            && !matches!(q.ans, Ans::Refused(_))
                    });
                    let shift = self.w.regs[reg].shift;
                    self.witness_after_answer(reg, command, &ans, self.key_was_free);
                    if newer {
                        self.w.regs[reg].shift = shift;
                    }
                }
                // Taken now and not answered ("in flight", or the process died): the gateway may
                // finish it by itself, as a fresh request's.
                Ans::NoAnswer if taken_now => {
                    self.witness_after_answer(reg, command, &ans, false);
                    self.reads_not_confirmed(idx).await;
                }
                // Carried out as a new request and refused again: what a refusal leaves behind (a
                // session's BEGIN) it leaves here too.
                Ans::Refused(_) if self.key_was_free => {
                    self.witness_after_answer(reg, command, &ans, true);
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
            if e.phase.starts_with("pos:") {
                match (e.fate, e.kind) {
                    (Fate::Killed, _) => self.person.count(format!("kill on {}", self.asked)),
                    (Fate::NeverLeft, CallKind::Send) => self
                        .person
                        .count(format!("never-left send of {}", self.asked)),
                    _ => {}
                }
            }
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
                            self.person
                                .count(format!("never-left drain send of {doc_type}"));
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
        self.registration_look(&events).await;
        self.e1_the_next_end().await;
        self.unsigned_by_the_gateway_itself().await;
        self.d3_d4_the_ledger().await;
        self.p11_printed_hashes(&events).await;
        let calls = self.lane.link.take_codes_calls();
        self.look_at_codes_calls(&calls);
        if self.lane.boots_link_down > 0 {
            self.reach.insert("a boot with the link down");
        }
        self.person
            .count_kills_in_a_start(self.lane.kills_in_a_start);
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
                    Some("answer_behind") => {
                        self.reach.insert(ANSWER_BEHIND);
                    }
                    Some("not_registered") if p["mode_from"] == "GOING_ONLINE" => {
                        self.person.count(
                            "registration: a register on its way back put OFFLINE by a suspicion",
                        );
                    }
                    _ => {}
                },
                "OFFLINE_DRAIN_INTERRUPT_ENDED" => {
                    self.reach.insert("restore_stop");
                }
                "AUTO_GO_OFFLINE" => {
                    self.reach.insert("an automatic offline entry");
                }
                "Z_OVER_UNCONFIRMED_DOCUMENT" if p["documents"].to_string().contains("HELD_") => {
                    self.reach.insert("a Z over a held receipt");
                }
                "OFFLINE_DRAIN_SKIPPED_RECHAIN_REFUSED" => {
                    let code = p["code"].as_str().unwrap_or("?");
                    self.person.count(format!("re-chain refused: {code}"));
                }
                "OFFLINE_DRAIN_SKIPPED_TIP_NOT_READ" => {
                    self.person.count("re-chain not judged: the tip not read");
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
        self.h1_refused_behind_our_request(&rows).await;
        self.p2_server_holds_what_was_issued().await;
        self.p15_cash_lines().await;
        self.reads_state().await;
        self.p10_codes(&rows, &calls).await;
        let mut admitted = self.codes_rows_admitted(&rows, &calls).await;
        admitted.extend(self.rows_of_a_refused_end(&rows));
        admitted.extend(self.rows_of_the_spent_ends(&rows).await);
        // (A start's drain may meet the refusal too.)
        self.refusals_met();
        admitted.extend(self.rows_of_a_refused_document(&rows));
        self.p6_no_critical_row(&rows, gaps_before, &gaps_after, &admitted);
        if let Some((last, ..)) = rows.last() {
            self.audit_mark = *last;
        }
    }

    // ── the properties ───────────────────────────────────────────────────────────

    /// P1 — the ledger oracle is clean.
    async fn p1_ledger(&mut self, at: &str) {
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
                // (The "read answers" lanes break the ids an answer carries; they judge that.)
                if let (Some(number), None) = (&doc.server_fiscal_no, &self.reads) {
                    if number != &issue.id {
                        self.fail(
                            "P2 (the server holds what was issued, once)",
                            format!(
                                "{}: the server gave {} to a document the ledger numbers {number}: \
                                 {doc:?}",
                                r.fn_id, issue.id
                            ),
                        );
                    }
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

    /// P3 on a replay whose document waits for a person (manual reconciliation nobody ruled on,
    /// `fiscal_documents::is_undecided`): it is never answered refused — `202
    /// AWAITS_OPERATOR_RULING`, or the accepted answer of a receipt issued offline. No finding
    /// admits it, whatever sent the document there.
    async fn p3_undecided_is_never_refused(&self, idx: usize, ans: &Ans) {
        let req = &self.w.reqs[idx];
        let Ans::Refused(code) = ans else {
            return;
        };
        let undecided: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM fiscal_documents fd \
             JOIN ingress_inbox i ON i.request_id = fd.request_id \
             WHERE fd.fiscal_number = ?1 AND fd.state = 'REQUIRES_MANUAL_RECONCILIATION' \
               AND fd.chain_superseded_at IS NULL \
               AND (i.idempotency_key = ?2 OR i.idempotency_key IN ( \
                    SELECT 'offline-reissue-' || lower(hex(i2.request_id)) FROM ingress_inbox i2 \
                    WHERE i2.idempotency_key = ?2))",
        )
        .bind(&self.lane.registers[req.reg].fn_id)
        .bind(&req.idem)
        .fetch_one(self.lane.db())
        .await
        .unwrap();
        if undecided > 0 {
            self.fail(
                "P3 (an answer is the truth)",
                format!(
                    "the replay of {} is refused ({code}) over a document nobody ruled on",
                    req.idem
                ),
            );
        }
    }

    /// P3 — an answer is the truth. `replayed`: the answer of a replay of request `idx` (`None`:
    /// its first answer, already recorded).
    async fn p3_answer_is_the_truth(&self, idx: usize, replayed: Option<&Ans>) {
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
                // The person gave the receipt up: refused is the truth now.
                Ans::Refused(_) if self.person.given_up.contains(doc) => {}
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
    }

    /// P13, before a request is sent (a fresh one, or a repeat): what the read-only question about
    /// its key is answered. Asking leaves the inbox, the documents and the audit log as they are,
    /// and a request once answered done is never "not found".
    async fn p13_ask(&self, reg: usize, idem: &str) -> Answer {
        const P13: &str = "P13 (asking about a key issues nothing and tells the truth)";
        let before = self.rows_of_the_ledger().await;
        let told = gateway::ask_about(self.lane.gw(), &self.lane.registers[reg].fn_id, idem).await;
        let after = self.rows_of_the_ledger().await;
        if before != after {
            self.fail(
                P13,
                format!("asking about {idem} wrote: {before:?} -> {after:?}"),
            );
        }
        let done = |q: &Req| q.idem == idem && matches!(q.ans, Ans::Done { .. });
        if told.status == 404 && self.w.reqs.iter().any(done) {
            self.fail(P13, format!("{idem} was done and is now not found"));
        }
        told
    }

    /// P13 — what was told about a request on record is what its repeat is answered.
    fn p13_the_repeat_answers_what_was_told(
        &self,
        idem: &str,
        told: &Answer,
        answer: Option<&Answer>,
    ) {
        if let Some(answer) = answer.filter(|a| told.status != 404 && *a != told) {
            self.fail(
                "P13 (asking about a key issues nothing and tells the truth)",
                format!("told about {idem}: {told:?}; its repeat was answered {answer:?}"),
            );
        }
    }

    /// P14 — a request last answered `503` ("try again later") that made no document
    /// ([`terminal::Given::nothing_made`]) is not on record, and its repeat is never answered the
    /// recorded refusal: it is carried out as a new request, or refused by what stands then.
    fn p14_told_later_is_never_refused_for_good(
        &self,
        idem: &str,
        told: &Answer,
        answer: Option<&Answer>,
    ) {
        let last = self.given.iter().rev().find(|g| g.idem == idem);
        if !last.is_some_and(|g| g.nothing_made) {
            return;
        }
        if told.status != 404 || answer.is_some_and(|a| a.code == "INBOX_REJECTED") {
            self.fail(
                "P14 (a request told to come later is never refused for good)",
                format!(
                    "{idem} was answered 503 and made no document; asked about: {told:?}; its \
                     repeat was answered {answer:?}"
                ),
            );
        }
    }

    /// The rows of the inbox, the documents and the audit log.
    async fn rows_of_the_ledger(&self) -> (i64, i64, i64) {
        sqlx::query_as(
            "SELECT (SELECT COUNT(*) FROM ingress_inbox), \
                    (SELECT COUNT(*) FROM fiscal_documents), (SELECT COUNT(*) FROM audit_log)",
        )
        .fetch_one(self.lane.db())
        .await
        .unwrap()
    }

    /// G1's exact condition: the register stopped over an online document may still refuse. The free
    /// codes are counted here; the month's hours are the one thing taken from production's own row
    /// about this very document.
    async fn may_not_sell_over_the_hold(&mut self, reg: usize, now: &Gaps) -> bool {
        let Some(hold) = &now.hold else {
            return false;
        };
        let rested = match &self.w.regs[reg].hold_rested {
            Some((known, rounds)) if known == &hold.reservation_hex => *rounds,
            _ => 0,
        };
        if now.g3 || rested < K {
            return true;
        }
        let said: Option<String> = sqlx::query_scalar(
            "SELECT json_extract(event_payload_json, '$.why') FROM audit_log \
             WHERE event_type = 'AUTO_GO_OFFLINE_NOT_ENTERED' \
               AND json_extract(event_payload_json, '$.held_document_id') = ? \
             ORDER BY audit_id DESC LIMIT 1",
        )
        .bind(&hold.document_id)
        .fetch_optional(self.lane.db())
        .await
        .unwrap()
        .flatten();
        said.as_deref() == Some("MONTH_LIMIT_REACHED")
            || self
                .the_pool_is_short(reg, "OFFLINE_CODE_RESERVE_HELD")
                .await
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
        // Nor the registration part's: deregistered, or suspected in any mode but the offline one
        // (D2 and D4 judge the answer).
        if self.the_lane_killed_it(&idem, ans) || self.may_not_sell_unregistered(reg) {
            return;
        }
        // G1: the online hold rests and the link is not up, and the register refuses
        // NODE_WAITS_TAX_SERVICE (a person's hold: NODE_STOP_MODE) where it may not sell offline
        // over it ([`KNOWN_GAPS`]); and the
        // unanswered request whose own send made the hold — only where that can be: a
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
            && (own_hold
                || (matches!(
                    refused_code,
                    Some("NODE_STOP_MODE" | "NODE_WAITS_TAX_SERVICE")
                ) && self.may_not_sell_over_the_hold(reg, &now).await));
        let g2 = before.g2 && refused_code.is_some();
        let g4 = before.g4 && refused_code.is_some();
        let g4_own = now.g4 && own_hold;
        if g1 || g2 || g4 || g4_own || self.reads_explains(reg).is_some() {
            return;
        }
        // The offline codes are short: the product's documented refusals.
        if let Some(code) = refused_code {
            if self.the_pool_is_short(reg, code).await {
                return;
            }
        }
        // Stopped over a document the tax service refused: a person's ([`boundary`]).
        let a_persons =
            refused_code == Some("NODE_STOP_MODE") && self.waits_for_a_ruling(reg, &now);
        // A truthful ruling cancelled the shift's own Z or opening: the product stops the shift
        // for the person's next act (admin-runbook §3.5).
        if a_persons || (refused_code.is_some() && self.shift_cancelled_by_a_ruling(reg).await) {
            return;
        }
        // The next END of its session waits for its hour (bd `PRRO_GATE-ljsc`), or for the key.
        let waits = refused_code.is_some() && self.waits_for_the_next_end(reg).await;
        // Stopped over a document the tax service refused and asked for cash out of the drawer: the
        // cash floor is looked at before the node, and with no shift at work the drawer reads 0.
        let drawer_first = refused_code
            .is_some_and(|code| registration::is_the_cash_floors(self.asked, code))
            && self.waits_for_a_ruling(reg, &now);
        let waits = waits || drawer_first;
        // Nobody signed this very document (its answer and its state are S1's).
        let waits = waits || self.nobody_signed_it.is_some();
        let r = &self.w.regs[reg];
        let demanded = !waits
            && (self.w.rounds_since_change >= K || !r.in_delivery_at_change)
            && r.rounds_since_press.is_none_or(|n| n >= K);
        if demanded {
            // What production recorded about the register's holds, newest first.
            let recent: Vec<String> = sqlx::query_scalar(
                "SELECT event_type || ' ' || substr(COALESCE(event_payload_json, ''), 1, 220) \
                 FROM audit_log \
                 WHERE (entity_id = ?1 OR instr(COALESCE(event_payload_json, ''), ?1) > 0) \
                   AND (event_type LIKE 'HELD%' OR event_type LIKE 'OFFLINE_DRAIN%' \
                        OR event_type LIKE 'DELIVERY%' OR event_type LIKE 'AUTO_GO_OFFLINE%' \
                        OR event_type LIKE '%REGISTRATION%') \
                 ORDER BY audit_id DESC LIMIT 12",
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
    /// most [`B`]; the remedies as the table [`person::REMEDIES`] says (G3 and G4 for any
    /// register, the rest only where a person pressed something: P9).
    async fn p5_comes_back(&mut self) {
        let was = self.lane.link.state();
        let gaps_before = self.all_gaps().await;
        self.lane.link.set(LinkState::Up);
        if was != LinkState::Up {
            self.link_changed(was, &gaps_before).await;
        }
        self.note("the settle: LinkUp".into());
        self.reads_all_clear();
        signing::every_key_works();
        for r in &self.lane.registers {
            self.lane.link.refuse_ends(&r.fn_id, 0, 0);
            self.lane.link.refuse_document(&r.fn_id, None);
        }
        let mut ruled: HashSet<String> = HashSet::new();
        let mut rounds = 0;
        loop {
            let mut not_working = self.ask_refused_z_again().await;
            for reg in 0..self.lane.registers.len() {
                if let Err(why) = self.working_or_over(reg).await {
                    not_working.push((reg, why));
                }
            }
            if not_working.is_empty() {
                break;
            }
            // A READ finding's state, which nothing in production leaves: the settle stops for it
            // (after G4_WAIT rounds of Up, so a register that heals by itself has).
            if rounds >= G4_WAIT {
                let masked: Vec<(usize, &'static str)> = (not_working.iter())
                    .filter_map(|(reg, _)| Some((*reg, self.reads_explains(*reg)?)))
                    .collect();
                if masked.len() == not_working.len() {
                    for ((reg, finding), (_, why)) in masked.iter().zip(&not_working) {
                        // It admits P2's end for the register too.
                        self.masked_regs.insert(*reg);
                        self.findings.insert(finding);
                        self.note(format!("{finding} on r{reg}: {why}"));
                    }
                    break;
                }
            }
            // The gaps open as this round starts (the operator's action below is taken under them).
            let gaps_round = self.all_gaps().await;
            for (reg, why) in &not_working {
                if rounds < self.settle_rounds_of(*reg) {
                    continue;
                }
                if self.off_the_books(*reg) {
                    self.note_the_last_rows().await;
                    self.d6_no_verdict(*reg, rounds, why);
                }
                if self.p9_late_remedies(*reg, rounds, why).await {
                    continue;
                }
                let gaps = self.gaps(*reg).await;
                self.note_the_last_rows().await;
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
            for reg in 0..self.lane.registers.len() {
                // Refused while a suspicion stands, and for good after the verdict.
                if !self.off_the_books(reg) && !self.suspected(reg) {
                    self.early_remedies(reg, rounds, &mut ruled).await;
                }
            }
            self.a_person_ends_the_struck_off(&gaps_round).await;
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
            "SELECT lnd || ':' || doc_type || ':' || state \
             FROM fiscal_documents \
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
        // Where the tax service may refuse an opening — the "read answers" lane's part and the
        // registration part (`-13`) — a shift in ERROR whose opening it refused (its document
        // REJECTED) stops nothing.
        let stuck: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM shifts s WHERE s.fiscal_number = ?1 \
               AND s.state IN ('REQUIRES_MANUAL_RECONCILIATION', 'ERROR') \
               AND NOT (?2 AND s.state = 'ERROR' AND EXISTS ( \
                     SELECT 1 FROM fiscal_documents fd WHERE fd.shift_id = s.shift_id \
                       AND fd.doc_type = 'SHIFT_OPEN' AND fd.state = 'REJECTED'))",
        )
        .bind(fn_id)
        .bind(self.reads.is_some() || self.books.is_some())
        .fetch_one(pool)
        .await
        .unwrap();
        let stuck = stuck - self.openings_nobody_signed(fn_id).await;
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
    async fn p2_final(&mut self) {
        let mut undecided_for_good = Vec::new();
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
                // A receipt the person gave up is never at the server.
                let want = if self.person.given_up.contains(*doc) {
                    0
                } else {
                    1
                };
                // Off the books, what was not delivered never is (the status names it).
                let lost = n == 0 && self.off_the_books(reg);
                if n != want && !lost {
                    self.fail(
                        "P2 (the server holds what was issued, once)",
                        format!(
                            "{}: a done receipt {doc} is at the server {n} times, not {want}",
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
                let row = docs.iter().find(|d| d.document_id == id);
                let doc_type = row.map_or("?", |d| d.doc_type.as_str());
                if matches!(doc_type, "OFFLINE_SESSION_BEGIN" | "OFFLINE_SESSION_END") {
                    continue;
                }
                if self.reads_admits_at_server(&id) {
                    continue;
                }
                // Taken, but its answer or its confirmation lost, and the register over before the
                // question was asked: the verdict freezes it not final, and its request is told
                // "in progress". A document with a final state is judged like any other.
                let state = row.map_or("no row", |d| d.state.as_str());
                let undecided = matches!(
                    state,
                    "SENDING" | "ERROR_RETRYABLE" | "SENT" | "KVT1" | "KVT2"
                );
                if undecided && self.off_the_books(reg) {
                    undecided_for_good.push(state.to_string());
                    continue;
                }
                self.fail(
                    "P2 (the server holds what was issued, once)",
                    format!(
                        "{}: the server holds {} ({id}, {doc_type}, {state}), no request was \
                         answered done with it",
                        r.fn_id, w.id
                    ),
                );
            }
        }
        for state in undecided_for_good {
            self.person.count(format!(
                "registration: a document taken and still {state} when the register was over"
            ));
        }
    }

    /// P6 — no Critical row outside an open gap (G2, G3, G4), a READ finding's window, a person's
    /// own action, a codes finding ([`codes::CODES_FINDINGS`]) or the tax service's refusal of an
    /// END ([`session_end`]) or of a document of the backlog ([`boundary`]) — the last three in
    /// `admitted`, by `audit_id`.
    fn p6_no_critical_row(
        &self,
        rows: &[AuditRow],
        before: &[Gaps],
        after: &[Gaps],
        admitted: &HashSet<i64>,
    ) {
        let critical: Vec<&AuditRow> = rows
            .iter()
            .filter(|r| {
                r.2 == "CRITICAL"
                    && !self.reads_admits_row(r.0)
                    && !self.person.wrote(r.0, &r.1)
                    && !admitted.contains(&r.0)
                    && !self.registration_admits_row(&r.1)
            })
            .collect();
        if critical.is_empty() {
            return;
        }
        let in_a_gap = before.iter().chain(after).any(Gaps::admits_critical);
        if !in_a_gap {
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
        for (name, n) in &self.person.counts {
            *s.person.entry(name.clone()).or_insert(0) += n;
        }
    }
}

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
