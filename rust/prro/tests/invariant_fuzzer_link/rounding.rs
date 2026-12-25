//! Cash rounding in the link lane (and the "read answers" lanes): a third of a case's sales and
//! returns are of a kopeck total settled in cash with a rounding ([`super::Op::Rounded`]), so every
//! trouble of the link that meets a sale meets a rounded one — online, offline, held, re-issued
//! offline, re-chained; now and then a wrong request, whose key the next right one takes, and a
//! request sent again with another rounding ([`super::Op::OtherRounding`]).
//!
//! **P14 — the cash line** (`cash_line`, shared with the main fuzzer): after every answer
//! ([`Case::p14_answer`]) and after every step ([`Case::p14_cash_lines`]).
//!
//! **The off-table note**: the gateway's row `CASH_ROUNDING_OFF_TABLE` for a rounding by neither
//! lawful rule is written, once, and no other is. It is written DETACHED from the answer, so the
//! lane settles it before it goes on ([`Case::the_off_table_note`]): what the lane does next is
//! judged over a journal nobody is still writing to.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use super::{Ans, Case, Kind, Op};
use crate::cash_line::{Asked, Memory};
use crate::gateway::Answer;
use crate::rounded_request::{self as request, Bits, RoundedReceipt};

// ─── the generator ────────────────────────────────────────────────────────────────

/// Make some of a drawn case's sales and returns rounded ones and put the steps that make no wire
/// call — a wrong request, a request sent again with another rounding — between its steps. A pure
/// function of what was drawn: a committed seed keeps drawing the same case, and a rounded receipt
/// makes the wire calls of the plain one it stands for, so the drop and kill marks fall where they
/// fell.
pub fn with_rounding(ops: Vec<Op>) -> Vec<Op> {
    let case = format!("{ops:?}");
    let mut last_sales: BTreeMap<usize, RoundedReceipt> = BTreeMap::new();
    let mut out: Vec<Op> = Vec::with_capacity(ops.len() + 4);
    for (i, op) in ops.into_iter().enumerate() {
        let mut bits = Bits::of("cash rounding over a link", &case, i);
        // A kill mark is for the next step only: nothing is put between.
        let free = !matches!(out.last(), Some(Op::Kill { .. }));
        let (reg, kind) = match &op {
            Op::Doc { reg, kind } => (*reg, *kind),
            _ => {
                out.push(op);
                continue;
            }
        };
        if free && bits.below(12) == 0 {
            let receipt = request::wrong(&mut bits);
            out.push(Op::Rounded { reg, receipt });
        }
        let receipt = match kind {
            Kind::Sale if bits.below(3) == 0 => {
                let sale = request::sale(&mut bits);
                last_sales.insert(reg, sale);
                Some(sale)
            }
            Kind::Return if bits.below(3) != 0 => {
                Some(request::return_of(last_sales.get(&reg).copied(), &mut bits))
            }
            _ => None,
        };
        match receipt {
            Some(receipt) => {
                out.push(Op::Rounded { reg, receipt });
                if bits.below(4) == 0 {
                    out.push(Op::OtherRounding { reg });
                }
            }
            None => out.push(op),
        }
    }
    out
}

// ─── what must be reached ─────────────────────────────────────────────────────────

const ONLINE: &str = "rounding: a rounded receipt answered online";
const OFFLINE: &str = "rounding: a rounded receipt answered offline";
const RETURNED: &str = "rounding: a rounded return answered online";
const RETURNED_OFFLINE: &str = "rounding: a rounded return answered offline";
const CHANGE: &str = "rounding: a rounded sale with change";
const HELD: &str = "rounding: a rounded receipt held";
const REISSUED: &str = "rounding: a rounded sale that never left, re-issued offline";
const SIGNED_AGAIN: &str = "rounding: a rounded receipt re-chained, its cash line kept";
const IN_A_Z: &str = "rounding: a Z over rounded receipts";
const AGAIN: &str = "rounding: a rounded request again, the same money answered";
const CONFLICT: &str = "rounding: another rounding under the key, a conflict";
const FREED: &str = "rounding: a refused request's key taken by the right one";
const CARD_BESIDE: &str = "rounding: a receipt rounded in cash beside a card";
const NOTED: &str = "rounding: by neither rule, the note written";

