//! bd `PRRO_GATE-ljsc` — the END of an offline session refused before it has a number, answered so
//! that the answer cannot be used, or a document before it answered so, in every generated lane
//! that has a drain ([`WireResponse::Aimed`]).
//!
//! A definite refusal of the END is the model's own prediction (`RefModel::refuse_the_end`); here
//! are the generators, what the model has no word for (one END until an hour passes) and the hour
//! itself. An hour passes for it only in the settle at the end of a case, where the drain must make
//! the next END by itself: a register left `GOING_ONLINE` over a refused END is a liveness failure
//! there (`terminal_verdict`).
//!
//! An END whose answer cannot be used stops the register for a person ([`ruled_end`] draws the
//! story whole). Ruled "accepted" it is the session's END, ruled "not accepted" it is over like a
//! refused one and another is made; both ways the model predicts the shifts back at once
//! (`RefModel::resume_delivery_after_ruling`), and the settle must see the session finished.

use sqlx::SqlitePool;

use proptest::prelude::*;
use prro::db::models::enums::{NodeMode, ShiftState};

use crate::interp::{cover, FuzzCtx};
use crate::op::{Aim, DpsScript, Op, OperatorResolutionKind, WireResponse};
use crate::outage_days::{self, OutageCase};
use crate::reality::{self, RKind, ROp, RealityCase, Who};
use crate::slice3::{self, S3Model, S3Op, Scenario};

/// `session_end::RETRY_GAP_SECS`.
const HOUR: i64 = 3_600;

/// The local number of the END of the session being delivered that is over — refused, or ruled "not
/// accepted" — if that is its last one.
pub async fn resting(pool: &SqlitePool, fiscal_number: &str) -> Option<i64> {
    sqlx::query_scalar(crate::model::REFUSED_END)
        .bind(fiscal_number)
        .fetch_optional(pool)
        .await
        .expect("the refused END")
}

/// The register's newest END: its local number and state.
async fn newest(ctx: &FuzzCtx) -> Option<(i64, String)> {
    sqlx::query_as(
        "SELECT lnd, state FROM fiscal_documents \
         WHERE fiscal_number = ? AND doc_type = 'OFFLINE_SESSION_END' ORDER BY lnd DESC LIMIT 1",
    )
    .bind(ctx.fn_id())
    .fetch_optional(&ctx.pool)
    .await
    .expect("the newest END")
}

/// What the settle finds of the END of the session being delivered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndAtSettle {
    /// None yet, or its outcome is not known.
    Open,
    /// The tax service took it: the drain owes only the session's close.
    Taken,
    /// Refused before it had a number: the drain owes another one an hour later.
    Refused,
    /// Ruled "not accepted" by a person: the same.
    RuledOut,
}

pub async fn at_settle(ctx: &FuzzCtx) -> EndAtSettle {
    // The register's last boundary document, when it is an END and the session is being delivered.
    let last: Option<(String, String, bool)> = sqlx::query_as(
        "SELECT d.doc_type, d.state, d.chain_superseded_at IS NOT NULL FROM fiscal_documents d \
         WHERE d.fiscal_number = ?1 \
           AND d.doc_type IN ('OFFLINE_SESSION_BEGIN', 'OFFLINE_SESSION_END') \
           AND EXISTS (SELECT 1 FROM offline_sessions s \
                       WHERE s.fiscal_number = ?1 AND s.state = 'DRAINING') \
         ORDER BY d.lnd DESC LIMIT 1",
    )
    .bind(ctx.fn_id())
    .fetch_optional(&ctx.pool)
    .await
    .expect("the session's END");
    match last {
        Some((doc_type, state, ruled_out)) if doc_type == "OFFLINE_SESSION_END" => {
            match state.as_str() {
                "REJECTED" => EndAtSettle::Refused,
                "REQUIRES_MANUAL_RECONCILIATION" if ruled_out => EndAtSettle::RuledOut,
                "SENT" | "KVT1" | "KVT2" | "ACK" => EndAtSettle::Taken,
                _ => EndAtSettle::Open,
            }
        }
        _ => EndAtSettle::Open,
    }
}

/// The settle's rounds are over and the register is `ONLINE`: what its END was before the last one.
pub fn settled_over(end: EndAtSettle) {
    match end {
        EndAtSettle::Refused => cover("refused end: made again an hour later".into()),
        EndAtSettle::RuledOut => cover(MADE_AGAIN_AFTER_A_RULING.into()),
        EndAtSettle::Taken => cover(FINALIZED_OVER_A_RULED_END.into()),
        EndAtSettle::Open => {}
    }
}

