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
use crate::{
    hand_over_replayed_row, run_harness, s3_multi_fixture, s3_step_by, time_checks, time_model,
    tip_guard, CrashState,
};

/// The tables, each with its rows: the register a row belongs to (empty: no register's, the
/// gateway's own) and the row.
type Ledger = Vec<(String, Vec<(String, String)>)>;

/// Every row of every table that says something of a register, but for what a refused request and
/// a refused action may write: the request box and the journal. The trace of the sends is held by
/// its keys only: the interpreter moves its times by hand (`let_the_resend_window_pass`).
///
/// Whose a row is, its table's columns say: its fiscal number; without one, its document's.
async fn whole_ledger(pool: &SqlitePool) -> Ledger {
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' \
         AND name NOT IN ('_sqlx_migrations', 'ingress_inbox', 'audit_log') ORDER BY name",
    )
    .fetch_all(pool)
    .await
    .expect("the tables");
    let mut all = Vec::with_capacity(tables.len());
    for table in tables {
        let columns: Vec<(String, bool)> =
            sqlx::query_as("SELECT name, pk > 0 FROM pragma_table_info(?)")
                .bind(&table)
                .fetch_all(pool)
                .await
                .expect("the columns");
        let has = |column: &str| columns.iter().any(|(name, _)| name == column);
        let register = if has("fiscal_number") {
            "fiscal_number"
        } else if has("fn") {
            "fn"
        } else if has("document_id") {
            "(SELECT d.fiscal_number FROM fiscal_documents d WHERE d.document_id = t.document_id)"
        } else {
            "''"
        };
        let row: Vec<String> = columns
            .iter()
            .filter(|(_, key)| *key || table != "transport_trace")
            .map(|(name, _)| format!("quote(\"{name}\")"))
            .collect();
        let rows = sqlx::query_as(&format!(
            "SELECT COALESCE({register}, ''), {} FROM \"{table}\" t ORDER BY 1, 2",
            row.join(" || '|' || ")
        ))
        .fetch_all(pool)
        .await
        .expect("the rows");
        all.push((table, rows));
    }
    all
}

/// The ledger `step` on `register` must leave as it is: all of it — but a start is the whole
/// gateway's, and settles what a dead process left of the OTHER registers too (the reservation
/// pass), so of a start only the register's own rows and the gateway's.
fn held_still(mut ledger: Ledger, register: &str, step: &S3Op) -> Ledger {
    if is_start(step) {
        for (_, rows) in &mut ledger {
            rows.retain(|(whose, _)| whose.is_empty() || whose == register);
        }
    }
    ledger
}

fn is_start(step: &S3Op) -> bool {
    matches!(step, S3Op::Core(Op::Reboot | Op::RepeatReboot))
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
    let is_start = is_start(step);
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
    let before = held_still(whole_ledger(&ctx.pool).await, ctx.fn_id(), step);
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
    let after = held_still(whole_ledger(&ctx.pool).await, ctx.fn_id(), step);
    for (was, is) in before.iter().zip(&after) {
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

/// The unseeded run's case (`harness_registration_multi_fn`), shortest form: a register the tax
/// service has struck off beside one the process died in a send of. A step of the first moves
/// nothing of the second; the start settles the second's cut send — the reservation and the stop,
/// and no other row — and nothing of the first ([`frozen_step`] holds both).
#[tokio::test]
async fn a_start_settles_the_register_beside_a_deregistered_one_and_nothing_of_it() {
    let mut pair = s3_multi_fixture(time_model::Lifted::default()).await;
    let mut st = CrashState::default();
    for (at, op) in [
        (0, Op::OfflineSell),
        (1, Op::OnlineSell(DpsScript::ack_path())),
        (0, Op::Deregister),
        (0, Op::OfflineSell),
        (0, Op::Drain(DpsScript::ack_path())),
        (1, Op::Crash(Stage::Send)),
    ] {
        let (ctx, model, s3) = &mut pair[at];
        let _ = Box::pin(s3_step_by(ctx, model, s3, &S3Op::Core(op), &mut st)).await;
    }
    let pool = pair[0].0.pool.clone();
    let beside = pair[1].0.fn_id().to_string();
    let cut = tip_guard::crash_left_reservation(&pool, &beside).await;
    assert!(cut.is_some(), "no send was cut");
    let before = whole_ledger(&pool).await;

    let (ctx, model, s3) = &mut pair[0];
    let start = S3Op::Core(Op::Reboot);
    let _ = Box::pin(s3_step_by(ctx, model, s3, &start, &mut st)).await;

    let after = whole_ledger(&pool).await;
    let mut moved: Vec<(&str, &str)> = Vec::new();
    for ((table, was), (_, is)) in before.iter().zip(&after) {
        let gone = was.iter().filter(|row| !is.contains(row));
        let new = is.iter().filter(|row| !was.contains(row));
        moved.extend(gone.chain(new).map(|(whose, _)| (table.as_str(), &**whose)));
    }
    moved.dedup();
    let both = [
        ("delivery_reservation", &*beside),
        ("node_state", &*beside),
    ];
    assert_eq!(moved, both);
    assert_eq!(pair[1].0.active_held_reservation().await, cut);
    assert_eq!(pair[1].0.read_node_mode().await, NodeMode::StopMode);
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
