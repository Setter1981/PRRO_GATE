//! bd `PRRO_GATE-dary` — a ruling over a document of the backlog while a shift closed offline
//! stands beside the register's next one (a DETACHED shift), in the lane where production's own
//! loops re-chain and deliver what the ruling kept.
//!
//! A long outage: two or three shifts one after another, all offline; the link comes back and one
//! document of the backlog — any of them, the session's BEGIN, an opening, a receipt, a Z — is
//! definitely refused by the tax service ([`Op::DocRefused`]: the register stopped, every shift of
//! it in manual reconciliation) or its send is lost. Then a person presses. What must become of the
//! press is P16's ([`super::person`]: by the document, by the shifts of the lane's own books); here:
//!
//! * B1 — a ruling or «Передати ще раз» that settles a REFUSED document takes every shift back to
//!   where the stop met it, in the same call; the register's current shift whose own Z was given up
//!   is open again;
//! * B2 — "deliver the rest" names, in its own row, exactly the Zs of the document's shift that are
//!   kept behind it: they still count it;
//! * P1 — the oracle's cash check across the boundary (the registers keep their cash, `CARRY`);
//! * P5 / P9 — the register comes back: the session finished, every shift closed or open as the
//!   cashier left it, nobody asked again;
//! * P6 — the refusal's own Critical rows, in the step it was met in, and no others; P4 — a register
//!   stopped over a refused document waits for a person and sells nothing.

use proptest::prelude::*;
use sqlx::SqlitePool;

use super::person::{self, Press};
use super::{is_shift_doc, kind, AuditRow, Case, Down, Gaps, Hold, Kind, Op};

const B1: &str = "B1 (the shifts are back where the stop met them)";
const B2: &str = "B2 (the ruling names every Z that still counts the document given up)";

/// The tax service's code: a definite refusal of the document (`DpsReject::of_code`).
pub const REFUSED: i32 = -5;

/// The Critical rows of such a refusal: the send's, and the drain's stop, one per shift.
const ROWS_OF_A_REFUSAL: &[&str] = &[
    "STAGE_SEND_REJECTED",
    "OFFLINE_DRAIN_HALTED_ESCALATE_MANUAL",
];

/// The document of alias `$d` stands: not one that was never owed, nor ruled out by a person.
macro_rules! alive {
    ($d:literal) => {
        concat!(
            $d,
            ".state NOT IN ('ABORTED', 'CANCELLED', 'REJECTED') AND NOT (",
            $d,
            ".state = 'REQUIRES_MANUAL_RECONCILIATION' AND ",
            $d,
            ".chain_superseded_at IS NOT NULL)"
        )
    };
}

/// The closing documents of the register's shifts that stand closed beside the next one: issued
/// offline in the session being delivered, and another shift opened after them. From the documents
/// alone — the states of the shifts are the gateway's.
pub async fn closings_of_detached_shifts(pool: &SqlitePool, fn_id: &str) -> Vec<String> {
    sqlx::query_scalar(concat!(
        "SELECT DISTINCT lower(hex(z.document_id)) FROM fiscal_documents z \
         JOIN offline_sessions s ON s.offline_session_id = z.offline_session_id \
          AND s.state IN ('OPENING', 'OPEN', 'DRAINING') \
         JOIN fiscal_documents o ON o.fiscal_number = z.fiscal_number AND o.lnd > z.lnd \
          AND o.doc_type = 'SHIFT_OPEN' AND o.shift_id <> z.shift_id \
         WHERE z.fiscal_number = ? AND z.doc_type IN ('Z_REPORT', 'SHIFT_CLOSE') \
           AND z.offline_fiscal_no IS NOT NULL AND ",
        alive!("z"),
        " AND ",
        alive!("o")
    ))
    .bind(fn_id)
    .fetch_all(pool)
    .await
    .unwrap()
}

/// Every shift of the register with its state, oldest first.
pub async fn shifts(pool: &SqlitePool, fn_id: &str) -> Vec<(String, String)> {
    sqlx::query_as(
        "SELECT lower(hex(shift_id)), state FROM shifts WHERE fiscal_number = ? ORDER BY rowid",
    )
    .bind(fn_id)
    .fetch_all(pool)
    .await
    .unwrap()
}