pub const MADE_AGAIN_AFTER_A_RULING: &str = "refused end: made again an hour after a ruling";
pub const FINALIZED_OVER_A_RULED_END: &str = "refused end: the session closed over a taken END";
/// A person's ruling over an END whose answer could not be used, the shift returned by it.
pub const ACCEPTED_SHIFT_BACK: &str = "refused end: ruled accepted, the shift back";
pub const NOT_ACCEPTED_SHIFT_BACK: &str = "refused end: ruled not accepted, the shift back";
pub const DETACHED_BACK_TOO: &str =
    "refused end: ruled, a detached shift back with the current one";

/// Does a shift closed offline stand beside the register's current one, waiting for its delivery?
async fn detached_closing(ctx: &FuzzCtx) -> bool {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM shifts s JOIN node_state n USING (fiscal_number) \
                        WHERE s.fiscal_number = ? AND s.state = 'CLOSING_LOCAL_PENDING_DRAIN' \
                          AND s.shift_id IS NOT n.current_shift_id)",
    )
    .bind(ctx.fn_id())
    .fetch_one(&ctx.pool)
    .await
    .expect("the detached shifts")
}

/// An hour passes for the END that is over: production measures it by the row's own time, which a
/// trigger keeps, so the trigger is away for the one transaction.
pub async fn an_hour_passes(ctx: &FuzzCtx) {
    let trigger: String =
        sqlx::query_scalar("SELECT sql FROM sqlite_master WHERE name = 'fd_updated_at'")
            .fetch_one(&ctx.pool)
            .await
            .expect("the trigger");
    let aged = format!(
        "UPDATE fiscal_documents SET updated_at = datetime(updated_at, '-{HOUR} seconds') \
         WHERE doc_type = 'OFFLINE_SESSION_END' \
           AND (state = 'REJECTED' OR chain_superseded_at IS NOT NULL) \
           AND fiscal_number = '{}'",
        ctx.fn_id()
    );
    let mut tx = ctx.pool.begin().await.expect("a transaction");
    for sql in ["DROP TRIGGER fd_updated_at", &aged, &trigger] {
        sqlx::query(sql)
            .execute(&mut *tx)
            .await
            .expect("age the refused END");
    }
    tx.commit().await.expect("aged");
}

/// What a step found.
pub struct Before {
    refused: Option<i64>,
    newest: Option<(i64, String)>,
    session: Option<String>,
    mode: NodeMode,
    shift: ShiftState,
}

pub async fn before_a_step(ctx: &FuzzCtx, s3: &S3Model) -> Before {
    Before {
        refused: resting(&ctx.pool, ctx.fn_id()).await,
        newest: newest(ctx).await,
        session: s3.session_hex.clone(),
        mode: ctx.read_node_mode().await,
        shift: ctx.read_shift_state().await,
    }
}

/// The aimed answer of a drain, and how far from the END.
fn aim_of(step: &S3Op) -> Option<(u8, Aim)> {
    match step {
        S3Op::Core(Op::GoOnline(script) | Op::Drain(script)) => match script.0.as_slice() {
            [WireResponse::Aimed { from_end, how }] => Some((*from_end, *how)),
            _ => None,
        },
        _ => None,
    }
}

