//! bd `PRRO_GATE-6ax5` — the register the tax service does not know any more: `Op::Deregister` puts
//! it into `DEREGISTERED`, and from there on every step of either alphabet is run for real and held
//! to one rule ([`frozen_step`]) — nothing of the ledger changes and the tax service is not called.

use sqlx::SqlitePool;

use prro::db::models::enums::NodeMode;
use prro::db::models::ids::RequestId;
use prro::db::repositories::ingress_inbox::{self, InboxRow, NewInboxEntry};
use prro::runtime::ingress::replay::{resolve_replay, ReplayResolution};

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
    ground_the_model, hand_over_replayed_row, refusals, run_harness, s3_multi_fixture, s3_rt,
    s3_step_by, start_every_register, time_checks, time_model, tip_guard, CrashState,
};

/// The tables, each with its rows: the register a row belongs to (empty: no register's, the
/// gateway's own) and the row.
pub type Ledger = Vec<(String, Vec<(String, String)>)>;

/// Every row of every table that says something of a register, but for what a refused request, a
/// refused action and a start may write (a start closes the open requests, by their documents):
/// the request box and the journal. The trace of the sends is held by
/// its keys only: the interpreter moves its times by hand (`let_the_resend_window_pass`).
///
/// Whose a row is, its table's columns say: its fiscal number; without one, its document's.
pub async fn whole_ledger(pool: &SqlitePool) -> Ledger {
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
/// predicts the same. A start (the one thing a dead process does) clears the crash bookkeeping, but
/// not the driver's order to leave the scan to the last register's start: the scan reads the whole
/// database, and another register's own start may not have run yet.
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
        *st = CrashState {
            defer_scan: st.defer_scan,
            ..CrashState::default()
        };
    }
    if !st.pending_crash && !st.defer_scan {
        oracle::assert_clean(&ctx.pool).await;
    }
    Some(OpClass::ExpectedNoMutation)
}

