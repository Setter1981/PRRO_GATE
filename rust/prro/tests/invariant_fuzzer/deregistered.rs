//! bd `PRRO_GATE-6ax5` — the register the tax service does not know any more: `Op::Deregister` puts
//! it into `DEREGISTERED`, and from there on every step of either alphabet is run for real and held
//! to one rule ([`frozen_step`]) — nothing of the ledger changes and the tax service is not called.

use sqlx::SqlitePool;

use prro::db::models::enums::NodeMode;

use crate::common::scripted_dps::PeerLedger;
use crate::interp::{self, FuzzCtx};
use crate::model::{ExpectedOutcome, RefModel};
use crate::op::{
    Basket, DpsScript, L5Kind, Op, OperatorResolutionKind, PaidShape, PeerTruth, ReplenishLeaf,
    ReturnShape, RoundedReceipt, Stage, WireResponse,
};
use crate::oracle::{self, OpClass};
use crate::slice3::{self, S3Model, S3Op};
use crate::{hand_over_replayed_row, run_harness, time_checks, CrashState};

/// Every row of every table that says something of the register, but for what a refused request and
/// a refused action may write: the request box and the journal. The trace of the sends is counted
/// only: the interpreter moves its times by hand (`let_the_resend_window_pass`).
async fn whole_ledger(pool: &SqlitePool) -> Vec<(String, Vec<String>)> {
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' \
         AND name NOT IN ('_sqlx_migrations', 'ingress_inbox', 'audit_log', 'transport_trace') \
         ORDER BY name",
    )
    .fetch_all(pool)
    .await
    .expect("the tables");
    let mut all = Vec::with_capacity(tables.len() + 1);
    for table in tables {
        let columns: String = sqlx::query_scalar(
            "SELECT group_concat('quote(\"' || name || '\")', ' || ''|'' || ') \
             FROM pragma_table_info(?)",
        )
        .bind(&table)
        .fetch_one(pool)
        .await
        .expect("the columns");
        let rows = sqlx::query_scalar(&format!("SELECT {columns} FROM \"{table}\" ORDER BY 1"))
            .fetch_all(pool)
            .await
            .expect("the rows");
        all.push((table, rows));
    }
    let traced: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM transport_trace")
        .fetch_one(pool)
        .await
        .expect("the trace");
    all.push(("transport_trace".into(), vec![traced.to_string()]));
    all
}

/// The calls the tax service got from the register: every send and `lastChk`, and since it struck
/// the register off, of any kind.
pub fn calls(ctx: &FuzzCtx) -> usize {
    let refused = PeerLedger::lookup(&ctx.pool, ctx.fn_id())
        .and_then(|peer| peer.calls_since_struck_off())
        .unwrap_or(0);
    refused + ctx.send_calls() + ctx.last_calls()
}

/// One step on a deregistered register: run through its real seam, whatever it answers — the ledger
/// is byte for byte what it was, the tax service heard nothing, no document was minted; the model
/// predicts the same. A start (the one thing a dead process does) clears the crash bookkeeping.
pub async fn frozen_step(
    ctx: &mut FuzzCtx,
    model: &mut RefModel,
    s3: &mut S3Model,
    step: &S3Op,
    st: &mut CrashState,
) -> Option<OpClass> {
    let is_start = matches!(step, S3Op::Core(Op::Reboot | Op::RepeatReboot));
    if st.dead_until_reboot && !is_start {
        return None;
    }
    silent_step(ctx, model, s3, step, NodeMode::Deregistered).await;
    if is_start {
        *st = CrashState::default();
    }
    if !st.pending_crash {
        oracle::assert_clean(&ctx.pool).await;
    }
    Some(OpClass::ExpectedNoMutation)
}

/// One step on a register whose `mode` lets nothing through (`DEREGISTERED`, or `BLOCKED` by a
/// suspicion — see `registration`), run through its real seam, whatever it answers.
pub async fn silent_step(
    ctx: &mut FuzzCtx,
    model: &mut RefModel,
    s3: &mut S3Model,
    step: &S3Op,
    mode: NodeMode,
) {
    let before = whole_ledger(&ctx.pool).await;
    let called = calls(ctx);
    let answer = match step {
        S3Op::Core(op) => {
            hand_over_replayed_row(ctx, model, op);
            // The model reads the mode. It calls a crash, and a due automatic Z the mode refuses, a
            // fault ("adopt what happened"); and in a selling mode, and for a code request, it does
            // not know the suspicion. What happened is nothing in all of them, held below.
            let adopts = match mode {
                NodeMode::Deregistered => false,
                NodeMode::Blocked => matches!(
                    op,
                    Op::Crash(_) | Op::CrashSend(_) | Op::AutoZTick | Op::Replenish(_)
                ),
                _ => true,
            };
            if adopts {
                // What it still knows: a limit config lifts, passed by the refused request, is
                // recorded once.
                model.judge_time_under_a_suspicion(op);
            } else {
                assert!(
                    matches!(model.apply(op), ExpectedOutcome::NoMutation),
                    "{mode:?}, {op:?}: the model moves"
                );
            }
            format!("{:?}", Box::pin(interp::run_op(ctx, op)).await)
        }
        S3Op::GoOffline => {
            let answer = slice3::go_offline(ctx).await;
            assert!(answer.is_err(), "{mode:?}: went offline, {answer:?}");
            format!("{answer:?}")
        }
        S3Op::ZBy { senior, script } => {
            let answer = Box::pin(slice3::z_by(ctx, s3, *senior, script)).await;
            assert!(
                matches!(answer, interp::RealOutcome::Refused(_)),
                "{mode:?}: a Z was made, {answer:?}"
            );
            format!("{answer:?}")
        }
        S3Op::OfflineShiftOpenBy(_) => unreachable!("s3_step_by runs it as an OfflineShiftOpen"),
        S3Op::Registration(_) => unreachable!("s3_step runs it before this"),
    };
    for (was, is) in before.iter().zip(whole_ledger(&ctx.pool).await.iter()) {
        assert_eq!(was, is, "{mode:?}, {step:?} changed the ledger ({answer})");
    }
    assert_eq!(
        calls(ctx),
        called,
        "{mode:?}, {step:?} called the tax service ({answer})"
    );
    assert_eq!(ctx.read_node_mode().await, mode);
    time_checks(ctx, model, &format!("{step:?}")).await;
}

