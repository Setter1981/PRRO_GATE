//! The offline codes in the link lane (bd `PRRO_GATE-1v1`, step 5): the small pools and the
//! automatic request for more ([`Op::Codes`], [`gateway::Pool`]), the faults on that request
//! ([`Op::OnCodes`]), the re-chain of the undelivered offline tail by each of its three causes, and
//! the properties P10 and P11.
//!
//! **P10 — codes** ([`Case::p10_codes`], after every step): a code is in at most one issued
//! document; every code a document carries came to this register from the server; what the server
//! saw used it gave; the gateway's codes are, code by code, what [`Held`] says of the answers that
//! came back (most of an answer is codes the register already has), the documents and the
//! adoptions, and its own counts (`inserted`, `deduped`, `free`) are true; no code still free here
//! is one the server saw used; a request is made only with the shift `OPENED` — but for the ONE that
//! follows a person's adoption of the register, inside that action, with every other condition of the
//! automatic request met ([`Case::p10_when_it_asked`]; the prefix's adoption too).
//!
//! **P11 — the printed hash** ([`Case::p11_printed_hashes`], after every round and every step): a
//! document's hash changes only by an `OFFLINE_TAIL_RECHAINED` row that names the old one and the
//! new one; the row's `count` is the number of the documents it names, each once; a document whose
//! bytes ever left (a reservation with a started call; a send the link delivered or lost) changes
//! neither its hash nor its stored signed file.
//!
//! **P6 and P4** each admit a little more, exactly: P6 the two rows of [`CODES_FINDINGS`]'
//! `CODES-1`; P4 the documented refusals of a short pool ([`Case::the_pool_is_short`]) and a
//! request the lane itself killed before its document ([`Case::the_lane_killed_it`]).
//!
//! **H1 — a receipt held behind our own lost request** ([`Case::h1_refused_behind_our_request`],
//! after every step; bd `PRRO_GATE-7xpb`): an online receipt signed on the old seed over a half-open
//! link, its request for codes taken before it. The resolver sends it once more, the server refuses
//! it naming both hashes, and the resolver takes it out: P5 admits nothing for it. It is a person's —
//! ONE truthful "not accepted" in the settle (`person::REMEDIES`) — where the rule does not reach
//! ([`Case::held_behind_our_request`]): a start settled the request first, the first send was
//! answered already, nothing stood before the two, a standing Z counted the receipt, a resend got
//! another answer, or its three sends are spent.

use std::collections::{BTreeMap, HashMap, HashSet};