/// What was refused over a register's hold, by the lane's own books.
#[derive(Debug, Clone)]
pub struct Stop {
    pub document_id: String,
    /// The shifts before the round the refusal came in.
    pub shifts: Vec<(String, String)>,
}

// ─── the steps ────────────────────────────────────────────────────────────────────

/// What comes after the outage's two or three days.
#[derive(Debug, Clone, Copy)]
enum Trouble {
    /// The `nth` document of the backlog is refused.
    Refused(usize),
    /// The send of the `nth` is lost on its way, the link with it.
    Lost(usize),
}

/// `days` of an outage, one shift each: a sale and a document of `kinds`, the Z — the last day's
/// only if `closed`; the link back, and the `trouble` met.
pub fn outage(reg: usize, kinds: &[Kind], closed: bool, nth: usize, refused: bool) -> Vec<Op> {
    let trouble = if refused {
        Trouble::Refused(nth)
    } else {
        Trouble::Lost(nth)
    };
    let mut ops = vec![
        Op::LinkUp,
        Op::Ticks(3),
        Op::ShiftOpen { reg },
        Op::LinkDown(Down::Refused),
    ];
    for (day, kind) in kinds.iter().enumerate() {
        if day > 0 {
            ops.push(Op::ShiftOpen { reg });
        }
        ops.extend([Kind::Sale, *kind].map(|kind| Op::Doc { reg, kind }));
        if day + 1 < kinds.len() || closed {
            ops.push(Op::ZReport { reg });
        }
    }
    match trouble {
        Trouble::Refused(nth) => {
            ops.extend([Op::DocRefused { reg, nth }, Op::LinkUp, Op::Ticks(2)]);
        }
        // The drain's round: the probe's question, then each document's send and its `lastChk`.
        Trouble::Lost(nth) => {
            let n = 2 + 2 * nth;
            ops.extend([Op::DropAt { n, took: false }, Op::Ticks(2), Op::LinkUp]);
        }
    }
    ops
}

fn block(regs: usize) -> impl Strategy<Value = Vec<Op>> {
    let shop = (
        0..regs,
        proptest::collection::vec(kind(), 2..=3),
        any::<bool>(),
        0..13_usize,
        prop_oneof![3 => Just(true), 2 => Just(false)],
    );
    let press = prop_oneof![
        5 => Just(Press::DeliverRest { truthful: true }),
        2 => Just(Press::Rule { truthful: true }),
        1 => Just(Press::RetryDelivery),
    ];
    (shop, press, 0..5_u8).prop_map(|((reg, kinds, closed, nth, refused), press, after)| {
        let sale = Op::Doc {
            reg,
            kind: Kind::Sale,
        };
        let mut ops = outage(reg, &kinds, closed, nth, refused);
        ops.push(Op::Person { reg, press });
        ops.extend(match after {
            0 => vec![],
            1 => vec![Op::Ticks(3), sale],
            2 => vec![Op::Reboot, Op::Ticks(3)],
            3 => vec![
                Op::LinkDown(Down::Silent),
                Op::Ticks(2),
                Op::LinkUp,
                Op::Ticks(3),
            ],
            _ => vec![Op::Ticks(3), Op::ZReport { reg }, Op::ShiftOpen { reg }],
        });
        ops
    })
}

/// A case of the lane: a few of the link lane's own steps and one or two such outages.
pub fn case(regs: usize) -> impl Strategy<Value = Vec<Op>> {
    let own = proptest::collection::vec(super::own_block(regs), 1..=4)
        .prop_map(|blocks| blocks.into_iter().flatten().collect::<Vec<Op>>());
    let blocks = proptest::collection::vec((any::<prop::sample::Index>(), block(regs)), 1..=2);
    (own, blocks).prop_map(|(own, blocks)| person::with_the_person(own, (None, blocks)))
}

// ─── what is judged ───────────────────────────────────────────────────────────────

