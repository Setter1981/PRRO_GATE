//! bd `PRRO_GATE-ljsc` — the END of an offline session refused before it has a number, in the lane
//! where production's own loops and a person bring the register back.
//!
//! The tax service answers the next one or two ENDs of a register `-14` or `-5` (an END sent for
//! the first time, and whose answer comes back; a held END's second send is answered truly).
//! An END the cashier's key did not sign ([`super::signing`]) is as dead as a refused one, and waits
//! for the key, not for an hour. Judged:
//!
//! * E1 — the gateway by itself makes the next END not sooner than an hour after the refusal; a
//!   person's «Передати ще раз» is not bound by it;
//! * E2 — at most five ENDs of one session are made by the gateway itself; then a person's press
//!   ([`person::REMEDIES`]);
//! * P5 — the register is WORKING by itself: the settle has an hour more after a refusal and nothing
//!   more after an END nobody signed (every key signs there), no person's remedy taken
//!   ([`Case::settle_rounds_of`]);
//! * P4 — while the next END waits for its hour, or for the key, the register refuses sales, with the
//!   link down too: named, counted; the key signs — [`super::K`] rounds, as after any change;
//! * P6 — an END refused `-5` writes the send stage's one Critical row, and no other; `-14` none; the
//!   fifth dead END of a session, one more row, once.
//!
//! An END answered with a code that cannot be used calls a person; it is the main fuzzer's
//! (`invariant_fuzzer/refused_end.rs`).

use proptest::prelude::*;
use sqlx::SqlitePool;

use super::person::{self, Press};
use super::{Case, Down, Kind, Op};
use crate::gateway;

/// `session_end::RETRY_GAP_SECS`.
const HOUR: u64 = 3_600;
/// The lane's clock and SQLite's are not read at one moment.
const SLACK: u64 = 5;
/// The rounds an hour is, and one drain more.
pub const HOUR_ROUNDS: usize = 62;

/// `internal_attempts::MAX_ATTEMPTS`.
const BY_ITSELF: i64 = 5;

const E1: &str = "E1 (the gateway makes the next END not sooner than an hour after a refusal)";
const E2: &str = "E2 (the gateway makes at most five ENDs of a session by itself)";

/// One call with an END, whatever became of it: an END whose answer was lost, or whose process
/// died at the call, is the next one all the same.
#[derive(Debug, Clone)]
pub struct EndSend {
    pub fn_id: String,
    pub hash: [u8; 32],
    pub at_secs: u64,
    pub phase: &'static str,
    pub refused: Option<i32>,
}

/// What a dead END is left.
pub const REFUSED: &str = "REJECTED";
pub const NOT_SIGNED: &str = "ABORTED";

/// The state of the last END of the register's session being delivered, when that END is dead.
pub async fn dead_end(pool: &SqlitePool, fn_id: &str) -> Option<String> {
    let last: Option<String> = sqlx::query_scalar(
        "SELECT d.state FROM fiscal_documents d \
         WHERE d.fiscal_number = ?1 AND d.doc_type = 'OFFLINE_SESSION_END' \
           AND EXISTS (SELECT 1 FROM offline_sessions s \
                       WHERE s.fiscal_number = ?1 AND s.state = 'DRAINING') \
         ORDER BY d.lnd DESC LIMIT 1",
    )
    .bind(fn_id)
    .fetch_optional(pool)
    .await
    .unwrap();
    last.filter(|state| [REFUSED, NOT_SIGNED].contains(&state.as_str()))
}

/// How many ENDs of the session of the register's last END were made: requests of one purpose, by
/// the key before its `#`.
pub async fn attempts(pool: &SqlitePool, fn_id: &str) -> i64 {
    sqlx::query_scalar(
        "WITH ends AS ( \
           SELECT d.lnd, substr(i.idempotency_key, 1, instr(i.idempotency_key || '#', '#') - 1) \
                         AS purpose \
           FROM fiscal_documents d JOIN ingress_inbox i ON i.request_id = d.request_id \
           WHERE d.fiscal_number = ? AND d.doc_type = 'OFFLINE_SESSION_END') \
         SELECT COUNT(*) FROM ends \
         WHERE purpose = (SELECT purpose FROM ends ORDER BY lnd DESC LIMIT 1)",
    )
    .bind(fn_id)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// A round passes for the refused ENDs: production measures the hour by the row's own time, which
/// a trigger keeps, so the trigger is away for the one transaction.
pub async fn time_passes(pool: &SqlitePool, secs: u64) {
    let refused: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM fiscal_documents \
                        WHERE doc_type = 'OFFLINE_SESSION_END' AND state = 'REJECTED')",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    if refused {
        let trigger: String =
            sqlx::query_scalar("SELECT sql FROM sqlite_master WHERE name = 'fd_updated_at'")
                .fetch_one(pool)
                .await
                .unwrap();
        let aged = format!(
            "UPDATE fiscal_documents SET updated_at = datetime(updated_at, '-{secs} seconds') \
             WHERE doc_type = 'OFFLINE_SESSION_END' AND state = 'REJECTED'"
        );
        let mut tx = pool.begin().await.unwrap();
        for sql in ["DROP TRIGGER fd_updated_at", &aged, &trigger] {
            sqlx::query(sql).execute(&mut *tx).await.unwrap();
        }
        tx.commit().await.unwrap();
    }
}

