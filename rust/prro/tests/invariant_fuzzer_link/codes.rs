//! The offline codes in the link lane (bd `PRRO_GATE-1v1`, step 5): the small pools and the
//! automatic request for more ([`Op::Codes`], [`gateway::Pool`]), the faults on that request
//! ([`Op::OnCodes`]), the re-chain of the undelivered offline tail by each of its two causes, and
//! the properties P10 and P11.
//!
//! **P10 — codes** ([`Case::p10_codes`], after every step): a code is in at most one issued
//! document; every code a document carries came to this register from the server; what the server
//! saw used it gave; the gateway's codes are, code by code, what [`Held`] says of the answers that
//! came back (most of an answer is codes the register already has), the documents and the
//! adoptions, and its own counts (`inserted`, `deduped`, `free`) are true; no code still free here
//! is one the server saw used; a request is made only with the shift `OPENED`.
//!
//! **P11 — the printed hash** ([`Case::p11_printed_hashes`], after every round and every step): a
//! document's hash changes only by an `OFFLINE_TAIL_RECHAINED` row that names the old one and the
//! new one; the row's `count` is the number of the documents it names, each once; a document whose
//! bytes ever left (a reservation with a started call; a send the link delivered or lost) changes
//! neither its hash nor its stored signed file.
//!
//! **P6 and P4** each admit a little more, exactly: P6 the two rows of [`CODES_FINDINGS`]'
//! `CODES-1` and the one of `CODES-5`; P4 the documented refusals of a short pool
//! ([`Case::the_pool_is_short`]) and a request the lane itself killed before its document
//! ([`Case::the_lane_killed_it`]).

use std::collections::{BTreeMap, HashMap, HashSet};

use proptest::prelude::*;
use prro::db::invariant_scan::Violation;
use prro::services::reconciliation::held_resolution::HELD_RESEND_MIN_GAP_SECS;
use sha2::{Digest, Sha256};

use super::person::Press;
use super::{active_hold, is_shift_doc, not_issued, Ans, AuditRow, Case, Down, Kind, Op};
use crate::gateway::{self, Pool};
use crate::link::{content_hash, CallKind, CodesCall, CodesFault, Fate, LinkEvent};

// ─── the generator ────────────────────────────────────────────────────────────────

/// What this file adds to a case, drawn after everything else: the pool, and blocks each with its
/// place among the case's steps.
pub type Additions = (Pool, Vec<(prop::sample::Index, Vec<Op>)>);

pub fn additions(regs: usize) -> impl Strategy<Value = Additions> {
    let placed = |block: BoxedStrategy<Vec<Op>>, n: std::ops::RangeInclusive<usize>| {
        proptest::collection::vec((any::<prop::sample::Index>(), block), n)
    };
    prop_oneof![
        3 => placed(super::person::rest_block(regs), 0..=2)
            .prop_map(|blocks| (Pool::Plenty, blocks)),
        6 => (placed(codes_block(regs), 1..=2), placed(super::person::rest_block(regs), 0..=1))
            .prop_map(|(mut blocks, rest)| {
                blocks.extend(rest);
                (Pool::Few, blocks)
            }),
        1 => placed(codes_block(regs), 1..=2).prop_map(|blocks| (Pool::Empty, blocks)),
    ]
}

/// An outage of a sale or two — the pool is short after it — and `fault` on the request the loop
/// makes when the register is back.
fn ask(reg: usize, sales: usize, fault: CodesFault, down: bool) -> Vec<Op> {
    let mut ops = vec![Op::LinkUp, Op::LinkDown(Down::Refused)];
    ops.extend(sell(reg, sales));
    ops.extend([Op::LinkUp, Op::OnCodes { fault, down }, Op::Ticks(6)]);
    ops
}

fn sell(reg: usize, n: usize) -> Vec<Op> {
    vec![
        Op::Doc {
            reg,
            kind: Kind::Sale
        };
        n
    ]
}

/// Mostly taken: the interesting half.
fn took() -> impl Strategy<Value = bool> {
    prop_oneof![3 => Just(true), 1 => Just(false)]
}

/// A block around the request for codes (see the module docs).
pub fn codes_block(regs: usize) -> BoxedStrategy<Vec<Op>> {
    prop_oneof![
        // The answer lost, offline receipts on the old seed (the shift's Z now and then), the link
        // back: the drain finds the request as the latest check and re-chains.
        6 => (0..regs, 1..=2usize, took(), 1..=4usize, any::<bool>()).prop_map(
            |(reg, before, took, after, z)| {
                let mut ops = ask(reg, before, CodesFault::Drop { took }, false);
                ops.extend(sell(reg, after));
                if z {
                    ops.push(Op::ZReport { reg });
                }
                ops.extend([Op::LinkUp, Op::Ticks(3)]);
                ops
            }
        ),
        // ... a restart or a kill between the request and the first offline receipt.
        2 => (0..regs, 1..=2usize, 1..=3usize, any::<bool>()).prop_map(
            |(reg, before, after, killed)| {
                let mut ops = ask(reg, before, CodesFault::Drop { took: true }, false);
                if killed {
                    ops.extend([Op::Kill { n: 1, took: false }, Op::Ticks(1)]);
                } else {
                    ops.push(Op::Reboot);
                }
                ops.extend(sell(reg, after));
                ops.extend([Op::LinkUp, Op::Ticks(3)]);
                ops
            }
        ),
        // ... a kill inside the drain tick that re-chains.
        3 => (0..regs, 1..=3usize, 3..=6usize, any::<bool>()).prop_map(
            |(reg, after, n, taken)| {
                let mut ops = ask(reg, 1, CodesFault::Drop { took: true }, false);
                ops.extend(sell(reg, after));
                ops.extend([
                    Op::LinkUp,
                    Op::Kill { n, took: taken },
                    Op::Ticks(1),
                    Op::Ticks(3),
                ]);
                ops
            }
        ),
        // ... a second request lost on top of the first.
        2 => (0..regs, 1..=3usize).prop_map(|(reg, after)| {
            let mut ops = ask(reg, 1, CodesFault::Drop { took: true }, false);
            ops.extend([
                Op::LinkUp,
                Op::OnCodes {
                    fault: CodesFault::Drop { took: true },
                    down: false,
                },
                Op::Ticks(10),
            ]);
            ops.extend(sell(reg, after));
            ops.extend([Op::LinkUp, Op::Ticks(3)]);
            ops
        }),
        // ... an online sale with the link up (`settle_before_document`).
        2 => (0..regs, 1..=2usize, took()).prop_map(|(reg, before, took)| {
            let mut ops = ask(reg, before, CodesFault::Drop { took }, false);
            ops.push(Op::LinkUp);
            ops.extend(sell(reg, 1));
            ops.push(Op::Ticks(2));
            ops
        }),
        // The process dies at the request (CODES-2 when it was taken).
        1 => (0..regs, any::<bool>(), any::<bool>()).prop_map(|(reg, took, down)| {
            let mut ops = ask(reg, 1, CodesFault::Kill { took }, down);
            ops.extend(sell(reg, 1));
            ops.extend([Op::LinkUp, Op::Ticks(3)]);
            ops
        }),
        // The request never leaves.
        1 => (0..regs, 1..=2usize).prop_map(|(reg, after)| {
            let mut ops = ask(reg, 1, CodesFault::Refuse, false);
            ops.extend(sell(reg, after));
            ops.extend([Op::LinkUp, Op::Ticks(3)]);
            ops
        }),
        // The pool runs out inside an offline session.
        2 => (0..regs, 5..=7usize).prop_map(|(reg, sales)| {
            let mut ops = vec![Op::LinkUp, Op::Ticks(2), Op::LinkDown(Down::Refused)];
            ops.extend(sell(reg, sales));
            ops.extend([Op::LinkUp, Op::Ticks(3)]);
            ops
        }),
        // The request refused -16: the server's offline session is open and the gateway's is not.
        // Nothing truthful brings that about (the request waits for a delivered session), so the
        // person says of the session's BEGIN, taken by the server, that it was not accepted.
        2 => (0..regs).prop_map(|reg| {
            let mut ops = vec![Op::LinkUp, Op::Ticks(3), Op::LinkDown(Down::Refused)];
            ops.extend(sell(reg, 1));
            ops.extend([
                Op::DropAt { n: 2, took: true },
                Op::Ticks(1),
                Op::Person {
                    reg,
                    press: Press::Rule { truthful: false },
                },
                Op::LinkUp,
                Op::Ticks(8),
            ]);
            ops
        }),
    ]
    .boxed()
}