/// Every op of the core alphabet, each of its scripts one the tax service would never give now.
fn everything() -> Vec<Op> {
    let ack = DpsScript::ack_path;
    let rounded = RoundedReceipt {
        is_return: false,
        goods_kop: 12_343,
        rounding_kop: -3,
        over_kop: 0,
        split_kop: 0,
        card_kop: 0,
        wrong: None,
    };
    vec![
        Op::OnlineSell(ack()),
        Op::OfflineSell,
        Op::OnlineReturn(ack()),
        Op::OfflineReturn,
        Op::OnlineServiceIn(ack()),
        Op::OnlineServiceOut(ack()),
        Op::OfflineServiceIn,
        Op::OfflineServiceOut,
        Op::OnlineEpz(ack()),
        Op::OfflineEpz,
        Op::OnlineShiftOpen(ack()),
        Op::OfflineShiftOpen,
        Op::XReport,
        Op::L5Probe(L5Kind::Valid),
        Op::PaidSell(PaidShape::ExactCash),
        Op::PaidReturn(ReturnShape::Card),
        Op::Basket(Basket::Excise),
        Op::OnlineSell(DpsScript::not_registered()),
        Op::Rounded(rounded, ack()),
        Op::RoundedRepeat { other: false },
        Op::DuplicateIdemKey,
        Op::Crash(Stage::Sign),
        Op::Crash(Stage::OfflineAck),
        Op::Crash(Stage::Send),
        Op::CrashSend(PeerTruth::Took),
        Op::Reboot,
        Op::GoOnline(ack()),
        Op::Drain(ack()),
        Op::RepeatDrain,
        Op::GoOnlineWithoutBacklog,
        Op::OfflineSellDuringGoingOnline,
        Op::SellWithClosedShift,
        Op::Replenish(ReplenishLeaf::Granted),
        Op::Replenish(ReplenishLeaf::Ambiguous),
        Op::HeldResolve(ack()),
        Op::OperatorComplete(OperatorResolutionKind::Accepted),
        Op::OperatorComplete(OperatorResolutionKind::NotAccepted),
        Op::OperatorComplete(OperatorResolutionKind::NotAcceptedOffline),
        Op::AdvanceClock(25 * 3600),
        Op::AutoZTick,
        Op::OnlineZReport(ack()),
        Op::OfflineZReport,
        Op::Deregister,
        Op::AdvanceClock(40 * 3600),
        Op::RepeatReboot,
        Op::OfflineSell,
    ]
}

/// The verdict on an online register: idle, after a refusal `-13`, with a sale held after a lost
/// answer, and with a send cut by the death of the process.
#[tokio::test]
async fn a_register_deregistered_online_is_frozen() {
    let refused = Op::OnlineSell(DpsScript::not_registered());
    let lost = Op::OnlineSell(DpsScript::lost_with_peer(PeerTruth::NotTook));
    for before in [
        vec![],
        vec![refused],
        vec![lost],
        vec![Op::Crash(Stage::Send)],
    ] {
        let mut ops = vec![Op::OnlineSell(DpsScript::ack_path())];
        ops.extend(before);
        ops.push(Op::Deregister);
        ops.extend(everything());
        let ctx = FuzzCtx::new_online_open_shift().await;
        let ctx = Box::pin(run_harness(&ops, ctx, RefModel::new_online_open_shift())).await;
        assert_eq!(ctx.read_node_mode().await, NodeMode::Deregistered);
    }
}

/// The verdict on a register with undelivered documents: selling offline, and stopped in the middle
/// of the delivery by the refusal `-13`.
#[tokio::test]
async fn a_register_deregistered_with_undelivered_documents_is_frozen() {
    let refused = Op::GoOnline(DpsScript(vec![WireResponse::NotRegistered]));
    for before in [vec![], vec![refused]] {
        let mut ops = vec![Op::OfflineSell, Op::OfflineSell];
        ops.extend(before);
        ops.push(Op::Deregister);
        ops.extend(everything());
        let ctx = FuzzCtx::new_offline_open_shift(6).await;
        let model = RefModel::new_offline_open_shift(6);
        let ctx = Box::pin(run_harness(&ops, ctx, model)).await;
        assert_eq!(ctx.read_node_mode().await, NodeMode::Deregistered);
    }
}