/// Demanded as the lane's [`super::REACH`].
pub const ROUNDING_REACH: &[&str] = &[
    ONLINE,
    OFFLINE,
    RETURNED,
    RETURNED_OFFLINE,
    CHANGE,
    HELD,
    REISSUED,
    SIGNED_AGAIN,
    IN_A_Z,
    AGAIN,
    CONFLICT,
    FREED,
    "rounding: refused CASH_ROUNDING_TOO_LARGE",
    "rounding: refused CASH_ROUNDING_WITHOUT_CASH",
    CARD_BESIDE,
    NOTED,
    "rounding: refused CHANGE_EXCEEDS_CASH",
    "rounding: refused CASH_ROUNDING_TOTAL_NOT_POSITIVE",
    "rounding: refused CASH_ROUNDING_NOT_TEN_KOPECKS",
    "rounding: refused CASH_ROUNDING_NOT_SUPPORTED",
];

fn refused_reach(code: &str) -> &'static str {
    ROUNDING_REACH
        .iter()
        .copied()
        .find(|name| name.strip_prefix("rounding: refused ") == Some(code))
        .expect("each of the six has its counter")
}

// ─── the case's part ──────────────────────────────────────────────────────────────

/// What the lane keeps of the rounded receipts, per register.
#[derive(Default)]
pub struct Desk {
    lines: BTreeMap<usize, Memory>,
    /// The key of a wrong request, free for the next one.
    free_key: BTreeMap<usize, String>,
    /// The last rounded request: its key and what it asked.
    last: BTreeMap<usize, (String, RoundedReceipt)>,
    /// The off-table notes the register must have by now.
    notes: BTreeMap<usize, i64>,
}

/// What a request finds, as far as its off-table note depends on it.
pub struct BeforeNote {
    /// Its key is on no record: the gateway takes the request for the first time.
    first_time: bool,
    /// The sales and returns of the register with a document.
    receipts: i64,
}

/// What a receipt's wire body asks (`None`: not a sale or a return with payment legs).
fn asked_in(body: &str) -> Option<Asked> {
    let cmd: serde_json::Value = serde_json::from_str(body).ok()?;
    let is_return = match cmd["command_type"].as_str()? {
        "SELL" => false,
        "RETURN" => true,
        _ => return None,
    };
    let payload = &cmd["payload"];
    let side = if is_return {
        "return_kopecks"
    } else {
        "sale_kopecks"
    };
    let legs = payload["payments"].as_array()?;
    (!legs.is_empty()).then(|| Asked {
        is_return,
        goods: payload["totals"][side].as_i64().unwrap_or(0),
        rounding: payload["cash_rounding_kopecks"].as_i64().unwrap_or(0),
        paid: legs
            .iter()
            .filter_map(|l| l["amount_kopecks"].as_i64())
            .sum(),
    })
}

const P14: &str = "P14 (the cash line)";

/// Whether what a receipt's wire body asks is a rounding by neither lawful rule — of what the
/// rounding is of, the goods less every payment but the largest cash leg. Not one: a base of less
/// than 25 kopecks, which the table takes to nothing.
fn is_off_table(body: &str) -> bool {
    let Some(asked) = asked_in(body).filter(|a| a.rounding != 0) else {
        return false;
    };
    let cmd: serde_json::Value = serde_json::from_str(body).expect("a wire command");
    let largest_cash = cmd["payload"]["payments"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|l| l["type"] == "CASH")
        .filter_map(|l| l["amount_kopecks"].as_i64())
        .max()
        .unwrap_or(0);
    let base = asked.goods - (asked.paid - largest_cash);
    request::rounding_rule(base, asked.rounding) == "neither" && !(1..=24).contains(&base)
}

/// How long the lane waits for a note: it is one row, written right after the answer.
const NOTE_WAIT: Duration = Duration::from_secs(10);

impl Case {
    /// The key for the register's next rounded request (a wrong one's, if one is free) — and the
    /// request written down as the last.
    pub(super) fn rounded_key(&mut self, reg: usize, receipt: &RoundedReceipt) -> String {
        let key = match self.rounding.free_key.remove(&reg) {
            Some(key) => {
                self.reach.insert(FREED);
                key
            }
            None => {
                self.seq += 1;
                format!("r{reg}-{}", self.seq)
            }
        };
        self.rounding.last.insert(reg, (key.clone(), *receipt));
        key
    }