// ─── what must be reached ─────────────────────────────────────────────────────────

const REQUEST_MADE: &str = "codes: a request made by the loop";
const ANSWER_LOST: &str = "codes: a request taken, its answer lost";
const SESSION_OPEN_REFUSAL: &str = "codes: a request refused -16 (the server's session is open)";
const POOL_SHORT: &str = "codes: the pool out inside an offline session, a receipt refused";
const KILL_IN_RECHAIN: &str = "re-chain: a kill inside the tick that re-chained";
const KEPT_Z: &str = "re-chain: a kept Z delivered";
const HELD_AGAIN: &str = "codes: a request returned codes the register already held";
const SPENT_AGAIN: &str =
    "codes: a request returned a code the register had spent locally and not delivered";

/// Demanded as the lane's [`super::REACH`].
pub const CODES_REACH: &[&str] = &[
    REQUEST_MADE,
    ANSWER_LOST,
    SESSION_OPEN_REFUSAL,
    POOL_SHORT,
    "re-chain after a lost codes answer: a document or more",
    "re-chain after a lost codes answer: 3 documents or more",
    "re-chain after a ruling: a document or more",
    "re-chain after a ruling: 3 documents or more",
    "re-chain after a lost codes answer: the tail accepted",
    "re-chain after a ruling: the tail accepted",
    KEPT_Z,
    KILL_IN_RECHAIN,
    "deliver the rest refused: DELIVER_REST_OVER_SESSION_BEGIN",
    "deliver the rest refused: DELIVER_REST_OVER_SHIFT_OPEN",
    "deliver the rest refused: DELIVER_REST_NOT_AN_OFFLINE_DOCUMENT",
    HELD_AGAIN,
    SPENT_AGAIN,
];

/// The counters of one cause: `(any, three or more, the tail accepted)`.
fn reach_of(cause: &str) -> Option<(&'static str, &'static str, &'static str)> {
    match cause {
        "codes_request_confirmed_late" => Some((CODES_REACH[4], CODES_REACH[5], CODES_REACH[8])),
        "ruling_not_accepted" => Some((CODES_REACH[6], CODES_REACH[7], CODES_REACH[9])),
        _ => None,
    }
}

// ─── the findings ─────────────────────────────────────────────────────────────────

/// A finding of the codes' part, known and not fixed (as [`super::person::PersonFinding`]).
pub struct CodesFinding {
    pub id: &'static str,
    pub condition: &'static str,
    pub admitted: &'static str,
    pub still_demanded: &'static str,
    pub reproduction: &'static str,
    pub note: &'static str,
}