impl Case {
    /// [`Op::DocRefused`]: the `nth` (modulo) undelivered document of the register's backlog is
    /// refused the next time it is sent.
    pub(super) async fn a_document_will_be_refused(&mut self, reg: usize, nth: usize) {
        let fn_id = self.lane.registers[reg].fn_id.clone();
        let backlog: Vec<(String, String)> = sqlx::query_as(
            "SELECT lower(hex(document_id)), doc_type FROM fiscal_documents \
             WHERE fiscal_number = ? AND state = 'OFFLINE_LOCAL_ACK' ORDER BY lnd",
        )
        .bind(&fn_id)
        .fetch_all(self.lane.db())
        .await
        .unwrap();
        if let Some((id, doc_type)) = backlog.get(nth % backlog.len().max(1)) {
            self.note(format!("to be refused on r{reg}: {doc_type} {id}"));
            self.lane.link.refuse_document(&fn_id, Some(id.clone()));
        }
    }

    /// Before a round: where the stop of a refusal still to come would meet the shifts.
    pub(super) async fn before_a_refusal(&mut self) {
        for reg in 0..self.lane.registers.len() {
            let fn_id = self.lane.registers[reg].fn_id.clone();
            if self.lane.link.to_be_refused(&fn_id).is_some() {
                let now = shifts(self.lane.db(), &fn_id).await;
                self.before_the_stop.insert(fn_id, now);
            }
        }
    }

    /// The refusals met since the last look.
    pub(super) fn refusals_met(&mut self) {
        for (fn_id, document_id) in self.lane.link.take_refused_documents() {
            self.person
                .count("boundary: a document of the backlog refused");
            self.documents_refused_now += 1;
            let shifts = self.before_the_stop.remove(&fn_id).unwrap_or_default();
            // It waits for a person, whoever pressed what on the register before.
            let reg = self.lane.registers.iter().position(|r| r.fn_id == fn_id);
            self.person.pressed.extend(reg);
            self.stops.insert(
                fn_id,
                Stop {
                    document_id,
                    shifts,
                },
            );
        }
    }

    /// The Critical rows P6 admits: a refusal's own, in the step it was met in.
    pub(super) fn rows_of_a_refused_document(&mut self, rows: &[AuditRow]) -> Vec<i64> {
        let met = std::mem::take(&mut self.documents_refused_now) > 0;
        rows.iter()
            .filter(|row| met && row.2 == "CRITICAL" && ROWS_OF_A_REFUSAL.contains(&row.1.as_str()))
            .map(|row| row.0)
            .collect()
    }

    /// Is the register stopped over a document the tax service refused (P4's admission)?
    pub(super) fn waits_for_a_ruling(&self, reg: usize, gaps: &Gaps) -> bool {
        let stop = self.stops.get(&self.lane.registers[reg].fn_id);
        let held = gaps.hold.as_ref().map(|h| &h.document_id);
        held.is_some() && held == stop.map(|s| &s.document_id)
    }

    /// B1 and B2, after a press that settled `hold`. `given_up`: by "not accepted — deliver the
    /// rest"; `detached`: the closings of the shifts that stood closed beside the next one.
    pub(super) async fn b1_b2_after_a_ruling(
        &mut self,
        reg: usize,
        hold: &Hold,
        given_up: bool,
        detached: &[String],
    ) {
        let fn_id = self.lane.registers[reg].fn_id.clone();
        if given_up {
            self.b2_the_zs_are_named(hold, detached).await;
        }
        let met = self.stops.remove(&fn_id);
        let of_this = |s: &Stop| s.document_id == hold.document_id && !s.shifts.is_empty();
        if let Some(stop) = met.filter(of_this) {
            self.b1_the_shifts_are_back(reg, hold, given_up, detached, stop)
                .await;
        }
    }