    /// The counters of a right rounded request, answered; no refusal of the six is right for it.
    pub(super) fn rounded_answered(&mut self, receipt: &RoundedReceipt, ans: &Ans, reissued: bool) {
        if let Ans::Refused(code) = ans {
            if code.starts_with("CASH_ROUNDING") || code == "IDEMPOTENCY_CONFLICT" {
                self.fail(P14, format!("{receipt:?} was refused {code}"));
            }
        }
        if receipt.rounding_kop == 0 {
            return;
        }
        if let Ans::Done { offline, .. } = ans {
            self.reach.insert(if *offline { OFFLINE } else { ONLINE });
            if receipt.is_return {
                self.reach
                    .insert(if *offline { RETURNED_OFFLINE } else { RETURNED });
            }
            if receipt.over_kop > 0 {
                self.reach.insert(CHANGE);
            }
            if receipt.card_kop > 0 {
                self.reach.insert(CARD_BESIDE);
            }
        }
        if reissued {
            self.reach.insert(REISSUED);
        }
    }

    /// A wrong request: refused with its own code, whatever the link, before anything is written;
    /// its key stays free.
    pub(super) async fn a_wrong_rounding(&mut self, reg: usize, receipt: &RoundedReceipt) {
        let want = receipt.wrong.expect("a wrong request").code();
        self.seq += 1;
        let key = format!("r{reg}-{}", self.seq);
        let calls = self.lane.link.calls();
        let answer = self.submit_receipt(reg, &key, receipt).await;
        let said = answer.as_ref().map(|a| (a.status, a.code.as_str()));
        if said != Some((422, want)) {
            self.fail(
                P14,
                format!("{receipt:?} must be refused {want}: {answer:?}"),
            );
        }
        let rows = self.inbox_rows(reg, &key).await;
        let called = self.lane.link.calls() - calls;
        if rows != 0 || called != 0 {
            self.fail(
                P14,
                format!("{receipt:?} refused {want}, but {rows} inbox rows and {called} calls"),
            );
        }
        self.reach.insert(refused_reach(want));
        self.rounding.free_key.insert(reg, key);
    }

    /// The register's last rounded request again under its key, with another rounding: a
    /// conflict, and nothing sent. (A key the gateway gave back is a first request's: not asked.)
    pub(super) async fn another_rounding(&mut self, reg: usize) {
        let Some((key, receipt)) = self.rounding.last.get(&reg).cloned() else {
            return;
        };
        if self.inbox_rows(reg, &key).await == 0 {
            return;
        }
        let other = receipt.otherwise();
        let calls = self.lane.link.calls();
        let answer = self.submit_receipt(reg, &key, &other).await;
        let said = answer.as_ref().map(|a| (a.status, a.code.as_str()));
        let called = self.lane.link.calls() - calls;
        if said != Some((409, "IDEMPOTENCY_CONFLICT")) || called != 0 {
            self.fail(
                P14,
                format!(
                    "{receipt:?} sent again as {other:?} must be a conflict: {answer:?}, {called} \
                     calls"
                ),
            );
        }
        self.reach.insert(CONFLICT);
    }

    async fn submit_receipt(
        &mut self,
        reg: usize,
        key: &str,
        receipt: &RoundedReceipt,
    ) -> Option<Answer> {
        let (command, payload) = receipt.wire(false);
        let body = self.lane.body(reg, command, key, &payload.to_string());
        self.lane.link.set_phase("pos:doc");
        let answer = self.lane.submit(reg, &body).await;
        self.lane.link.set_phase("idle");
        self.note(format!("r{reg} {receipt:?} -> {answer:?}"));
        answer
    }

    async fn inbox_rows(&self, reg: usize, key: &str) -> i64 {
        sqlx::query_scalar(
            "SELECT COUNT(*) FROM ingress_inbox WHERE fiscal_number = ? AND idempotency_key = ?",
        )
        .bind(&self.lane.registers[reg].fn_id)
        .bind(key)
        .fetch_one(self.lane.db())
        .await
        .unwrap()
    }