pub const CODES_FINDINGS: &[CodesFinding] = &[
    CodesFinding {
        id: "CODES-1",
        condition: "a link fault alone writes OFFLINE_CODES_REQUEST_AMBIGUOUS and \
                    AUTO_REPLENISH_AMBIGUOUS as Critical: the link's log of the same step shows a \
                    codes request of that same register whose answer did not come back",
        admitted: "P6: these two rows of that register",
        still_demanded: "P6 for every other row, AUTO_REPLENISH_FORK_SUSPECTED included; all else",
        reproduction: "codes_1_a_lost_codes_answer_is_a_critical_row",
        note: "Who reads the severity: the problem journal takes WARNING, ERROR and CRITICAL alike \
               (problems/journal.rs); the maintenance page shows the register's newest CRITICAL row \
               (admin_ui/maintenance.rs, last_critical). Nothing found that stops or blocks on it.",
    },
    CodesFinding {
        id: "CODES-2",
        condition: "the process died at a codes request of the register that the server took, and \
                    the server has accepted no document of the register since",
        admitted: "P4, P5, P6, P9 and P2's end for that register",
        still_demanded: "P1, P2 after every step, P3, P7, P8, P10, P11; everything for the other \
                         registers; WORKING after the remedy where there is one: an online receipt \
                         held for the chain is ruled mac-reseed (person::REMEDIES), and from the \
                         ruling on everything is asked of the register again",
        reproduction: "codes_2_a_kill_at_a_taken_codes_request_blocks_the_register, \
                       codes_2_a_kill_at_a_taken_codes_request_holds_the_offline_tail",
        note: "The ledger holds only AUTO_REPLENISH_ATTEMPT: nothing explains the server's tip. The \
               link up at the start: BLOCKED (TIP_GUARD_STALE_LEDGER) — no document, no ruling, no \
               adoption, and nothing the product offers brings it back. The link down, then an \
               offline receipt: the session's BEGIN is held for the chain and mac-reseed is not \
               defined for an offline document; the only way out cancels the customer's receipt \
               and gives up the next sale too. The request's hash is known before the call \
               (offline_code_replenish::replenish_signed_by builds the XML, then sends), so a row \
               written before the send could carry it. `prro admin request-offline-codes` calls the \
               same function and has the same hole, without even the AUTO_REPLENISH_ATTEMPT row.",
    },
    CodesFinding {
        id: "CODES-3",
        condition: "the register has online documents in KVT1 that the server holds, the server's \
                    latest check is a codes request (so it took no document since), and nothing else \
                    keeps the register from WORKING",
        admitted: "P5 and P9 in the settle, for that register: after G4_WAIT rounds the lane makes \
                   ONE sale on it (counted); and a SECOND one (counted apart) when the whole \
                   condition holds again behind another request, which the server took after the \
                   first sale. The same request again, or a third time, is red",
        still_demanded: "WORKING after the sale, and every other property throughout",
        reproduction: "codes_3_a_codes_request_shuts_the_confirmation_of_a_kvt1_receipt",
        note: "The request need not be lost: an ordinary granted one does it. The check has no id of \
               a document of ours, so the confirmation is KVT2_CONFIRM_STRUCTURAL_DRIFT on every \
               tick and the chain proof, which would hold, is never asked. A receipt so resting \
               refuses the shift's Z (503 Z_QUIESCENCE_PENDING), after a restart too. The five-tick \
               bound never fires here, for a SHIFT_OPEN of the current shift either: it counts \
               only SupersededHeld ticks, and these are errors. A newer accepted document cures \
               it, a service cash-in too (a_codes_request_over_a_kvt1_document_is_cured_by_a_cash_in) \
               — unless the next codes request comes before the pass that confirms: the document \
               also lifts the stop of that request \
               (a_cure_sale_followed_by_a_codes_request_needs_a_second_one). In production the \
               request is not made in the sale's flow: only the probe loop's tick asks (60 s, \
               config/mod.rs:779), when its look for codes is due (runtime/supervisor.rs:2563; every \
               300 s, config/mod.rs:648), and the confirming pass runs every 60 s \
               (config/mod.rs:903). So the confirmation normally comes first; the request does only \
               when its look falls between the sale and the next confirming pass. (The lane looks \
               for codes far more often.)",
    },
    CodesFinding {
        id: "CODES-4",
        condition: "the register's held document is online, not a shift document, and not at the \
                    server; the server's latest check is a codes request of that register whose \
                    answer the link dropped; no resend of the document is inside its window",
        admitted: "P5 in the settle, for that register: after G4_WAIT rounds the person gives ONE \
                   truthful `not accepted` over that hold (person::REMEDIES; the receipt given up is \
                   counted). A ruling refused is red, not tried again",
        still_demanded: "WORKING after the ruling, and every other property throughout",
        reproduction: "codes_4_a_receipt_held_behind_our_own_lost_codes_request",
        note: "The receipt was signed on the old seed over a half-open link (settle_before_document \
               cannot ask and never refuses the document) and never arrived. The request's hash is in \
               OFFLINE_CODES_REQUEST_AMBIGUOUS, but the held probe answers PeerHoldsOther and the \
               hold waits for a person; retry-delivery is refused \
               DELIVERY_RETRY_CHAIN_POSITION_UNKNOWN, mac-reseed is for a -12 hold only. The way out \
               is proven by a_receipt_held_behind_our_own_lost_codes_request_is_ruled_not_accepted: \
               the ruling moves no seed (the receipt was never SENT); the next receipt's \
               settle_before_document moves it to the request's hash.",
    },
    CodesFinding {
        id: "CODES-5",
        condition: "the lane's own kill fired while the POS request ran; the link's log shows that \
                    the killed call was that register's latest-check question and that the request \
                    made no send; the register had earlier made a codes request that got no answer, \
                    by either road: (1) the link lost the answer, the server took the request or may \
                    have taken it; (2) the request never left, its connection could not be opened",
        admitted: "P6: ONE INBOX_REAPER_NO_DOC_TERMINALISED row, of that request, doc_state null",
        still_demanded: "P6 for a second such row and for any other request's; every replay of the \
                         key answers 422 INBOX_REJECTED; the next request is judged as any",
        reproduction: "codes_5_a_kill_at_the_question_before_a_document_is_a_critical_row, \
                       codes_5_a_kill_at_the_question_after_a_request_that_never_left_is_a_critical_row",
        note: "THE MASK GOES, both roads of it, when bd PRRO_GATE-dc34 merges. Road (2) differs only \
               in the way to the question: the gateway records a request that never left as a lost \
               answer (offline_code_replenish.rs:1320-1360, tracked apart). What the row starts: \
               the problem journal records its event type as OUR defect (problems::classify, the \
               default arm) with no register named (the payload carries none), and a new such \
               problem wakes the telemetry report (problems/journal.rs, tick); the maintenance \
               page does not show it (its entity is the request); the node's mode is not touched \
               (inbox_reaper::apply_reap writes the inbox status and the row). The question is asked at \
               write_path/inline.rs:1503, the inbox row goes NEW -> PROCESSING only after it, at \
               write_path/stage_acquire.rs:275, so a kill there leaves it NEW.",
    },
    CodesFinding {
        id: "REST-1",
        condition: "a person ruled `not accepted, deliver the rest` over a document the server \
                    holds, the gateway stored it, and the kept tail was delivered as it was signed",
        admitted: "P1: one ChainBreak per such ruling, of a document of the ruling's kept_tail whose \
                   previous hash is the ruled-out document's, while the server holds that document",
        still_demanded: "every other violation, of that register too; the rest as for every \
                         untruthful ruling (the register is misled)",
        reproduction: "rest_1_deliver_the_rest_over_a_receipt_the_tax_service_holds",
        note: "The drain's look proves the ruling untrue (the latest check IS the ruled-out \
               document) and sends the tail as it is, but writes nothing: in the end the ruled-out \
               receipt rests REQUIRES_MANUAL_RECONCILIATION with chain_superseded_at set and no \
               server number, and no row says that the tax service's latest check was it.",
    },
];

// ─── the case's part ──────────────────────────────────────────────────────────────

/// One register's offline codes as the GATEWAY keeps them, mirrored step for step:
/// - an answer (`offline_sessions::insert_dps_codes_tx`): `INSERT OR IGNORE` against the unique
///   `(fiscal_number, dps_code)` — a code the register has a row of, USED OR NOT, is skipped (never
///   made free again); any other is a new row;
/// - an adoption (`adopt::drop_unused_offline_codes_tx`): the rows no document took are DELETED, so
///   the next answer brings the same codes back as new rows;
/// - a code is taken by the document that carries it (`offline_sessions::acquire_code_tx`) and stays
///   taken whatever becomes of the document, a cancelled one included;
/// - what it counts as free (`auto_replenish::free_codes`): the rows no document took.
#[derive(Default)]
struct Held {
    rows: HashSet<String>,
    /// Every code that ever came to the register.
    came: HashSet<String>,
    /// The codes its documents carried when last looked at.
    used: HashSet<String>,
}

impl Held {
    /// An answer came back: `(new rows, codes skipped)`.
    fn store(&mut self, codes: &[String]) -> (usize, usize) {
        self.came.extend(codes.iter().cloned());
        let new = (codes.iter())
            .filter(|c| self.rows.insert((*c).clone()))
            .count();
        (new, codes.len() - new)
    }

    /// The codes no document took (`used`: the documents' codes).
    fn free(&self, used: &HashSet<String>) -> HashSet<String> {
        self.rows.difference(used).cloned().collect()
    }