    async fn b1_the_shifts_are_back(
        &mut self,
        reg: usize,
        hold: &Hold,
        given_up: bool,
        detached: &[String],
        stop: Stop,
    ) {
        let shift: Option<String> = sqlx::query_scalar(
            "SELECT lower(hex(shift_id)) FROM fiscal_documents WHERE lower(hex(document_id)) = ?",
        )
        .bind(&hold.document_id)
        .fetch_one(self.lane.db())
        .await
        .unwrap();
        let of_a_shift = is_shift_doc(&hold.doc_type);
        let want: Vec<(String, String)> = (stop.shifts.into_iter())
            .map(|(id, state)| {
                let opened_again = given_up && of_a_shift && Some(&id) == shift.as_ref();
                let state = if opened_again {
                    "OPENED_LOCAL_PENDING_DRAIN".to_string()
                } else {
                    state
                };
                (id, state)
            })
            .collect();
        let now = shifts(self.lane.db(), &self.lane.registers[reg].fn_id).await;
        if now != want {
            self.note_the_last_rows().await;
            self.fail(
                B1,
                format!(
                    "r{reg}, over {hold:?}: {}\nTRACE   want {want:?}\nTRACE   now  {now:?}",
                    self.person.last_report
                ),
            );
        }
        if !detached.is_empty() {
            self.person.count(if given_up && of_a_shift {
                CURRENT_Z_GIVEN_UP
            } else if given_up {
                RECEIPT_GIVEN_UP
            } else {
                SENT_AGAIN
            });
        }
    }

    async fn b2_the_zs_are_named(&mut self, hold: &Hold, detached: &[String]) {
        let named: Vec<String> = sqlx::query_scalar(
            "SELECT json_extract(n.value, '$.z_document_id') \
             FROM audit_log a, json_each(a.event_payload_json, '$.z_carries_ruled_out') n \
             WHERE a.event_type = 'OPERATOR_COMPLETION' AND a.entity_id = ?1 \
               AND json_extract(n.value, '$.ruled_out_document_id') = ?2 ORDER BY 1",
        )
        .bind(&hold.reservation_hex)
        .bind(&hold.document_id)
        .fetch_all(self.lane.db())
        .await
        .unwrap();
        let standing: Vec<String> = sqlx::query_scalar(concat!(
            "SELECT lower(hex(z.document_id)) FROM fiscal_documents z \
             JOIN fiscal_documents d ON d.shift_id = z.shift_id AND d.lnd < z.lnd \
             WHERE lower(hex(d.document_id)) = ? \
               AND z.doc_type IN ('Z_REPORT', 'SHIFT_CLOSE') AND ",
            alive!("z"),
            " ORDER BY 1"
        ))
        .bind(&hold.document_id)
        .fetch_all(self.lane.db())
        .await
        .unwrap();
        if named != standing {
            self.fail(
                B2,
                format!("over {hold:?}: named {named:?}, standing {standing:?}"),
            );
        }
        if standing.iter().any(|z| detached.contains(z)) {
            self.person.count(Z_NAMES_THE_RECEIPT);
        }
    }
}

pub const RECEIPT_GIVEN_UP: &str = "boundary: a refused receipt given up, every shift back";
pub const CURRENT_Z_GIVEN_UP: &str =
    "boundary: the current shift's refused Z given up, every shift back";
pub const SENT_AGAIN: &str = "boundary: a refused document sent again, every shift back";
pub const Z_NAMES_THE_RECEIPT: &str =
    "boundary: the closed shift's Z named as counting the receipt";

/// Demanded of `harness_link_shift_boundary`.
const BOUNDARY_REACH: &[&str] = &[
    "boundary: a document of the backlog refused",
    RECEIPT_GIVEN_UP,
    CURRENT_Z_GIVEN_UP,
    SENT_AGAIN,
    Z_NAMES_THE_RECEIPT,
    person::REST_BESIDE_A_DETACHED_SHIFT,
    person::CANCEL_REFUSED_AT_A_BOUNDARY,
    person::CLOSED_SHIFTS_Z_ONLY_SENT,
];

/// The counters above; gives the ones not reached.
pub fn print_boundary() -> Vec<&'static str> {
    let guard = super::STATS.lock().unwrap();
    let of = |name: &str| {
        (guard.as_ref())
            .and_then(|s| s.person.get(name).copied())
            .unwrap_or(0)
    };
    for name in BOUNDARY_REACH {
        eprintln!("TRACE   bound {:>5}  {name}", of(name));
    }
    (BOUNDARY_REACH.iter())
        .filter(|name| of(name) == 0)
        .copied()
        .collect()
}