// ─── the steps ────────────────────────────────────────────────────────────────────

fn sale(reg: usize) -> Op {
    Op::Doc {
        reg,
        kind: Kind::Sale,
    }
}

fn block(regs: usize) -> impl Strategy<Value = Vec<Op>> {
    let refusal = (
        0..regs,
        1..=2_usize,
        prop_oneof![Just(-14), Just(-5)],
        1..=2_usize,
        any::<bool>(),
    );
    (refusal, 0..7_u8).prop_map(|((reg, answers, code, sales, z), after)| {
        let mut ops = vec![Op::LinkDown(Down::Refused)];
        ops.extend(vec![sale(reg); sales]);
        if z {
            ops.push(Op::ZReport { reg });
        }
        ops.extend([
            Op::EndRefused { reg, answers, code },
            Op::LinkUp,
            Op::Ticks(3),
        ]);
        let again = Op::Person {
            reg,
            press: Press::RetryDelivery,
        };
        ops.extend(match after {
            0 => vec![],
            1 => vec![again],
            2 => vec![sale(reg), Op::Ticks(63), sale(reg)],
            3 => vec![Op::Reboot, sale(reg)],
            4 => vec![Op::LinkDown(Down::Silent), sale(reg), Op::Ticks(10)],
            5 => vec![Op::ZReport { reg }, Op::Ticks(30), again],
            _ => vec![Op::Ticks(63)],
        });
        ops
    })
}

/// A case of the lane with one or two such refusals in it.
pub fn case(regs: usize) -> impl Strategy<Value = Vec<Op>> {
    let blocks = proptest::collection::vec((any::<prop::sample::Index>(), block(regs)), 1..=2);
    (super::case(regs), blocks)
        .prop_map(|(base, blocks)| person::with_the_person(base, (None, blocks)))
}

// ─── what is judged ───────────────────────────────────────────────────────────────

impl Case {
    /// After every step and every round: E1, E2, and what was met.
    pub(super) async fn e1_the_next_end(&mut self) {
        for sent in self.lane.link.take_ends() {
            let own = matches!(sent.phase, "drain" | "probe" | "boot");
            let what = format!("{sent:?}");
            if self.unsigned_ends.remove(&sent.fn_id).is_some() {
                if own {
                    self.e2_not_more(&sent.fn_id, &what).await;
                }
                self.person.count(if own {
                    "session end: made again once the key signs"
                } else {
                    "session end: made again by the person over one nobody signed"
                });
            }
            let earlier = self.refused_ends.remove(&sent.fn_id);
            if let Some((_, since)) = earlier.filter(|(hash, _)| *hash != sent.hash) {
                if own {
                    self.e1_not_sooner(since, sent.at_secs, &what);
                    self.e2_not_more(&sent.fn_id, &what).await;
                }
                self.person.count(if own {
                    "session end: made again an hour later"
                } else {
                    "session end: made again by the person"
                });
            }
            if let Some(code) = sent.refused {
                self.person.count(format!("session end: refused {code}"));
                self.refused_in_this_step += usize::from(code == -5);
                self.had_a_refused_end.insert(sent.fn_id.clone());
                self.refused_ends
                    .insert(sent.fn_id, (sent.hash, sent.at_secs));
            }
        }
    }

    fn e1_not_sooner(&self, since: u64, at_secs: u64, next: &str) {
        if at_secs + SLACK < since + HOUR {
            self.fail(
                E1,
                format!("refused at {since} s, the next one made at {at_secs} s: {next}"),
            );
        }
    }

    async fn e2_not_more(&self, fn_id: &str, last: &str) {
        let made = attempts(self.lane.db(), fn_id).await;
        if made > BY_ITSELF {
            self.fail(E2, format!("{made} made, the last by itself: {last}"));
        }
    }

    /// The key did not sign an END of the register just now: E1 and E2 for the one before it, and
    /// this one waits for the key. `by_the_person`: «Передати ще раз» made it.
    pub(super) async fn e1_an_end_nobody_signed(&mut self, fn_id: &str, by_the_person: bool) {
        let now = self.lane.link.now_secs();
        let earlier = self.refused_ends.remove(fn_id);
        if !by_the_person {
            if let Some((_, since)) = earlier {
                self.e1_not_sooner(since, now, "nobody signed it");
            }
            self.e2_not_more(fn_id, "nobody signed it").await;
        }
        let made = attempts(self.lane.db(), fn_id).await;
        self.unsigned_ends.insert(fn_id.to_string(), (made, now));
    }

