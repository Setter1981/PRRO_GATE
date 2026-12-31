//! bd `PRRO_GATE-ljsc` — the END of an offline session refused before it has a number, answered so
//! that the answer cannot be used, or a document before it answered so, in every generated lane
//! that has a drain ([`WireResponse::Aimed`]).
//!
//! A definite refusal of the END is the model's own prediction (`RefModel::refuse_the_end`); here
//! are the generators, what the model has no word for (one END until an hour passes) and the hour
//! itself. An hour passes for it only in the settle at the end of a case, where the drain must make
//! the next END by itself: a register left `GOING_ONLINE` over a refused END is a liveness failure
//! there (`terminal_verdict`).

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

/// The local number of the refused END of the session being delivered, if that is its last one.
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

/// An hour passes for the refused END: production measures it by the row's own time, which a
/// trigger keeps, so the trigger is away for the one transaction.
pub async fn an_hour_passes(ctx: &FuzzCtx) {
    let trigger: String =
        sqlx::query_scalar("SELECT sql FROM sqlite_master WHERE name = 'fd_updated_at'")
            .fetch_one(&ctx.pool)
            .await
            .expect("the trigger");
    let aged = format!(
        "UPDATE fiscal_documents SET updated_at = datetime(updated_at, '-{HOUR} seconds') \
         WHERE doc_type = 'OFFLINE_SESSION_END' AND state = 'REJECTED' \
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
    // A known limit (bd `PRRO_GATE-m76n`), admitted (a shift in manual reconciliation is a
    // person's, `is_settled`):
    // `held_session_end::an_end_taken_behind_an_unusable_answer_and_ruled_accepted_rests_for_ever`.
    let accepted = OperatorResolutionKind::Accepted;
    if matches!(step, S3Op::Core(Op::OperatorComplete(kind)) if *kind == accepted)
        && shift == ShiftState::RequiresManualReconciliation
        && before.newest.as_ref().is_some_and(|end| end.1 == "SENDING")
        && now.as_ref().is_some_and(|end| end.1 == "SENT")
    {
        cover("refused end: KNOWN LIMIT m76n, ruled accepted and at rest for ever".into());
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
/// delivery, so detached shifts stand beside the current one.
pub fn outage_case() -> impl Strategy<Value = OutageCase> {
    (outage_days::outage_case(), 0..=2_u8, aim(), placed()).prop_map(
        |(mut case, from_end, how, (at, block))| {
            let back = case
                .steps
                .iter()
                .position(|step| matches!(step, S3Op::Core(Op::GoOnline(_))))
                .unwrap_or(case.steps.len());
            let aimed = core(Op::GoOnline(DpsScript::aimed(from_end, how)));
            case.steps.insert(back, aimed);
            let after = back + 1 + at.index(case.steps.len() - back);
            case.steps.splice(after..after, block);
            case
        },
    )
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