    /// An adoption: how many it drops.
    fn drop_free(&mut self, used: &HashSet<String>) -> usize {
        let had = self.rows.len();
        self.rows.retain(|c| used.contains(c));
        had - self.rows.len()
    }
}

/// The codes' part of a case's state.
#[derive(Default)]
pub struct Codes {
    /// The registers' offline codes, by register.
    held: HashMap<usize, Held>,
    /// Every document's hash when last looked at.
    hashes: HashMap<String, String>,
    /// The documents whose bytes left: the digest of the stored signed file.
    left: HashMap<String, [u8; 32]>,
    /// The audit row P11 has read up to.
    mark: i64,
    /// The re-chained documents not yet seen accepted, and the cause.
    rechained: BTreeMap<String, String>,
    /// CODES-2: the register, and how many documents the server had of it.
    unexplained: HashMap<usize, usize>,
    /// CODES-3: the sales the settle made, by register.
    cure_sales: HashMap<usize, Vec<CureSale>>,
    /// CODES-4: the hashes of the requests the server took whose answer the link dropped.
    answer_lost: HashSet<[u8; 32]>,
    /// CODES-5: the registers whose codes request, taken or perhaps taken, lost its answer.
    maybe_taken: HashSet<usize>,
    /// CODES-5, the second road: the registers whose codes request never left.
    never_left: HashSet<usize>,
    /// CODES-5: did the request just sent die at its question, and the HTTP status it answered.
    died_at_the_question: bool,
    status: Option<u16>,
    /// CODES-5: the keys of the requests that died so, and whether the one row was admitted.
    dead_requests: HashMap<String, bool>,
    /// REST-1: the stored rulings "deliver the rest" over a document the server held.
    overruled: Vec<Overruled>,
}

/// A codes request the server took: its content's hash, and which one of the register's it was.
#[derive(Debug, Clone, Copy)]
struct Request {
    hash: [u8; 32],
    number: u64,
}

/// One sale of CODES-3's cure: the request it was made behind, and whether the server took it (it
/// was the latest check right after).
#[derive(Debug)]
struct CureSale {
    behind: Request,
    sale_was_the_latest: bool,
}

/// An untruthful "not accepted — deliver the rest" the gateway stored (REST-1).
struct Overruled {
    fn_id: String,
    /// The document ruled out, and its hash.
    document_id: String,
    hash: String,
    /// `kept_tail` of the ruling's own `OPERATOR_COMPLETION` row.
    kept_tail: HashSet<String>,
    /// Its broken link was admitted (counted once).
    seen: bool,
}

impl Case {
    fn reg_of(&self, fn_id: &str) -> Option<usize> {
        self.lane.registers.iter().position(|r| r.fn_id == fn_id)
    }

    /// CODES-2 on register `reg` (see [`CODES_FINDINGS`]).
    pub(super) fn tip_unexplained(&self, reg: usize) -> bool {
        self.codes.unexplained.get(&reg).is_some_and(|had| {
            let peer = self.lane.link.peer(&self.lane.registers[reg].fn_id);
            peer.wire_issues().len() == *had
        })
    }

    /// CODES-2 with a way out: an online receipt is held for the chain, and the `mac-reseed`
    /// ruling is defined for it. (A shift document has none, an offline document has none.)
    pub(super) async fn freed_by_a_reseed(&self, reg: usize) -> bool {
        let hold = active_hold(self.lane.db(), &self.lane.registers[reg].fn_id).await;
        self.tip_unexplained(reg)
            && hold.is_some_and(|h| {
                h.online && !is_shift_doc(&h.doc_type) && h.doc_type != "OFFLINE_SESSION_END"
            })
    }

    /// The reseed was done: CODES-2 is over, every property is asked of the register again.
    pub(super) fn the_tip_is_explained(&mut self, reg: usize) {
        self.codes.unexplained.remove(&reg);
    }

    /// The step's requests for codes: the reach counters, CODES-2's registers.
    pub(super) fn look_at_codes_calls(&mut self, calls: &[CodesCall]) {
        for c in calls {
            self.reach.insert(REQUEST_MADE);
            let fate = match (c.fate, c.refused) {
                (_, Some(code)) => format!("refused {code}"),
                (Fate::Served, None) => "served".into(),
                (fate, None) => format!("{fate:?}, taken: {}", c.reached),
            };
            self.note(format!("a codes request of {}: {fate}", c.fn_id));
            self.person.count(format!("codes request: {fate}"));
            if c.taken_unanswered() {
                self.reach.insert(ANSWER_LOST);
                if c.fate == Fate::Unanswered {
                    self.codes.answer_lost.extend(c.hash);
                }
            }
            if c.refused.is_none() && matches!(c.fate, Fate::Unanswered | Fate::Dropped) {
                self.codes.maybe_taken.extend(self.reg_of(&c.fn_id));
            }
            if c.fate == Fate::NeverLeft {
                self.codes.never_left.extend(self.reg_of(&c.fn_id));
            }
            if c.refused == Some(-16) {
                self.reach.insert(SESSION_OPEN_REFUSAL);
            }
            if c.fate == Fate::Killed && c.taken_unanswered() {
                let had = self.lane.link.peer(&c.fn_id).wire_issues().len();
                if let Some(reg) = self.reg_of(&c.fn_id) {
                    self.codes.unexplained.insert(reg, had);
                    self.findings.insert("CODES-2");
                }
            }
        }
    }

    /// CODES-5's condition (see [`CODES_FINDINGS`]) on the request just sent, from the link's log
    /// (`before`: its length when the request was sent) and the lane's record of lost answers.
    pub(super) fn look_at_the_death(
        &mut self,
        reg: usize,
        answer: Option<&gateway::Answer>,
        before: usize,
    ) {
        self.codes.status = answer.map(|a| a.status);
        let fn_id = &self.lane.registers[reg].fn_id;
        let events = self.lane.link.events_after(before);
        let its: Vec<&LinkEvent> = events
            .iter()
            .filter(|e| e.phase.starts_with("pos:"))
            .collect();
        let lost = self.codes.maybe_taken.contains(&reg);
        self.codes.died_at_the_question = answer.is_none()
            && (lost || self.codes.never_left.contains(&reg))
            && its.iter().all(|e| e.kind != CallKind::Send)
            && its.last().is_some_and(|e| {
                e.fate == Fate::Killed
                    && e.kind == CallKind::LastChk
                    && e.fn_id.as_ref() == Some(fn_id)
            });
        if self.codes.died_at_the_question {
            self.person.count(if lost {
                "CODES-5: died at the question, a codes answer lost"
            } else {
                "CODES-5: died at the question, the codes request never left"
            });
        }
    }

    /// The request just sent has key `idem`: if it died at the question, it is remembered.
    pub(super) fn died_before_its_document(&mut self, idem: &str) {
        if std::mem::take(&mut self.codes.died_at_the_question) {
            self.codes
                .dead_requests
                .entry(idem.to_string())
                .or_insert(false);
        }
    }