    /// Every END the gateway makes by itself is made, and the last one is dead: a person's press.
    pub(super) async fn ends_spent(&self, reg: usize) -> bool {
        let fn_id = self.lane.registers[reg].fn_id.as_str();
        dead_end(self.lane.db(), fn_id).await.is_some()
            && attempts(self.lane.db(), fn_id).await >= BY_ITSELF
    }

    /// The Critical rows P6 admits: the send stage's own, one for each END refused `-5` in this
    /// step (the answer is the tax service's, not the link's); of a `-14` it writes an Error.
    pub(super) fn rows_of_a_refused_end(&mut self, rows: &[super::AuditRow]) -> Vec<i64> {
        rows.iter()
            .filter(|(_, event, severity, ..)| {
                severity == "CRITICAL" && event == "STAGE_SEND_REJECTED"
            })
            .take(std::mem::take(&mut self.refused_in_this_step))
            .map(|row| row.0)
            .collect()
    }

    /// The Critical row P6 admits once the gateway's own attempts are used up: one for a session, whose
    /// first five ENDs were all refused or signed by nobody — by this lane's answers and keys.
    pub(super) async fn rows_of_the_spent_ends(&mut self, rows: &[super::AuditRow]) -> Vec<i64> {
        let mut admitted = Vec::new();
        for (id, event, severity, ..) in rows {
            if severity != "CRITICAL" || event != "OFFLINE_END_ATTEMPTS_EXHAUSTED" {
                continue;
            }
            let (dead, earlier): (i64, i64) = sqlx::query_as(
                "SELECT (SELECT COUNT(*) FROM ( \
                           SELECT d.state FROM fiscal_documents d \
                           JOIN ingress_inbox i ON i.request_id = d.request_id \
                           WHERE d.doc_type = 'OFFLINE_SESSION_END' \
                             AND instr(i.idempotency_key, a.entity_id) > 0 \
                           ORDER BY d.lnd LIMIT ?2) \
                         WHERE state IN ('REJECTED', 'ABORTED')), \
                        (SELECT COUNT(*) FROM audit_log b \
                         WHERE b.event_type = a.event_type AND b.entity_id = a.entity_id \
                           AND b.audit_id < a.audit_id) \
                 FROM audit_log a WHERE a.audit_id = ?1",
            )
            .bind(id)
            .bind(BY_ITSELF)
            .fetch_one(self.lane.db())
            .await
            .unwrap();
            if dead == BY_ITSELF && earlier == 0 {
                admitted.push(*id);
                self.person
                    .count("session end: the gateway's own attempts are used up");
            }
        }
        admitted
    }

    /// The register refuses sales because the next END waits (P4's admission): for its hour; after
    /// one nobody signed, [`super::K`] rounds from the last time the key did not sign; with the
    /// gateway's own attempts spent, for the person.
    pub(super) async fn waits_for_the_next_end(&mut self, reg: usize) -> bool {
        let fn_id = self.lane.registers[reg].fn_id.clone();
        if gateway::node_mode(self.lane.db(), &fn_id).await != "GOING_ONLINE" {
            return false;
        }
        let waits = match dead_end(self.lane.db(), &fn_id).await.as_deref() {
            None => false,
            Some(NOT_SIGNED) if !self.ends_spent(reg).await => {
                let now = self.lane.link.now_secs();
                let for_the_key = super::K as u64 * gateway::ROUND_SECS;
                let waits =
                    (self.unsigned_ends.get(&fn_id)).is_some_and(|(_, at)| now < at + for_the_key);
                if waits {
                    self.person
                        .count("session end: no sale while the next one waits for the key");
                }
                waits
            }
            Some(_) => true,
        };
        if waits {
            self.person
                .count("session end: no sale while the next one waits");
        }
        waits
    }
}

/// Demanded of `harness_link_session_end`.
const SESSION_END_REACH: &[&str] = &[
    "session end: refused -14",
    "session end: refused -5",
    "session end: made again an hour later",
    "session end: made again by the person",
    "session end: no sale while the next one waits",
];

/// The counters above; gives the ones not reached.
pub fn print_session_end() -> Vec<&'static str> {
    let guard = super::STATS.lock().unwrap();
    let of = |name: &str| {
        (guard.as_ref())
            .and_then(|s| s.person.get(name).copied())
            .unwrap_or(0)
    };
    let met = |name: &&&'static str| of(name) > 0;
    for name in SESSION_END_REACH {
        eprintln!("TRACE   ends  {:>5}  {name}", of(name));
    }
    (SESSION_END_REACH.iter())
        .filter(|name| !met(name))
        .copied()
        .collect()
}