/// After every step: over a refused END no other one is made before the hour (whatever the step);
/// an END refused by this step leaves the register `GOING_ONLINE` with its shift where it was; an
/// END whose answer cannot be used stops the register and calls a person.
pub async fn after_a_step(ctx: &FuzzCtx, s3: &S3Model, before: &Before, step: &S3Op) {
    let now = newest(ctx).await;
    if before.refused.is_some() && s3.session_hex == before.session {
        assert_eq!(
            now, before.newest,
            "{step:?}: another END before the hour is over"
        );
        if matches!(
            step,
            S3Op::Core(Op::GoOnline(_) | Op::Drain(_) | Op::RepeatDrain)
        ) {
            cover("refused end: a drain before the hour makes none".into());
        }
    }
    let made = now != before.newest;
    let mode = ctx.read_node_mode().await;
    let shift = ctx.read_shift_state().await;
    // A person's ruling over the END: where it left the shift is the model's prediction (D2).
    let held = before.newest.as_ref().filter(|(_, was)| was == "SENDING");
    if let (S3Op::Core(Op::OperatorComplete(kind)), Some((_, is)), Some(_)) =
        (step, now.as_ref(), held)
    {
        let stopped = ShiftState::RequiresManualReconciliation;
        let returned = before.shift == stopped && shift != stopped;
        match (kind, is.as_str()) {
            (OperatorResolutionKind::Accepted, "SENT") if returned => {
                cover(ACCEPTED_SHIFT_BACK.into());
            }
            (OperatorResolutionKind::NotAccepted, "REQUIRES_MANUAL_RECONCILIATION") => {
                assert_eq!(mode, NodeMode::GoingOnline, "{step:?}: the END ruled out");
                if returned {
                    cover(NOT_ACCEPTED_SHIFT_BACK.into());
                }
            }
            (_, "SENDING") => cover(format!("refused end: {kind:?} refused over the END")),
            _ => {}
        }
        if returned && detached_closing(ctx).await {
            cover(DETACHED_BACK_TOO.into());
        }
    }
    if let Some((from_end, how)) = aim_of(step) {
        match now.filter(|_| made) {
            Some((_, state)) if state == "REJECTED" => {
                assert_ne!(how, Aim::NotRegistered, "{step:?}: no refusal of the END");
                assert_eq!(mode, NodeMode::GoingOnline, "{step:?}: the END refused");
                assert_eq!(shift, before.shift, "{step:?}: the END refused");
                cover(format!("refused end: {how:?}"));
                cover(format!("refused end: over a shift {shift:?}"));
            }
            // "Not registered" is said of the register: the END waits for it under the stop, and
            // its shift is not touched.
            Some((_, state)) if state == "SENDING" && how == Aim::NotRegistered => {
                assert_eq!(mode, NodeMode::StopMode, "{step:?}: the END not taken");
                assert_eq!(shift, before.shift, "{step:?}: the END not taken");
                cover("refused end: held, the register not registered".into());
            }
            Some((_, state)) if state == "SENDING" => {
                assert_eq!(how, Aim::Unreadable, "{step:?}: a definite refusal is held");
                assert_eq!(mode, NodeMode::StopMode, "{step:?}: the END unreadable");
                // A closed shift has nothing to reconcile and stays closed.
                let called = match before.shift {
                    ShiftState::Closed => ShiftState::Closed,
                    _ => ShiftState::RequiresManualReconciliation,
                };
                assert_eq!(shift, called, "{step:?}: the END unreadable");
                cover("refused end: an answer that cannot be used".into());
            }
            _ if mode == NodeMode::StopMode && before.mode != mode && from_end > 0 => {
                cover(format!(
                    "refused end: a document before it answered {how:?}"
                ));
            }
            _ => {}
        }
    }
}

// ─── the generators ───────────────────────────────────────────────────────────────

fn core(op: Op) -> S3Op {
    S3Op::Core(op)
}

fn aim() -> impl Strategy<Value = Aim> {
    prop_oneof![
        3 => Just(Aim::SignerNotRegistered),
        3 => Just(Aim::SessionRefused),
        2 => Just(Aim::Unreadable),
    ]
}

/// An outage of one or two sales whose delivery is answered at one place, and what comes next.
fn block() -> impl Strategy<Value = Vec<S3Op>> {
    let ruling = |kind| core(Op::OperatorComplete(kind));
    let next = prop_oneof![
        3 => Just(vec![]),
        2 => Just(vec![core(Op::Drain(DpsScript::ack_path()))]),
        2 => Just(vec![core(Op::Reboot), core(Op::GoOnline(DpsScript::ack_path()))]),
        1 => Just(vec![ruling(OperatorResolutionKind::Accepted)]),
        1 => Just(vec![ruling(OperatorResolutionKind::NotAcceptedOffline)]),
        1 => Just(vec![core(Op::HeldResolve(DpsScript::ack_path()))]),
    ];
    let from_end = prop_oneof![6 => Just(0_u8), 2 => Just(1), 1 => Just(2)];
    (1..=2_usize, from_end, aim(), next).prop_map(|(sales, from_end, how, next)| {
        let mut steps = vec![S3Op::GoOffline];
        steps.extend(vec![core(Op::OfflineSell); sales]);
        steps.push(core(Op::GoOnline(DpsScript::aimed(from_end, how))));
        steps.extend(next);
        steps
    })
}

fn placed() -> impl Strategy<Value = (prop::sample::Index, Vec<S3Op>)> {
    (any::<prop::sample::Index>(), block())
}