    /// A LANE CORRECTION to P4, under CODES-5's condition: a process the lane killed is not a
    /// refusal to sell. That one unanswered request only.
    pub(super) fn the_lane_killed_it(&mut self, idem: &str, ans: &Ans) -> bool {
        let killed = matches!(ans, Ans::NoAnswer) && self.codes.dead_requests.contains_key(idem);
        if killed {
            self.person
                .count("lane correction: P4 excused a request the lane killed before its document");
        }
        killed
    }

    /// The correction's price: every replay of such a request's key answers the refusal by name.
    pub(super) fn p3_a_dead_request_is_refused_by_name(&self, idem: &str, ans: &Ans) {
        if !self.codes.dead_requests.contains_key(idem) {
            return;
        }
        let named = matches!(ans, Ans::Refused(code) if code == "INBOX_REJECTED");
        if !named || self.codes.status != Some(422) {
            self.fail(
                "P3 (an answer is the truth)",
                format!(
                    "{idem} died before its document; its replay answered {:?} {ans:?}, not 422 \
                     INBOX_REJECTED",
                    self.codes.status
                ),
            );
        }
    }

    /// CODES-5: is `payload` the one row admitted, of a request that died at the question? (The
    /// inbox only names the request the row is about.)
    async fn the_row_of_a_dead_request(&mut self, payload: &str) -> bool {
        let p: serde_json::Value = serde_json::from_str(payload).unwrap_or_default();
        let idem: Option<String> = sqlx::query_scalar(
            "SELECT idempotency_key FROM ingress_inbox WHERE lower(hex(request_id)) = ?",
        )
        .bind(p["request_id"].as_str().unwrap_or_default())
        .fetch_optional(self.lane.db())
        .await
        .unwrap();
        let seen = idem.and_then(|i| self.codes.dead_requests.get_mut(&i));
        p.get("doc_state").is_some_and(|s| s.is_null())
            && seen.is_some_and(|seen| !std::mem::replace(seen, true))
    }

    /// CODES-1 and CODES-5: the Critical rows P6 admits, by `audit_id` (see [`CODES_FINDINGS`]).
    pub(super) async fn codes_rows_admitted(
        &mut self,
        rows: &[AuditRow],
        calls: &[CodesCall],
    ) -> HashSet<i64> {
        let mut admitted = HashSet::new();
        for (id, event, severity, payload, _) in rows {
            if severity == "CRITICAL"
                && event == "INBOX_REAPER_NO_DOC_TERMINALISED"
                && self.the_row_of_a_dead_request(payload).await
            {
                admitted.insert(*id);
                self.findings.insert("CODES-5");
                self.person.count("CODES-5: one row admitted");
                continue;
            }
            if severity != "CRITICAL"
                || !matches!(
                    event.as_str(),
                    "OFFLINE_CODES_REQUEST_AMBIGUOUS" | "AUTO_REPLENISH_AMBIGUOUS"
                )
            {
                continue;
            }
            let register: String =
                sqlx::query_scalar("SELECT entity_id FROM audit_log WHERE audit_id = ?")
                    .bind(id)
                    .fetch_one(self.lane.db())
                    .await
                    .unwrap();
            if calls
                .iter()
                .any(|c| c.fn_id == register && c.fate != Fate::Served)
            {
                admitted.insert(*id);
                self.findings.insert("CODES-1");
                self.person.count(format!("CODES-1 admitted: {event}"));
            }
        }
        admitted
    }

    /// CODES-3 on register `reg` (see [`CODES_FINDINGS`]): nothing keeps it from WORKING but online
    /// documents in `KVT1` that the server holds, and the server's latest check is a codes request
    /// (so the server took no document of the register since: a document would be the latest). Gives
    /// that request.
    async fn shut_behind_a_codes_request(&self, reg: usize) -> Option<Request> {
        let fn_id = &self.lane.registers[reg].fn_id;
        let peer = self.lane.link.peer(fn_id);
        let request = self.request_standing(reg)?;
        if self.working(reg).await.is_ok() {
            return None;
        }
        let holds: HashSet<String> = (peer.wire_issues().into_iter())
            .filter_map(|w| w.document_id)
            .collect();
        let resting: HashSet<String> = gateway::ledger(self.lane.db(), fn_id)
            .await
            .into_iter()
            .filter(|d| {
                d.state == "KVT1" && d.offline_code.is_none() && holds.contains(&d.document_id)
            })
            .map(|d| d.document_id)
            .collect();
        (!resting.is_empty() && self.working_but_for(reg, &resting).await.is_ok())
            .then_some(request)
    }

    /// The codes request that is the server's latest check of register `reg`, if one is.
    fn request_standing(&self, reg: usize) -> Option<Request> {
        let peer = self.lane.link.peer(&self.lane.registers[reg].fn_id);
        let check = peer.latest_check()?;
        // The id the server model mints for a request, counting them (`promote_code_request`).
        let number = check.id.strip_prefix("PEER-T112-")?.parse().ok()?;
        Some(Request {
            hash: content_hash(&check.data_sign)?,
            number,
        })
    }

    /// CODES-3's cure, in a settle that has had [`super::G4_WAIT`] rounds: one sale — and a second
    /// one when the first was accepted and the server took ANOTHER request after it. Everything is
    /// asked of the register after it as of any other; the same request again, or a third time, is
    /// red.
    pub(super) async fn one_sale_behind_a_codes_request(&mut self, rounds: usize) {
        if self.reads.is_some() || rounds < super::G4_WAIT {
            return;
        }
        for reg in 0..self.lane.registers.len() {
            if self.person.misled.contains(&reg) {
                continue;
            }
            let Some(request) = self.shut_behind_a_codes_request(reg).await else {
                continue;
            };
            let made = self.codes.cure_sales.entry(reg).or_default();
            let counter = match made.as_slice() {
                [] => "CODES-3: first cure sale in the settle",
                // The sale was the latest check when it was made, so a request that stands now and
                // that the server counted later was taken after it.
                [first]
                    if first.sale_was_the_latest
                        && request.hash != first.behind.hash
                        && request.number > first.behind.number =>
                {
                    "CODES-3: second cure sale in the settle"
                }
                made => {
                    let made = format!("{made:?}");
                    self.fail(
                        "P9 (every stop that needs a person has a remedy that works)",
                        format!(
                            "CODES-3 on r{reg} again behind {request:?}, the sales made: {made}"
                        ),
                    );
                }
            };
            self.findings.insert("CODES-3");
            self.person.count(counter);
            self.note(format!("CODES-3 on r{reg}: one sale, behind {request:?}"));
            let gaps_before = self.all_gaps().await;
            self.request(reg, "SELL", gateway::CASH_SALE).await;
            let idx = self.w.reqs.len() - 1;
            let sale_was_the_latest = {
                let peer = self.lane.link.peer(&self.lane.registers[reg].fn_id);
                let newest = peer.wire_issues().pop().and_then(|w| w.document_id);
                self.request_standing(reg).is_none()
                    && matches!(&self.w.reqs[idx].ans, Ans::Done { doc, .. } if Some(doc) == newest.as_ref())
            };
            (self.codes.cure_sales.entry(reg).or_default()).push(CureSale {
                behind: request,
                sale_was_the_latest,
            });
            self.p3_answer_is_the_truth(idx, None).await;
            self.after_step(&gaps_before).await;
        }
    }