    /// P14 — the money of an answer done is the request's, and so is the document's.
    pub(super) async fn p14_answer(&mut self, body: &str, answer: Option<&Answer>) {
        let Some(money) = answer.and_then(|a| a.money.as_ref()) else {
            return;
        };
        let Some(asked) = asked_in(body) else {
            return;
        };
        if *money != asked.answer() {
            self.fail(P14, format!("{asked:?} was answered {money:?}"));
        }
        let doc = answer.and_then(|a| a.document_id.clone());
        let doc = doc.unwrap_or_default();
        if let Some(xml) = crate::cash_line::signed_xml(self.lane.db(), &doc).await {
            if let Err(e) = crate::cash_line::as_asked(&xml, &asked) {
                self.fail(P14, format!("the document of {body}: {e}"));
            }
        }
    }

    /// The same request sent again and answered done, its money held by [`Case::p14_answer`].
    pub(super) fn rounded_again(&mut self, idem: &str, ans: &Ans) {
        let rounded = |(key, r): &(String, RoundedReceipt)| key == idem && r.rounding_kop != 0;
        if matches!(ans, Ans::Done { .. }) && self.rounding.last.values().any(rounded) {
            self.reach.insert(AGAIN);
        }
    }

    /// Before a request is sent: what its note depends on (reads of the pool alone).
    pub(super) async fn before_the_note(&self, reg: usize, idem: &str) -> BeforeNote {
        BeforeNote {
            first_time: self.inbox_rows(reg, idem).await == 0,
            receipts: self.receipts(reg).await,
        }
    }

    /// The off-table note of a request just answered, waited for. Due as the gateway decides it
    /// (`handler::note_rounding_off_table`): a request taken for the first time, whose rounding is
    /// by neither rule and which left a document, whatever the document's state; a process that
    /// died before it answered writes none.
    pub(super) async fn the_off_table_note(
        &mut self,
        reg: usize,
        body: &str,
        before: BeforeNote,
        answered: bool,
    ) {
        if !answered || !before.first_time || !is_off_table(body) {
            return;
        }
        if self.receipts(reg).await == before.receipts {
            return;
        }
        let due = self.rounding.notes.entry(reg).or_default();
        *due += 1;
        let due = *due;
        let until = Instant::now() + NOTE_WAIT;
        while self.off_table_notes(reg).await < due {
            if Instant::now() >= until {
                self.fail(P14, format!("the off-table note was not written: {body}"));
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        self.reach.insert(NOTED);
    }

    /// The register's sales and returns with a document.
    async fn receipts(&self, reg: usize) -> i64 {
        sqlx::query_scalar(
            "SELECT COUNT(*) FROM fiscal_documents \
             WHERE fiscal_number = ? AND doc_type IN ('SELL', 'RETURN')",
        )
        .bind(&self.lane.registers[reg].fn_id)
        .fetch_one(self.lane.db())
        .await
        .unwrap()
    }

    /// The register's off-table notes.
    async fn off_table_notes(&self, reg: usize) -> i64 {
        sqlx::query_scalar(
            "SELECT COUNT(*) FROM audit_log a JOIN fiscal_documents d \
               ON lower(hex(d.document_id)) = a.entity_id \
             WHERE a.event_type = 'CASH_ROUNDING_OFF_TABLE' AND d.fiscal_number = ?",
        )
        .bind(&self.lane.registers[reg].fn_id)
        .fetch_one(self.lane.db())
        .await
        .unwrap()
    }

    /// P14 — after a step: every signed receipt and Z of every register, and its off-table notes:
    /// those that were due and no other.
    pub(super) async fn p14_cash_lines(&mut self) {
        for reg in 0..self.lane.registers.len() {
            let due = self.rounding.notes.get(&reg).copied().unwrap_or(0);
            let notes = self.off_table_notes(reg).await;
            if notes != due {
                self.fail(
                    P14,
                    format!("register {reg} has {notes} off-table notes, {due} were due"),
                );
            }
            let fn_id = self.lane.registers[reg].fn_id.clone();
            let pool = self.lane.db().clone();
            let lines = self.rounding.lines.entry(reg).or_default();
            let seen = match lines.check(&pool, &fn_id).await {
                Ok(seen) => seen,
                Err(e) => self.fail(P14, e),
            };
            let held = super::active_hold(&pool, &fn_id).await;
            if held.is_some_and(|h| lines.is_rounded(&h.document_id)) {
                self.reach.insert(HELD);
            }
            if seen.rounded_z > 0 {
                self.reach.insert(IN_A_Z);
            }
            if seen.rounded_signed_again > 0 {
                self.reach.insert(SIGNED_AGAIN);
            }
        }
    }
}