use proptest::prelude::*;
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
        // The process dies at the request, taken or not: the start makes its intent a lost answer.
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
        // The person says of the session's BEGIN, taken by the server, that it was not accepted.
        // Refused since bd `PRRO_GATE-dv7n` (P16), and with it this lane's only way to a request
        // refused -16: the server's offline session open and the gateway's not
        // ([`SESSION_OPEN_REFUSAL`]: counted, not demanded).
        2 => (0..regs).prop_map(|reg| {
            let mut ops = vec![Op::LinkUp, Op::Ticks(3), Op::LinkDown(Down::Refused)];
            ops.extend(sell(reg, 1));
            ops.extend([
                Op::DropAt { n: 2, took: true },
                Op::Ticks(1),
                Op::LinkUp,
                Op::Person {
                    reg,
                    press: Press::Rule { truthful: false },
                },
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
const DIED_AT_A_TAKEN_REQUEST: &str = "codes: the process died at a request the server took";
/// Counted, not demanded.
const AFTER_ADOPTION: &str = "codes: the one request after an adoption";

/// Demanded as the lane's [`super::REACH`].
pub const CODES_REACH: &[&str] = &[
    REQUEST_MADE,
    ANSWER_LOST,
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
    DIED_AT_A_TAKEN_REQUEST,
    "re-chain after an online document taken under the tail: a document or more",
    "re-chain after an online document taken under the tail: 3 documents or more",
    "re-chain after an online document taken under the tail: the tail accepted",
];

/// The counters of one cause: `(any, three or more, the tail accepted)`.
fn reach_of(cause: &str) -> Option<(&'static str, &'static str, &'static str)> {
    match cause {
        "codes_request_confirmed_late" => Some((CODES_REACH[3], CODES_REACH[4], CODES_REACH[7])),
        "ruling_not_accepted" => Some((CODES_REACH[5], CODES_REACH[6], CODES_REACH[8])),
        "held_online_accepted" => Some((CODES_REACH[17], CODES_REACH[18], CODES_REACH[19])),
        _ => None,
    }
}

// ─── the findings ─────────────────────────────────────────────────────────────────

/// A finding of the codes' part, known and not fixed.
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
];

// ─── a receipt held behind our own lost request ───────────────────────────────────

const H1: &str =
    "H1 (a receipt refused behind our own lost codes request is taken out, and only it)";

/// Whose a receipt held behind our own lost request is ([`Case::held_behind_our_request`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Behind {
    /// The resolver's: it is sent once more, refused, and taken out. P5 admits nothing.
    TheResolvers,
    /// A person's, and why.
    APersons(&'static str),
}

/// What the ledger says of a receipt and of the lost request before it.
#[derive(Debug, sqlx::FromRow)]
struct BehindRow {
    previous: String,
    built_on: Option<String>,
    /// The request is the register's newest lost one, and nothing has settled it.
    outstanding: bool,
    made_after: bool,
    /// A Z that still stands counted the receipt.
    counted: bool,
    /// Its first send was answered.
    answered: bool,
}

/// `?1` the register, `?2` the request's hash, `?3` the document.
const BEHIND_SQL: &str = "\
    WITH r AS (SELECT audit_id, event_type, event_payload_json AS p FROM audit_log \
               WHERE entity_type = 'node_state' AND entity_id = ?1 \
                 AND event_type IN ('OFFLINE_CODES_REQUEST_INTENT', \
                                    'OFFLINE_CODES_REQUEST_AMBIGUOUS', \
                                    'OFFLINE_CODES_REQUEST_CLEARED')), \
         its AS (SELECT * FROM r WHERE json_extract(p, '$.request_sha256') = ?2), \
         lost AS (SELECT MAX(audit_id) AS id FROM r \
                  WHERE event_type = 'OFFLINE_CODES_REQUEST_AMBIGUOUS') \
    SELECT lower(hex(fd.previous_hash)) AS previous, \
           (SELECT json_extract(p, '$.built_on_seed') FROM its \
             WHERE event_type = 'OFFLINE_CODES_REQUEST_AMBIGUOUS' \
             ORDER BY audit_id DESC LIMIT 1) AS built_on, \
           EXISTS (SELECT 1 FROM its, lost WHERE its.audit_id = lost.id) \
             AND NOT EXISTS (SELECT 1 FROM its, lost \
                             WHERE its.event_type = 'OFFLINE_CODES_REQUEST_CLEARED' \
                               AND its.audit_id > lost.id) AS outstanding, \
           COALESCE((SELECT MIN(audit_id) FROM its) < \
                    (SELECT MIN(a.audit_id) FROM audit_log a \
                     WHERE a.event_type = 'doc_prepared' \
                       AND instr(replace(lower(a.entity_id), '-', ''), ?3) > 0), 0) AS made_after, \
           EXISTS (SELECT 1 FROM audit_log a JOIN fiscal_documents z \
                     ON lower(hex(z.document_id)) = \
                        json_extract(a.event_payload_json, '$.z_document_id') \
                   WHERE a.event_type = 'Z_OVER_UNCONFIRMED_DOCUMENT' \
                     AND instr(json_extract(a.event_payload_json, '$.documents'), ?3) > 0 \
                     AND z.state NOT IN ('ABORTED', 'CANCELLED') \
                     AND NOT (z.state = 'REJECTED' AND z.server_fiscal_no IS NULL) \
                     AND NOT (z.state = 'REQUIRES_MANUAL_RECONCILIATION' \
                              AND z.chain_superseded_at IS NOT NULL)) AS counted, \
           COALESCE((SELECT t.server_status_code IS NOT NULL FROM transport_trace t \
                     WHERE t.document_id = fd.document_id AND t.is_probe = 0 \
                     ORDER BY t.attempt_no LIMIT 1), 0) AS answered \
    FROM fiscal_documents fd WHERE lower(hex(fd.document_id)) = ?3";

/// Counted, not demanded: the directed tests ask for them.
pub const BEHIND_TAKEN_OUT: &str = "codes: a receipt behind our own lost request taken out";
pub const BEHIND_A_PERSONS: &str = "codes: a receipt behind our own lost request ruled by a person";

impl BehindRow {
    /// Why it is a person's whatever is sent, if it is.
    fn a_persons(&self) -> Option<&'static str> {
        if !self.outstanding {
            Some("the request is settled already")
        } else if self.previous.is_empty() || self.built_on.as_ref() != Some(&self.previous) {
            Some("nothing before the two, or not the same")
        } else if !self.made_after {
            Some("the receipt was made before the request")
        } else if self.counted {
            Some("a standing Z counted it")
        } else if self.answered {
            Some("its first send was answered")
        } else {
            None
        }
    }
}

/// A `-12`'s two hashes: the server's tip (`store`), and what the refused document stands on (`chk`).
fn names_both(text: &str, store: &str, chk: &str) -> bool {
    let text = text.to_lowercase();
    !chk.is_empty() && text.contains(store) && text.contains(chk)
}

fn hex(hash: &[u8]) -> String {
    hash.iter().map(|b| format!("{b:02x}")).collect()
}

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
    /// H1: the hashes of the requests the server took whose answer never came back (dropped by
    /// the link, or the process died at the request).
    answer_lost: HashSet<[u8; 32]>,
    /// The registers whose codes request, taken or perhaps taken, lost its answer (the same two
    /// ways): their next online document asks a question first.
    maybe_taken: HashSet<usize>,
    /// Did the request just sent die at that question, and the HTTP status it answered.
    died_at_the_question: bool,
    status: Option<u16>,
    /// The keys of the requests that died so.
    dead_requests: HashSet<String>,
}

impl Case {
    fn reg_of(&self, fn_id: &str) -> Option<usize> {
        self.lane.registers.iter().position(|r| r.fn_id == fn_id)
    }

    /// The step's requests for codes: the reach counters, what H1 and a death at the question
    /// go by.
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
                self.codes.answer_lost.extend(c.hash);
            }
            if c.refused.is_none()
                && matches!(c.fate, Fate::Unanswered | Fate::Dropped | Fate::Killed)
            {
                self.codes.maybe_taken.extend(self.reg_of(&c.fn_id));
            }
            if c.refused == Some(-16) {
                self.person.count(SESSION_OPEN_REFUSAL);
            }
            if c.fate == Fate::Killed && c.taken_unanswered() {
                self.reach.insert(DIED_AT_A_TAKEN_REQUEST);
            }
        }
    }

    /// The register's codes request lost its answer once: an online request may ask about it before
    /// its document, and "registered" after a suspicion may settle it.
    pub(super) fn may_ask_about_its_codes(&self, reg: usize) -> bool {
        self.codes.maybe_taken.contains(&reg)
    }

    /// Did the request just sent die at its question? The lane's own kill fired while it ran, the
    /// killed call was the register's latest-check question, the request made no send, and the
    /// register had a codes request with no answer: from the link's log (`before`: its length when
    /// the request was sent) and the lane's record of lost answers.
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
        self.codes.died_at_the_question = answer.is_none()
            && self.codes.maybe_taken.contains(&reg)
            && its.iter().all(|e| e.kind != CallKind::Send)
            && its.last().is_some_and(|e| {
                e.fate == Fate::Killed
                    && e.kind == CallKind::LastChk
                    && e.fn_id.as_ref() == Some(fn_id)
            });
        if self.codes.died_at_the_question {
            self.person
                .count("codes: died at the question, a codes answer lost");
        }
    }

    /// The request just sent has key `idem`: if it died at the question, it is remembered.
    pub(super) fn died_before_its_document(&mut self, idem: &str) {
        if std::mem::take(&mut self.codes.died_at_the_question) {
            self.codes.dead_requests.insert(idem.to_string());
        }
    }

    /// A LANE CORRECTION to P4, for a request that died at its question: a process the lane killed
    /// is not a refusal to sell. That one unanswered request only.
    pub(super) fn the_lane_killed_it(&mut self, idem: &str, ans: &Ans) -> bool {
        let killed = matches!(ans, Ans::NoAnswer) && self.codes.dead_requests.contains(idem);
        if killed {
            self.person
                .count("lane correction: P4 excused a request the lane killed before its document");
        }
        killed
    }

    /// The correction's price: every replay of such a request's key answers the refusal by name.
    pub(super) fn p3_a_dead_request_is_refused_by_name(&self, idem: &str, ans: &Ans) {
        if !self.codes.dead_requests.contains(idem) {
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

    /// CODES-1: the Critical rows P6 admits, by `audit_id` (see [`CODES_FINDINGS`]).
    pub(super) async fn codes_rows_admitted(
        &mut self,
        rows: &[AuditRow],
        calls: &[CodesCall],
    ) -> HashSet<i64> {
        let mut admitted = HashSet::new();
        for (id, event, severity, ..) in rows {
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
            // A request that never left is no lost answer: it admits nothing.
            if calls
                .iter()
                .any(|c| c.fn_id == register && !matches!(c.fate, Fate::Served | Fate::NeverLeft))
            {
                admitted.insert(*id);
                self.findings.insert("CODES-1");
                self.person.count(format!("CODES-1 admitted: {event}"));
            }
        }
        admitted
    }

    /// Is an online receipt of register `reg` held behind its own lost request, and whose is it (bd
    /// `PRRO_GATE-7xpb`)? What the server took and what its latest check is: the simulated server's
    /// word, never the gateway's; the lost answer and the count of the sends: the link's. Whose it
    /// is: as production derives it — the order of the rows, the previous hash, the standing Z, what
    /// the sends were answered.
    pub(super) async fn held_behind_our_request(&self, reg: usize) -> Option<Behind> {
        let fn_id = &self.lane.registers[reg].fn_id;
        let hold = active_hold(self.lane.db(), fn_id).await?;
        let peer = self.lane.link.peer(fn_id);
        let taken =
            (peer.wire_issues().iter()).any(|w| w.document_id.as_ref() == Some(&hold.document_id));
        let request = peer
            .latest_check()
            .and_then(|c| content_hash(&c.data_sign))
            .filter(|h| self.codes.answer_lost.contains(h))?;
        if !hold.online
            || is_shift_doc(&hold.doc_type)
            || hold.doc_type.starts_with("OFFLINE_SESSION")
            || taken
        {
            return None;
        }
        let row = self.behind_row(fn_id, &request, &hold.document_id).await;
        // The answers to its resends, whoever sent: the exact refusal, or any other.
        let answers: Vec<(Option<i32>, String)> = sqlx::query_as(
            "SELECT json_extract(event_payload_json, '$.code'), \
                    COALESCE(json_extract(event_payload_json, '$.text'), '') \
             FROM audit_log WHERE event_type = 'HELD_RESEND_RESULT' AND entity_id = ? \
               AND json_extract(event_payload_json, '$.verdict') <> 'Unanswered'",
        )
        .bind(&hold.reservation_hex)
        .fetch_all(self.lane.db())
        .await
        .unwrap();
        let exactly = |(code, text): &(Option<i32>, String)| {
            *code == Some(-12) && names_both(text, &hex(&request), &row.previous)
        };
        let sends = (hold.hash.as_deref())
            .and_then(|h| <[u8; 32]>::try_from(h).ok())
            .map_or(0, |h| self.lane.link.attempts(&h).delivered_or_lost);
        Some(if let Some(why) = row.a_persons() {
            Behind::APersons(why)
        } else if answers.iter().any(exactly) {
            Behind::TheResolvers
        } else if !answers.is_empty() {
            Behind::APersons("a resend got another answer")
        } else if sends >= super::G3_ATTEMPTS {
            Behind::APersons("its three sends are spent")
        } else {
            Behind::TheResolvers
        })
    }

    async fn behind_row(&self, fn_id: &str, request: &[u8], document_id: &str) -> BehindRow {
        sqlx::query_as(BEHIND_SQL)
            .bind(fn_id)
            .bind(hex(request))
            .bind(document_id)
            .fetch_one(self.lane.db())
            .await
            .unwrap()
    }

    /// H1, over the step's rows: every receipt the resolver took out was its own to take out, the
    /// server never took it, the refusal named both hashes, and the request behind it is settled —
    /// or left to the drain, whose tail stands over the receipt.
    pub(super) async fn h1_refused_behind_our_request(&mut self, rows: &[AuditRow]) {
        for (audit_id, event, severity, payload, _) in rows {
            if event != "HELD_REFUSED_BEHIND_OWN_REQUEST" {
                continue;
            }
            let p: serde_json::Value = serde_json::from_str(payload).unwrap();
            let said = |key: &str| p[key].as_str().unwrap_or_default().to_string();
            let (fn_id, document, request) = (
                said("fiscal_number"),
                said("document_id"),
                said("request_sha256"),
            );
            let bytes: Vec<u8> = (0..request.len() / 2)
                .filter_map(|i| u8::from_str_radix(&request[2 * i..2 * i + 2], 16).ok())
                .collect();
            let lost = <[u8; 32]>::try_from(bytes.as_slice())
                .is_ok_and(|h| self.codes.answer_lost.contains(&h));
            let taken = (self.lane.link.peer(&fn_id).wire_issues().iter())
                .any(|w| w.document_id.as_ref() == Some(&document));
            let row = self.behind_row(&fn_id, &bytes, &document).await;
            let (state, numbered, key, answer, cleared): (String, bool, String, String, bool) =
                sqlx::query_as(
                    "SELECT fd.state, fd.server_fiscal_no IS NOT NULL, \
                            (SELECT i.status FROM ingress_inbox i \
                              WHERE i.request_id = fd.request_id), \
                            COALESCE((SELECT json_extract(a.event_payload_json, '$.text') \
                                      FROM audit_log a \
                                      WHERE a.event_type = 'HELD_RESEND_RESULT' \
                                        AND a.entity_id = ?2 AND a.audit_id < ?3 \
                                        AND json_extract(a.event_payload_json, '$.code') = -12 \
                                      ORDER BY a.audit_id DESC LIMIT 1), ''), \
                            EXISTS (SELECT 1 FROM audit_log a \
                                    WHERE a.event_type = 'OFFLINE_CODES_REQUEST_CLEARED' \
                                      AND json_extract(a.event_payload_json, \
                                                       '$.request_sha256') = ?4 \
                                      AND json_extract(a.event_payload_json, '$.outcome') \
                                          = 'processed' \
                                      AND json_extract(a.event_payload_json, '$.trigger') \
                                          = 'held_document') \
                     FROM fiscal_documents fd WHERE lower(hex(fd.document_id)) = ?1",
                )
                .bind(&document)
                .bind(said("reservation_id"))
                .bind(audit_id)
                .bind(&request)
                .fetch_one(self.lane.db())
                .await
                .unwrap();
            let settled = p["request_settled"] == true;
            let was_its = lost
                && row.made_after
                && !row.answered
                && !row.counted
                && !row.previous.is_empty()
                && row.built_on.as_ref() == Some(&row.previous)
                && names_both(&answer, &request, &row.previous);
            let is_out = state == "REJECTED" && !numbered && !taken && key == "REJECTED";
            if !was_its || !is_out || settled != cleared || severity != "WARNING" {
                self.note_the_last_rows().await;
                self.fail(
                    H1,
                    format!(
                        "{payload}\nTRACE   the request's answer was lost: {lost}; {row:?}; the \
                         refusal: {answer}; the receipt {state}, numbered: {numbered}, at the \
                         server: {taken}, its request {key}; the codes request cleared by it: \
                         {cleared}; {severity}"
                    ),
                );
            }
            self.person.count(if settled {
                BEHIND_TAKEN_OUT
            } else {
                "codes: a receipt behind our own lost request taken out, a tail over it"
            });
        }
    }

    /// The document was sent again less than the resend's gap ago: the product refuses "not
    /// accepted" until the gap is over (`operator_completion`, `ResendInFlight`).
    pub(super) async fn a_resend_may_be_on_its_way(&self, document_id: &str) -> bool {
        let (sends, age) = self.sends_and_the_newest_ones_age(document_id).await;
        sends >= 2 && age.is_some_and(|a| a < HELD_RESEND_MIN_GAP_SECS)
    }

    /// The document's newest send, the first one too, is younger than the resend's gap: «Передати
    /// ще раз» asks the person to wait it out.
    pub(super) async fn sent_within_the_gap(&self, document_id: &str) -> bool {
        let (_, age) = self.sends_and_the_newest_ones_age(document_id).await;
        age.is_some_and(|a| a < HELD_RESEND_MIN_GAP_SECS)
    }

    async fn sends_and_the_newest_ones_age(&self, document_id: &str) -> (i64, Option<i64>) {
        sqlx::query_as(
            "SELECT COUNT(*), CAST(MIN((julianday('now') \
                      - julianday(COALESCE(wire_call_started_at, started_at))) * 86400) AS INTEGER) \
             FROM transport_trace WHERE lower(hex(document_id)) = ? AND is_probe = 0",
        )
        .bind(document_id)
        .fetch_one(self.lane.db())
        .await
        .unwrap()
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
            // of a next session. The automatic entry counts the same (PRRO_GATE-66oy).
            "OFFLINE_CODE_RESERVE_HELD" | "DPS_UNREACHABLE" => free < 1 + i64::from(!begin) + 1 + 1,
            "OFFLINE_SESSION_BEGIN_PENDING" => free == 0 && !begin,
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

    /// P10, when a request may be made. By the loop: only with the shift `OPENED`. Inside a person's
    /// action: only the adoption asks, once, whatever the shift is; the automatic request is on, the
    /// register ONLINE, nothing undelivered, nothing in flight, the free codes at the minimum or
    /// below, the automation not stopped (its latest row neither a request without an outcome nor a
    /// suspected fork). Not looked at: the codes of documents never delivered against the largest
    /// request — the lane's register never has so many.
    fn p10_when_it_asked(&mut self, calls: &[CodesCall]) {
        let on = (self.lane.gw().app.config().offline).auto_replenish_codes;
        for c in calls {
            if c.phase != "operator" {
                if c.shift_state != "OPENED" {
                    self.fail(P10, format!("asked with the shift not OPENED: {c:?}"));
                }
                continue;
            }
            let stopped = matches!(
                c.at.row_before.as_deref(),
                Some("AUTO_REPLENISH_ATTEMPT" | "AUTO_REPLENISH_FORK_SUSPECTED")
            );
            let may = on
                && c.at.since_adoption == 1
                && c.at.mode == "ONLINE"
                && c.at.undelivered == 0
                && c.at.in_flight == 0
                && c.at.free <= gateway::ASK_AT
                && !stopped;
            if !may {
                self.fail(
                    P10,
                    format!(
                        "asked inside a person's action, not as the one after an adoption: {c:?}"
                    ),
                );
            }
            self.reach.insert(AFTER_ADOPTION);
            self.person.count(AFTER_ADOPTION);
        }
    }

    /// P10 (see the module docs).
    pub(super) async fn p10_codes(&mut self, rows: &[AuditRow], calls: &[CodesCall]) {
        if self.reads.is_some() {
            return;
        }
        self.p10_when_it_asked(calls);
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
        if self.reads.is_none() {
            self.p10_when_it_asked(&calls);
        }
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