    /// CODES-4 on register `reg` (see [`CODES_FINDINGS`]). What the server took and what its latest
    /// check is: the simulated server's word, never the gateway's; the lost answer: the link's.
    pub(super) async fn held_behind_our_request(&self, reg: usize) -> bool {
        let fn_id = &self.lane.registers[reg].fn_id;
        let Some(hold) = active_hold(self.lane.db(), fn_id).await else {
            return false;
        };
        let peer = self.lane.link.peer(fn_id);
        let taken =
            (peer.wire_issues().iter()).any(|w| w.document_id.as_ref() == Some(&hold.document_id));
        let ours_is_the_latest = peer
            .latest_check()
            .and_then(|c| content_hash(&c.data_sign))
            .is_some_and(|h| self.codes.answer_lost.contains(&h));
        hold.online
            && !is_shift_doc(&hold.doc_type)
            && !hold.doc_type.starts_with("OFFLINE_SESSION")
            && !taken
            && ours_is_the_latest
            && !self.a_resend_may_be_on_its_way(&hold.document_id).await
    }

    /// The document was sent again less than the resend's gap ago: the product refuses "not
    /// accepted" until the gap is over (`operator_completion`, `ResendInFlight`).
    async fn a_resend_may_be_on_its_way(&self, document_id: &str) -> bool {
        let (sends, age): (i64, Option<i64>) = sqlx::query_as(
            "SELECT COUNT(*), CAST(MIN((julianday('now') \
                      - julianday(COALESCE(wire_call_started_at, started_at))) * 86400) AS INTEGER) \
             FROM transport_trace WHERE lower(hex(document_id)) = ? AND is_probe = 0",
        )
        .bind(document_id)
        .fetch_one(self.lane.db())
        .await
        .unwrap();
        sends >= 2 && age.is_some_and(|a| a < HELD_RESEND_MIN_GAP_SECS)
    }

    /// The gateway stored an untruthful "deliver the rest" over `document_id`: REST-1's register.
    /// `window`: the press's audit rows.
    pub(super) async fn overruled(&mut self, reg: usize, document_id: &str, window: (i64, i64)) {
        let fn_id = self.lane.registers[reg].fn_id.clone();
        let row: Option<String> = sqlx::query_scalar(
            "SELECT event_payload_json FROM audit_log WHERE audit_id > ? AND audit_id <= ? \
               AND event_type = 'OPERATOR_COMPLETION' ORDER BY audit_id DESC LIMIT 1",
        )
        .bind(window.0)
        .bind(window.1)
        .fetch_optional(self.lane.db())
        .await
        .unwrap();
        let p: serde_json::Value = row
            .and_then(|r| serde_json::from_str(&r).ok())
            .unwrap_or_default();
        let kept_tail = (p["kept_tail"].as_array().into_iter().flatten())
            .filter_map(|d| d["doc"].as_str().map(String::from))
            .collect();
        let hash = gateway::ledger(self.lane.db(), &fn_id)
            .await
            .into_iter()
            .find(|d| d.document_id == document_id)
            .and_then(|d| d.hash)
            .map(|h| h.iter().map(|b| format!("{b:02x}")).collect::<String>())
            .unwrap_or_default();
        self.codes.overruled.push(Overruled {
            fn_id,
            document_id: document_id.to_string(),
            hash,
            kept_tail,
            seen: false,
        });
    }

    /// `violations` less what REST-1 admits (see [`CODES_FINDINGS`]): for each such ruling ONE
    /// broken link, of a document of its kept tail, to the document it ruled out, which the server
    /// holds.
    pub(super) async fn less_the_overruled(
        &mut self,
        violations: Vec<Violation>,
    ) -> Vec<Violation> {
        let mut used = HashSet::new();
        let mut left = Vec::new();
        for v in violations {
            let Violation::ChainBreak {
                fiscal_number,
                lnd,
                found_hex,
                ..
            } = &v
            else {
                left.push(v);
                continue;
            };
            let broken = gateway::ledger(self.lane.db(), fiscal_number)
                .await
                .into_iter()
                .find(|d| d.lnd == *lnd)
                .map(|d| d.document_id)
                .unwrap_or_default();
            let ruling = self.codes.overruled.iter().position(|o| {
                &o.fn_id == fiscal_number
                    && &o.hash == found_hex
                    && o.kept_tail.contains(&broken)
                    && (self.lane.link.peer(fiscal_number).wire_issues().iter())
                        .any(|w| w.document_id.as_ref() == Some(&o.document_id))
            });
            match ruling {
                Some(i) if used.insert(i) => {
                    self.findings.insert("REST-1");
                    if !std::mem::replace(&mut self.codes.overruled[i].seen, true) {
                        self.person.count("REST-1: one broken link admitted");
                    }
                }
                _ => left.push(v),
            }
        }
        left
    }

    /// The register a Critical row is about, when it is one under CODES-2.
    pub(super) async fn rows_of_unexplained_tips(&self, rows: &[AuditRow]) -> HashSet<i64> {
        let mut admitted = HashSet::new();
        if self.codes.unexplained.is_empty() {
            return admitted;
        }
        for (id, _, severity, payload, _) in rows {
            if severity != "CRITICAL" {
                continue;
            }
            let entity: String =
                sqlx::query_scalar("SELECT entity_id FROM audit_log WHERE audit_id = ?")
                    .bind(id)
                    .fetch_one(self.lane.db())
                    .await
                    .unwrap();
            let about = self
                .lane
                .registers
                .iter()
                .position(|r| r.fn_id == entity || payload.contains(&r.fn_id));
            if about.is_some_and(|reg| self.tip_unexplained(reg)) {
                admitted.insert(*id);
            }
        }
        admitted
    }