/// The END answered so that it cannot be used — the register stops with every shift in manual
/// reconciliation — a person's ruling over it, and what comes next. Drawn after everything else of
/// a case, in a third of the cases, so that a stored seed's own steps stay what they were.
pub fn ruled_end() -> impl Strategy<Value = Option<Vec<S3Op>>> {
    let ruling = prop_oneof![
        3 => Just(OperatorResolutionKind::NotAccepted),
        2 => Just(OperatorResolutionKind::Accepted),
        1 => Just(OperatorResolutionKind::NotAcceptedOffline),
    ];
    let next = prop_oneof![
        3 => Just(vec![]),
        1 => Just(vec![core(Op::Drain(DpsScript::ack_path()))]),
        1 => Just(vec![core(Op::Reboot), core(Op::GoOnline(DpsScript::ack_path()))]),
    ];
    let story = (ruling, next).prop_map(|(ruling, next)| {
        let mut steps = vec![
            core(Op::GoOnline(DpsScript::aimed(0, Aim::Unreadable))),
            core(Op::OperatorComplete(ruling)),
        ];
        steps.extend(next);
        steps
    });
    prop::option::weighted(0.34, story)
}

/// [`ruled_end`] at the end of a slice-3 case, over a shift the register itself opened: a fixture's
/// has no opening document, so its state before the stop cannot be derived and it stays.
pub fn then_a_ruled_end(mut steps: Vec<S3Op>, ruled: Option<Vec<S3Op>>) -> Vec<S3Op> {
    let ack = DpsScript::ack_path;
    if let Some(ruled) = ruled {
        steps.extend([
            core(Op::GoOnline(ack())),
            core(Op::OnlineZReport(ack())),
            core(Op::OnlineShiftOpen(ack())),
            S3Op::GoOffline,
            core(Op::OfflineSell),
        ]);
        steps.extend(ruled);
    }
    steps
}

/// A slice-3 case with one or two such deliveries in it.
pub fn s3_case() -> impl Strategy<Value = (Scenario, Vec<S3Op>)> {
    (slice3::s3_case(), prop::collection::vec(placed(), 1..=2)).prop_map(
        |((scenario, mut steps), blocks)| {
            for (at, block) in blocks {
                let at = at.index(steps.len() + 1);
                steps.splice(at..at, block);
            }
            (scenario, steps)
        },
    )
}

/// The two-register stream with such a delivery on one of them, or on each.
pub fn s3_multi_case() -> impl Strategy<Value = Vec<(usize, S3Op)>> {
    let blocks = prop::collection::vec((0..2usize, placed()), 1..=2);
    (slice3::s3_multi_sequence(), blocks).prop_map(|(mut steps, blocks)| {
        for (reg, (at, block)) in blocks {
            let at = at.index(steps.len() + 1);
            steps.splice(at..at, block.into_iter().map(|step| (reg, step)));
        }
        steps
    })
}

/// The end of an outage of several days: the story's own way back put off until the aimed
/// delivery, so detached shifts stand beside the current one. Before it, in a third of the cases, a
/// [`ruled_end`]: the ruling returns the detached shifts with the current one.
pub fn outage_case() -> impl Strategy<Value = OutageCase> {
    (
        outage_days::outage_case(),
        0..=2_u8,
        aim(),
        placed(),
        ruled_end(),
    )
        .prop_map(|(mut case, from_end, how, (at, block), ruled)| {
            let back = case
                .steps
                .iter()
                .position(|step| matches!(step, S3Op::Core(Op::GoOnline(_))))
                .unwrap_or(case.steps.len());
            let aimed = core(Op::GoOnline(DpsScript::aimed(from_end, how)));
            case.steps.insert(back, aimed);
            let after = back + 1 + at.index(case.steps.len() - back);
            case.steps.splice(after..after, block);
            case.steps.splice(back..back, ruled.into_iter().flatten());
            case
        })
}

/// A reality case, and then on every register an outage whose END is refused: the server's own
/// rules never refuse one, so this is a fault on top of them, after everything they judge.
pub fn reality_case() -> impl Strategy<Value = RealityCase> {
    (reality::case(), prop::collection::vec(aim(), 3)).prop_map(|((starts, mut steps), aims)| {
        for (reg, how) in (0_u8..).zip(aims) {
            let doc = |kind| ROp::Doc {
                reg,
                kind,
                who: Who::Opener,
            };
            steps.extend([
                doc(RKind::Open),
                ROp::GoOffline { reg },
                doc(RKind::Sell),
                ROp::EndRefused { reg, how },
            ]);
        }
        (starts, steps)
    })
}