/// One step that must do nothing on a register in `mode` — `DEREGISTERED`, or what a suspicion lets
/// through in no mode or not in this one (see `registration`) — run through its real seam, whatever
/// it answers.
///
/// But for one question: under a suspicion the gateway may ask, and a register trading online asks
/// about its own lost code request before a document (`offline_code_replenish::
/// settle_before_document`), whatever becomes of the document. It asks once; an answer that names
/// the request moves the seed to it, and nothing else of the ledger.
pub async fn silent_step(
    ctx: &mut FuzzCtx,
    model: &mut RefModel,
    s3: &mut S3Model,
    step: &S3Op,
    mode: NodeMode,
) {
    let before = held_still(whole_ledger(&ctx.pool).await, ctx.fn_id(), step);
    let (called, asked) = (calls(ctx), ctx.last_calls());
    let may_ask = mode == NodeMode::Online && ctx.unsettled_codes().is_set(ctx.fn_id());
    let struck_off = PeerLedger::lookup(&ctx.pool, ctx.fn_id())
        .is_some_and(|peer| peer.calls_since_struck_off().is_some());
    let names_the_request = !struck_off && s3.settles_a_lost_request(model);
    let settled = ctx.codes_settled_before_a_document().await;
    let answer = match step {
        S3Op::Core(op) => {
            hand_over_replayed_row(ctx, model, op);
            model.suspected = mode != NodeMode::Deregistered;
            let expected = refusals::expected(model, op);
            // The model reads the mode. Of a suspicion it knows the refusal's code and that nothing
            // goes online; a code request, and what an online register would do without it, it does
            // not foretell here. What happened is nothing in all of them, held below — a crossing
            // of a lifted time limit included: the request is refused for the register.
            let adopts = match mode {
                NodeMode::Deregistered => false,
                NodeMode::Offline | NodeMode::GoingOffline => matches!(op, Op::Replenish(_)),
                _ => true,
            };
            if !adopts {
                assert!(
                    matches!(model.apply(op), ExpectedOutcome::NoMutation),
                    "{mode:?}, {op:?}: the model moves"
                );
            }
            let real = Box::pin(interp::run_op(ctx, op)).await;
            refusals::check(expected, &real, op);
            format!("{real:?}")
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
    let asked = ctx.last_calls() - asked;
    assert!(
        asked <= usize::from(may_ask),
        "{mode:?}, {step:?} asked the tax service {asked} times ({answer})"
    );
    // A question to a tax service that struck the register off is counted twice in `calls`.
    let heard = asked * (1 + usize::from(struck_off));
    assert_eq!(
        calls(ctx),
        called + heard,
        "{mode:?}, {step:?} called the tax service ({answer})"
    );
    let moves_the_seed = asked == 1 && names_the_request;
    if asked == 1 {
        assert_eq!(
            ctx.codes_settled_before_a_document().await - settled,
            i64::from(moves_the_seed),
            "{mode:?}, {step:?}: the lost code request ({answer})"
        );
        interp::cover(format!(
            "registration: a lost code request asked about, settled: {moves_the_seed}"
        ));
    }
    let after = held_still(whole_ledger(&ctx.pool).await, ctx.fn_id(), step);
    for (was, is) in before.iter().zip(&after) {
        if moves_the_seed && matches!(&*was.0, "node_state" | "chain_seed_transitions") {
            continue;
        }
        assert_eq!(was, is, "{mode:?}, {step:?} changed the ledger ({answer})");
    }
    if moves_the_seed {
        let request = ctx.newest_confirmed_late_seed().await;
        assert_eq!(ctx.read_seed().await, request, "{step:?}: the seed");
    }
    assert_eq!(ctx.read_node_mode().await, mode);
    if may_ask && !ctx.unsettled_codes().is_set(ctx.fn_id()) {
        ground_the_model(ctx, model, s3).await;
    }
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
/// nothing of the second ([`frozen_step`] holds it); the start settles the second's cut send: the
/// reservation and the stop. Of the first it closes the open requests, and moves nothing else that
/// [`whole_ledger`] holds: a request whose document was issued is `DONE`, and a repeat of its key
/// is answered as before; one the process died with before a document was made is `REJECTED`, and
/// its repeat is told so instead of "in progress" for ever.
#[tokio::test]
async fn a_start_closes_the_open_requests_of_a_deregistered_register_and_moves_nothing_else_of_it()
{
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

    let struck_off = pair[0].0.fn_id().to_string();
    let sale = "idem-fuzz-1";
    request_without_a_document(&pool, &struck_off, sale, "cut-short").await;
    let issued = "OFFLINE_LOCAL_ACK";
    let open = [
        ("SELL", "PROCESSING", issued),
        ("OFFLINE_SESSION_BEGIN", "PROCESSING", issued),
        ("SELL", "REJECTED", "no document"),
        ("SELL", "NEW", "no document"),
    ];
    assert_eq!(requests(&pool, &struck_off).await, open.map(owned));
    let sale_before = asked_again(&pool, &struck_off, sale).await;
    assert!(
        matches!(&sale_before, ReplayResolution::Completed(r) if r.issued_offline),
        "{sale_before:?}"
    );
    let cut_short = asked_again(&pool, &struck_off, "cut-short").await;
    assert!(
        matches!(&cut_short, ReplayResolution::InProgress(e) if e.error_code == "IN_PROGRESS"),
        "{cut_short:?}"
    );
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
    let both = [("delivery_reservation", &*beside), ("node_state", &*beside)];
    assert_eq!(moved, both);
    assert_eq!(pair[1].0.active_held_reservation().await, cut);
    assert_eq!(pair[1].0.read_node_mode().await, NodeMode::StopMode);

    let closed = [
        ("SELL", "DONE", issued),
        ("OFFLINE_SESSION_BEGIN", "DONE", issued),
        ("SELL", "REJECTED", "no document"),
        ("SELL", "REJECTED", "no document"),
    ];
    assert_eq!(requests(&pool, &struck_off).await, closed.map(owned));
    let sale_after = asked_again(&pool, &struck_off, sale).await;
    assert_eq!(sale_after, sale_before, "the repeat of an issued sale");
    let cut_short = asked_again(&pool, &struck_off, "cut-short").await;
    assert!(
        matches!(&cut_short, ReplayResolution::Failed(e) if e.error_code == "INBOX_REJECTED"),
        "{cut_short:?}"
    );
}

/// The two registers after `steps`, then a start of the gateway: the `acting` register's last. With
/// `spoiled` the second register's accepted sale loses its number first, which no start repairs.
async fn started_after(steps: &[(usize, Op)], spoiled: bool, acting: usize) -> Vec<FuzzCtx> {
    let fixture = s3_multi_fixture(time_model::Lifted::default()).await;
    let (mut pairs, mut s3s): (Vec<_>, Vec<_>) = fixture
        .into_iter()
        .map(|(ctx, model, s3)| ((ctx, model), s3))
        .unzip();
    let mut st = CrashState::default();
    for (at, op) in steps {
        let (ctx, model) = &mut pairs[*at];
        let step = S3Op::Core(op.clone());
        let ran = Box::pin(s3_step_by(ctx, model, &mut s3s[*at], &step, &mut st)).await;
        assert!(ran.is_some(), "{op:?} was not run");
    }
    if spoiled {
        pairs[1].0.corrupt_ack_drop_server_fiscal_no().await;
    }
    let start = S3Op::Core(Op::Reboot);
    Box::pin(start_every_register(
        &mut pairs, &mut s3s, acting, &start, &mut st,
    ))
    .await;
    pairs.into_iter().map(|(ctx, _)| ctx).collect()
}

/// The process died over a signed document of one register, beside a deregistered one. The scan of
/// the whole ledger waits for the start of the register that owes it, and then runs: a ledger that
/// is really broken is found by the start itself, whichever register's start is the last.
#[test]
fn the_scan_waits_for_the_last_registers_start_and_then_runs() {
    let steps = [
        (1, Op::OnlineSell(DpsScript::ack_path())),
        (0, Op::Deregister),
        (1, Op::Crash(Stage::Sign)),
    ];
    for acting in [0, 1] {
        s3_rt().block_on(started_after(&steps, false, acting));
        let story = || s3_rt().block_on(started_after(&steps, true, acting));
        let found = std::panic::catch_unwind(std::panic::AssertUnwindSafe(story));
        let said = found.err().expect("a broken ledger was not found");
        let said = said.downcast_ref::<String>().expect("the scan's words");
        assert!(
            said.starts_with("ledger invariant scan found")
                && said.contains("AckWithoutServerFiscalNo"),
            "register {acting} last: {said}"
        );
    }
}

/// A send the process died in becomes its register's hold and stop at the first start of any
/// register: `start_every_register` holds it to the reservation the crash left.
#[tokio::test]
async fn a_cut_send_is_a_hold_whichever_register_starts_first() {
    let steps = [(1, Op::Crash(Stage::Send))];
    for acting in [0, 1] {
        let ctxs = started_after(&steps, false, acting).await;
        assert!(ctxs[1].active_held_reservation().await.is_some());
    }
}

type Request = (String, String, String);

fn owned((operation, status, document): (&str, &str, &str)) -> Request {
    (operation.into(), status.into(), document.into())
}

/// The register's requests in the order they came: what was asked, the row's status, the state of
/// its document.
async fn requests(pool: &SqlitePool, register: &str) -> Vec<Request> {
    sqlx::query_as(
        "SELECT i.operation_type, i.status, COALESCE(fd.state, 'no document') \
         FROM ingress_inbox i LEFT JOIN fiscal_documents fd ON fd.request_id = i.request_id \
         WHERE i.fiscal_number = ? ORDER BY i.rowid",
    )
    .bind(register)
    .fetch_all(pool)
    .await
    .expect("the request box")
}

async fn request_of(pool: &SqlitePool, register: &str, key: &str) -> InboxRow {
    let found = ingress_inbox::find_by_key(pool, register, key).await;
    found.expect("the request box").expect("the request")
}

/// What a repeat of the key is answered: production's own resolver.
async fn asked_again(pool: &SqlitePool, register: &str, key: &str) -> ReplayResolution {
    let row = request_of(pool, register, key).await;
    resolve_replay(&row, pool).await.expect("the answer")
}

/// A request like `like`'s under a new key, taken in and never begun: the process died there.
async fn request_without_a_document(pool: &SqlitePool, register: &str, like: &str, key: &str) {
    let row = request_of(pool, register, like).await;
    let entry = NewInboxEntry {
        request_id: *RequestId::new().as_bytes(),
        fiscal_number: row.fiscal_number,
        protocol: row.protocol,
        operation_type: row.operation_type,
        idempotency_key: key.into(),
        payload_json: row.payload_json,
        payload_sha256_canonical: row.payload_sha256_canonical,
        correlation_id: None,
        signed_by_cashier_id: row.signed_by_cashier_id,
        driver_id: row.driver_id,
        business_ts: row.business_ts,
        total_sum_kop: row.total_sum_kop,
    };
    let taken = ingress_inbox::insert(pool, &entry).await;
    taken.expect("the request is taken in");
}

/// The verdict on a register with undelivered documents: selling offline, and stopped in the middle
/// of the delivery over a document answered `-13`, which rests with its shift where it was.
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