    /// P4's documented refusals of a pool too short for the receipt: the three codes, each only
    /// with as few free codes as its own rule says (`inline::enforce_offline_close_reserve`,
    /// `ensure_offline_session_begin`, `auto_entry`).
    pub(super) async fn the_pool_is_short(&mut self, reg: usize, code: &str) -> bool {
        let fn_id = self.lane.registers[reg].fn_id.clone();
        let (free, begin): (i64, bool) = sqlx::query_as(
            "SELECT (SELECT COUNT(*) FROM offline_codes \
                      WHERE fiscal_number = ?1 AND consumed_at IS NULL), \
                    EXISTS (SELECT 1 FROM fiscal_documents fd \
                            JOIN offline_sessions s \
                              ON s.offline_session_id = fd.offline_session_id \
                            WHERE s.fiscal_number = ?1 AND s.state = 'OPEN' \
                              AND fd.doc_type = 'OFFLINE_SESSION_BEGIN' \
                              AND fd.state IN ('OFFLINE_LOCAL_ACK', 'SENDING', 'SENT', 'KVT1', \
                                               'KVT2', 'ACK'))",
        )
        .bind(&fn_id)
        .fetch_one(self.lane.db())
        .await
        .unwrap();
        let short = match code {
            // The receipt's own code, the BEGIN's if this session has none, the Z's, and the BEGIN's
            // of a next session.
            "OFFLINE_CODE_RESERVE_HELD" => free < 1 + i64::from(!begin) + 1 + 1,
            "OFFLINE_SESSION_BEGIN_PENDING" => free == 0 && !begin,
            "DPS_UNREACHABLE" => free == 0,
            _ => false,
        };
        if short {
            if begin {
                self.reach.insert(POOL_SHORT);
            }
            self.person.count(format!("the pool short: {code}"));
        }
        short
    }

    /// P10 (see the module docs).
    pub(super) async fn p10_codes(&mut self, rows: &[AuditRow], calls: &[CodesCall]) {
        if self.reads.is_some() {
            return;
        }
        if let Some(c) = calls.iter().find(|c| c.shift_state != "OPENED") {
            self.fail(P10, format!("asked with the shift not OPENED: {c:?}"));
        }
        for reg in 0..self.lane.registers.len() {
            let fn_id = self.lane.registers[reg].fn_id.clone();
            let docs = gateway::ledger(self.lane.db(), &fn_id).await;
            let used: HashSet<String> =
                docs.iter().filter_map(|d| d.offline_code.clone()).collect();
            let mut held = self.codes.held.remove(&reg).unwrap_or_default();
            self.follow_the_codes(&fn_id, &mut held, &used, &docs, rows, calls);
            let mut issued: HashMap<&String, &gateway::LedgerDoc> = HashMap::new();
            for d in &docs {
                let Some(code) = &d.offline_code else {
                    continue;
                };
                if !held.came.contains(code) {
                    self.fail(
                        P10,
                        format!("{fn_id}: a code the server never gave the register: {d:?}"),
                    );
                }
                if not_issued(&d.state) {
                    continue;
                }
                if let Some(other) = issued.insert(code, d) {
                    self.fail(
                        P10,
                        format!("{fn_id}: one code in two issued documents: {other:?}, {d:?}"),
                    );
                }
            }
            let table: Vec<(String, bool)> = sqlx::query_as(
                "SELECT COALESCE(dps_code, ''), consumed_at IS NULL FROM offline_codes \
                 WHERE fiscal_number = ?",
            )
            .bind(&fn_id)
            .fetch_all(self.lane.db())
            .await
            .unwrap();
            let free: HashSet<String> = (table.iter())
                .filter(|(_, free)| *free)
                .map(|(code, _)| code.clone())
                .collect();
            let want = held.free(&used);
            if free != want || table.len() != held.rows.len() {
                self.fail(
                    P10,
                    format!(
                        "{fn_id}: {} codes in the gateway's table, {} free; by the answers, the \
                         documents and the adoptions {} and {}; free and should not be: {:?}; \
                         should be free and are not: {:?}",
                        table.len(),
                        free.len(),
                        held.rows.len(),
                        want.len(),
                        free.difference(&want).collect::<Vec<_>>(),
                        want.difference(&free).collect::<Vec<_>>(),
                    ),
                );
            }
            held.used = used;
            self.codes.held.insert(reg, held);
            let peer = self.lane.link.peer(&fn_id);
            if let Some(code) = free.intersection(&peer.used_codes()).next() {
                self.fail(
                    P10,
                    format!("{fn_id}: free here, and the server saw it used: {code}"),
                );
            }
            let gave: HashSet<String> = peer.issued_codes().into_iter().collect();
            if gave.len() != peer.issued_codes().len() {
                self.fail(P10, format!("{fn_id}: the server gave one code twice"));
            }
            if let Some(code) = peer.used_codes().iter().find(|c| !gave.contains(*c)) {
                self.fail(
                    P10,
                    format!("{fn_id}: the server took a code it never gave: {code}"),
                );
            }
        }
    }

    /// The step's answers and adoptions, in the order the gateway recorded them, over the
    /// register's codes ([`Held`]); what the gateway says of each is compared. `used`: the codes its
    /// documents carry now (`held.used`: carried before the step).
    fn follow_the_codes(
        &mut self,
        fn_id: &str,
        held: &mut Held,
        used: &HashSet<String>,
        docs: &[gateway::LedgerDoc],
        rows: &[AuditRow],
        calls: &[CodesCall],
    ) {
        let mut answers = calls.iter().filter(|c| c.fn_id == fn_id && c.answered());
        let mut stored = false;
        for (_, event, _, payload, _) in rows {
            let p: serde_json::Value = serde_json::from_str(payload).unwrap_or_default();
            match event.as_str() {
                "OFFLINE_CODES_RECEIVED" if p["fiscal_number"].as_str() == Some(fn_id) => {
                    let Some(call) = answers.next() else {
                        self.fail(P10, format!("codes stored, and no answer came: {payload}"));
                    };
                    let again = |c: &&String| held.rows.contains(*c);
                    let spent = (call.codes.iter().filter(again))
                        .filter(|c| held.used.contains(*c))
                        .count();
                    let free = (call.codes.iter().filter(again))
                        .filter(|c| !used.contains(*c))
                        .count();
                    if free > 0 {
                        self.reach.insert(HELD_AGAIN);
                    }
                    if spent > 0 {
                        self.reach.insert(SPENT_AGAIN);
                    }
                    let (new, skipped) = held.store(&call.codes);
                    if spent > 0 && new == 0 {
                        self.person
                            .count("an answer brought no new code, spent ones among it");
                    }
                    let says = ["codes_received", "inserted", "deduped"].map(|k| p[k].as_u64());
                    let want = [call.codes.len(), new, skipped].map(|n| Some(n as u64));
                    if says != want {
                        self.fail(
                            P10,
                            format!("received, inserted, deduped: {want:?}, the row: {payload}"),
                        );
                    }
                    stored = true;
                }
                // Written right after the codes are stored, by the same tick (no register in it).
                "AUTO_REPLENISH_GRANTED" if std::mem::take(&mut stored) => {
                    let says = p["free"].as_u64().unwrap_or(u64::MAX) as usize;
                    let (least, most) = (held.free(used).len(), held.free(&held.used).len());
                    if !(least..=most).contains(&says) {
                        self.fail(
                            P10,
                            format!("{fn_id}: {least}..={most} codes are free, the row: {payload}"),
                        );
                    }
                }
                "REGISTER_ADOPTED_FROM_TAX_SERVICE" if payload.contains(fn_id) => {
                    // Only a RE-adoption drops them (`adopt`, `facts.history`): a register that
                    // never issued a document keeps what it holds.
                    let says = p["offline_codes_dropped"]["count"].as_u64();
                    let want = (docs.iter().any(|d| !not_issued(&d.state)))
                        .then(|| held.drop_free(used) as u64);
                    if says != want {
                        self.fail(
                            P10,
                            format!("{fn_id}: an adoption drops {want:?} codes, not {says:?}"),
                        );
                    }
                }
                _ => {}
            }
        }
        if let Some(call) = answers.next() {
            self.fail(P10, format!("an answer came and was not stored: {call:?}"));
        }
    }

