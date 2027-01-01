//! bd `PRRO_GATE-ljsc` — the END of an offline session refused before it has a number, in the lane
//! where production's own loops and a person bring the register back.
//!
//! The tax service answers the next one or two ENDs of a register `-14` or `-5` (an END sent for
//! the first time, and whose answer comes back; a held END's second send is answered truly).
//! An END the cashier's key did not sign ([`super::signing`]) is as dead as a refused one. Judged:
//!
//! * E1 — the gateway by itself makes the next END not sooner than an hour after the refusal, or the
//!   failed signing; a person's «Передати ще раз» is not bound by it;
//! * P5 — the register is WORKING by itself: the settle has an hour more for it, no person's
//!   remedy taken ([`Case::settle_rounds_of`]);
//! * P4 — while the next END waits for its hour the register refuses sales, with the link down too:
//!   named, counted;
//! * P6 — an END refused `-5` writes the send stage's one Critical row, and no other; `-14` none.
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

const E1: &str = "E1 (the gateway makes the next END not sooner than an hour after a refusal)";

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

/// The dead END — refused, or not signed — of the register's session being delivered.
pub async fn resting(pool: &SqlitePool, fn_id: &str) -> bool {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM offline_sessions s \
                        WHERE s.fiscal_number = ?1 AND s.state = 'DRAINING') \
            AND COALESCE((SELECT d.state IN ('REJECTED', 'ABORTED') FROM fiscal_documents d \
                          WHERE d.fiscal_number = ?1 AND d.doc_type = 'OFFLINE_SESSION_END' \
                          ORDER BY d.lnd DESC LIMIT 1), 0)",
    )
    .bind(fn_id)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// A round passes for the dead ENDs: production measures the hour by the row's own time, which
/// a trigger keeps, so the trigger is away for the one transaction.
pub async fn time_passes(pool: &SqlitePool, secs: u64) {
    let dead: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM fiscal_documents \
                        WHERE doc_type = 'OFFLINE_SESSION_END' \
                          AND state IN ('REJECTED', 'ABORTED'))",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    if dead {
        let trigger: String =
            sqlx::query_scalar("SELECT sql FROM sqlite_master WHERE name = 'fd_updated_at'")
                .fetch_one(pool)
                .await
                .unwrap();
        let aged = format!(
            "UPDATE fiscal_documents SET updated_at = datetime(updated_at, '-{secs} seconds') \
             WHERE doc_type = 'OFFLINE_SESSION_END' AND state IN ('REJECTED', 'ABORTED')"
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
    /// After every step and every round: E1, and what was met.
    pub(super) async fn e1_the_next_end(&mut self) {
        for sent in self.lane.link.take_ends() {
            let own = matches!(sent.phase, "drain" | "probe" | "boot");
            let earlier = self.dead_ends.remove(&sent.fn_id);
            if let Some((_, since)) = earlier.filter(|(hash, _)| *hash != Some(sent.hash)) {
                if own {
                    self.e1_not_sooner(since, sent.at_secs, &format!("{sent:?}"));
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
                self.had_a_dead_end.insert(sent.fn_id.clone());
                self.dead_ends
                    .insert(sent.fn_id, (Some(sent.hash), sent.at_secs));
            }
        }
    }

    fn e1_not_sooner(&self, since: u64, at_secs: u64, next: &str) {
        if at_secs + SLACK < since + HOUR {
            self.fail(
                E1,
                format!("the last one died at {since} s, the next one made at {at_secs} s: {next}"),
            );
        }
    }

    /// The key did not sign an END of the register just now: E1 for the one before it, and the hour
    /// counts from this one. `by_the_person`: «Передати ще раз» made it.
    pub(super) fn e1_an_end_nobody_signed(&mut self, fn_id: &str, by_the_person: bool) {
        let now = self.lane.link.now_secs();
        let earlier = self.dead_ends.insert(fn_id.to_string(), (None, now));
        if let Some((_, since)) = earlier.filter(|_| !by_the_person) {
            self.e1_not_sooner(since, now, "nobody signed it");
        }
        self.had_a_dead_end.insert(fn_id.to_string());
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

    /// The register refuses sales because the next END waits for its hour (P4's admission).
    pub(super) async fn waits_for_the_next_end(&mut self, reg: usize) -> bool {
        let fn_id = self.lane.registers[reg].fn_id.clone();
        let waits = gateway::node_mode(self.lane.db(), &fn_id).await == "GOING_ONLINE"
            && resting(self.lane.db(), &fn_id).await;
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