    /// The stored signed file's digest.
    async fn signed_file(&self, document_id: &str) -> [u8; 32] {
        let content: Vec<u8> = sqlx::query_scalar(
            "SELECT content FROM document_files WHERE lower(hex(document_id)) = ? \
               AND kind = 'SIGNED_XML'",
        )
        .bind(document_id)
        .fetch_optional(self.lane.db())
        .await
        .unwrap()
        .unwrap_or_default();
        Sha256::digest(&content).into()
    }

    /// P11 (see the module docs), over what happened since it last looked. `round`: the link's
    /// events of the round just made.
    pub(super) async fn p11_printed_hashes(&mut self, round: &[LinkEvent]) {
        if self.reads.is_some() {
            return;
        }
        let rows: Vec<(i64, String)> = sqlx::query_as(
            "SELECT audit_id, COALESCE(event_payload_json, '') FROM audit_log \
             WHERE audit_id > ? AND event_type = 'OFFLINE_TAIL_RECHAINED' ORDER BY audit_id",
        )
        .bind(self.codes.mark)
        .fetch_all(self.lane.db())
        .await
        .unwrap();
        let docs: Vec<(String, String, String, String, bool)> = sqlx::query_as(
            "SELECT lower(hex(fd.document_id)), lower(hex(fd.unsigned_xml_sha256)), fd.state, \
                    fd.doc_type, \
                    EXISTS (SELECT 1 FROM delivery_reservation r \
                            WHERE r.document_id = fd.document_id AND r.call_started_at IS NOT NULL) \
             FROM fiscal_documents fd WHERE fd.unsigned_xml_sha256 IS NOT NULL",
        )
        .fetch_all(self.lane.db())
        .await
        .unwrap();
        for (id, payload) in &rows {
            self.codes.mark = *id;
            self.a_rechain_row(payload);
        }
        if !rows.is_empty()
            && round
                .iter()
                .any(|e| e.fate == Fate::Killed && matches!(e.phase, "probe" | "drain"))
        {
            self.reach.insert(KILL_IN_RECHAIN);
        }
        if !rows.is_empty() {
            for (id, was) in self.codes.left.clone() {
                if self.signed_file(&id).await != was {
                    self.fail(
                        P11,
                        format!("the bytes of {id} had left, and its stored file changed"),
                    );
                }
            }
        }
        for (id, hash, state, doc_type, left) in docs {
            if let Some(known) = self.codes.hashes.get(&id) {
                if known != &hash {
                    self.fail(
                        P11,
                        format!(
                            "{doc_type} {id} ({state}): its hash went {known} -> {hash}, and no \
                             OFFLINE_TAIL_RECHAINED row says so"
                        ),
                    );
                }
            }
            if left && !self.codes.left.contains_key(&id) {
                let file = self.signed_file(&id).await;
                self.codes.left.insert(id.clone(), file);
            }
            if state == "ACK" {
                if let Some(cause) = self.codes.rechained.remove(&id) {
                    if let Some((_, _, accepted)) = reach_of(&cause) {
                        self.reach.insert(accepted);
                    }
                    if doc_type == "Z_REPORT" && cause == "ruling_not_accepted" {
                        self.reach.insert(KEPT_Z);
                    }
                }
            }
            self.codes.hashes.insert(id, hash);
        }
    }

    /// One `OFFLINE_TAIL_RECHAINED` row: what it says is applied to the hashes known.
    fn a_rechain_row(&mut self, payload: &str) {
        let p: serde_json::Value = serde_json::from_str(payload).unwrap_or_default();
        let text = |v: &serde_json::Value| v.as_str().unwrap_or_default().to_string();
        let cause = text(&p["cause"]);
        let documents = p["documents"].as_array().cloned().unwrap_or_default();
        if documents.is_empty() || p["count"].as_u64() != Some(documents.len() as u64) {
            self.fail(
                P11,
                format!("the row's count is not its documents: {payload}"),
            );
        }
        let Some((any, three, _)) = reach_of(&cause) else {
            self.fail(P11, format!("a cause the lane does not know: {payload}"));
        };
        self.reach.insert(any);
        if documents.len() >= 3 {
            self.reach.insert(three);
        }
        self.person.count(format!("re-chain, {cause}"));
        let mut named = HashSet::new();
        for d in &documents {
            let (id, old, new) = (
                text(&d["document_id"]),
                text(&d["printed_sha256"]),
                text(&d["new_sha256"]),
            );
            if !named.insert(id.clone()) {
                self.fail(P11, format!("{id} is twice in one row: {payload}"));
            }
            if let Some(known) = self.codes.hashes.get(&id) {
                if known != &old {
                    self.fail(
                        P11,
                        format!("{id}: the row's old hash is {old}, it was {known}"),
                    );
                }
            }
            let delivered =
                hash32(&old).is_some_and(|h| self.lane.link.attempts(&h).delivered_or_lost > 0);
            if delivered || self.codes.left.contains_key(&id) {
                self.fail(
                    P11,
                    format!("{id}: its bytes had left, and it was re-chained: {payload}"),
                );
            }
            self.codes.hashes.insert(id.clone(), new);
            self.codes.rechained.insert(id, cause.clone());
        }
    }

    /// The first look, over the prefix's documents.
    pub(super) async fn codes_begin(&mut self) {
        self.codes.mark = self.audit_mark;
        let calls = self.lane.link.take_codes_calls();
        self.look_at_codes_calls(&calls);
        // The codes the register began with, and those of the prefix's answers.
        for reg in 0..self.lane.registers.len() {
            let came = (self.lane.link).codes_arrived(&self.lane.registers[reg].fn_id);
            self.codes.held.entry(reg).or_default().store(&came);
        }
        self.p11_printed_hashes(&[]).await;
    }
}

const P10: &str = "P10 (codes: given by the server, each used once)";
const P11: &str = "P11 (a printed hash changes only by a recorded re-chain)";

fn hash32(hex: &str) -> Option<[u8; 32]> {
    if hex.len() != 64 {
        return None;
    }
    let bytes: Result<Vec<u8>, _> = (0..32)
        .map(|i| u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16))
        .collect();
    bytes.ok()?.try_into().ok()
}
