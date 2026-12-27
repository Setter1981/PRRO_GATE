//! An outage of several days — the lanes in which production's test-only seam is open: a shift may
//! be opened offline beside the register's closing one, which becomes DETACHED.
//!
//! A case is a STORY, not a flat stream: days of receipts, a Z at the evening (or the automatic one
//! past 24 h), a night, the next day's open by a cashier drawn per day — with any op of the slice-3
//! alphabet put in now and then — and then the link's return in one of the ways it can go. A flat
//! stream would almost never put "offline Z, then offline open" in a row twice. The strategy only
//! ORDERS the ops: what each does is still the model's prediction, step by step, under the full
//! oracle stack, and every step also holds the model's list of detached shifts to production's own
//! read of it ([`check_detached`]).

use proptest::prelude::*;

use prro::db::repositories::shifts;

use crate::interp::{self, FuzzCtx};
use crate::model::{DetachedShift, RefModel, FIXTURE_CASHIER};
use crate::op::{DpsScript, Op, OperatorResolutionKind, WireResponse};
use crate::slice3::{s3_op, S3Op};
use crate::time_model::Lifted;

/// The cashiers a day's shift may be opened by; the first opened every fixture shift.
pub const CASHIERS: [&str; 3] = [FIXTURE_CASHIER, "fuzz-outage-2", "fuzz-outage-3"];

pub fn cashier(index: u8) -> &'static str {
    CASHIERS[usize::from(index) % CASHIERS.len()]
}

/// The model's detached shifts are production's own read of them (`shifts::detached_for_fn`):
/// the same shifts in the same order, each in the predicted state, opened by the predicted
/// cashier, with the predicted closing document.
pub async fn check_detached(ctx: &FuzzCtx, model: &RefModel, label: &str) {
    let rows = shifts::detached_for_fn(&ctx.pool, ctx.fn_id())
        .await
        .expect("the detached shifts");
    let mut real = Vec::with_capacity(rows.len());
    for row in rows {
        let closing_lnd: Option<i64> = sqlx::query_scalar(
            "SELECT MAX(lnd) FROM fiscal_documents WHERE shift_id = ? \
               AND doc_type IN ('Z_REPORT', 'SHIFT_CLOSE') \
               AND state NOT IN ('ABORTED', 'REJECTED', 'CANCELLED')",
        )
        .bind(prro::db::types::DbShiftId(row.shift_id))
        .fetch_one(&ctx.pool)
        .await
        .expect("the detached shift's closing document");
        real.push(DetachedShift {
            closing_lnd: closing_lnd.unwrap_or(0),
            state: row.state,
            opener: row.opened_by_cashier_id.as_str().to_string(),
        });
    }
    assert_eq!(
        real, model.detached,
        "detached shifts after {label}: production's (left) are not the model's"
    );
    if !real.is_empty() {
        interp::cover(format!("outage: {} detached", real.len()));
    }
}

/// One register's story and the register it starts on.
#[derive(Debug, Clone)]
pub struct OutageCase {
    pub codes: i64,
    pub carry: bool,
    pub lifted: Lifted,
    pub steps: Vec<S3Op>,
}

fn core(op: Op) -> S3Op {
    S3Op::Core(op)
}

/// One receipt (or none that issues) of an offline day.
fn receipt() -> impl Strategy<Value = Op> {
    prop_oneof![
        5 => Just(Op::OfflineSell),
        1 => Just(Op::OfflineReturn),
        1 => Just(Op::OfflineServiceIn),
        1 => Just(Op::OfflineServiceOut),
        1 => Just(Op::OfflineEpz),
        1 => crate::strategy::paid_shape().prop_map(Op::PaidSell),
        1 => Just(Op::XReport),
    ]
}

/// How a day ends: hours and a Z, the automatic Z past 24 h, or no Z at all.
fn evening() -> impl Strategy<Value = Vec<S3Op>> {
    prop_oneof![
        7 => (28_800_i64..=50_400).prop_map(|s| vec![
            core(Op::AdvanceClock(s)),
            core(Op::OfflineZReport),
        ]),
        2 => (86_400_i64..=93_600).prop_map(|s| vec![
            core(Op::AdvanceClock(s)),
            core(Op::AutoZTick),
        ]),
        1 => Just(Vec::new()),
    ]
}

/// One day: receipts, now and then a step of the whole alphabet, the evening, the night, and the
/// next day's open.
fn day() -> impl Strategy<Value = Vec<S3Op>> {
    (
        prop::collection::vec(receipt(), 0..=2),
        prop::option::weighted(0.12, s3_op()),
        evening(),
        36_000_i64..=50_400,
        prop::bool::weighted(0.08),
        0..CASHIERS.len(),
    )
        .prop_map(|(receipts, any_op, evening, night, restart, opener)| {
            let mut steps: Vec<S3Op> = receipts.into_iter().map(core).collect();
            steps.extend(any_op);
            steps.extend(evening);
            steps.push(core(Op::AdvanceClock(night)));
            if restart {
                steps.push(core(Op::Reboot));
            }
            steps.push(S3Op::OfflineShiftOpenBy(
                u8::try_from(opener).expect("a small index"),
            ));
            steps
        })
}

/// The link returns: the drain in one try, or stopped / held / unanswered first and then what a
/// person and the register do about it.
fn the_link_returns() -> impl Strategy<Value = Vec<S3Op>> {
    let all = || core(Op::GoOnline(DpsScript::ack_path()));
    let stopped = prop_oneof![
        3 => Just(DpsScript::send_then_reject()),
        1 => Just(DpsScript::superseded_tip()),
        2 => Just(DpsScript::send_ack_then_last_not_found()),
        1 => Just(DpsScript(vec![WireResponse::Timeout])),
    ];
    let person = prop_oneof![
        3 => Just(core(Op::OperatorComplete(OperatorResolutionKind::Accepted))),
        3 => Just(core(Op::OperatorComplete(OperatorResolutionKind::NotAcceptedOffline))),
        1 => Just(core(Op::OperatorComplete(OperatorResolutionKind::NotAccepted))),
        1 => Just(core(Op::HeldResolve(DpsScript::ack_path()))),
        1 => Just(S3Op::ZBy { senior: true, script: DpsScript::ack_path() }),
    ];
    prop_oneof![
        5 => Just(vec![all()]),
        4 => (stopped, prop::collection::vec(person, 1..=3), any::<bool>()).prop_map(
            move |(script, person, reboot)| {
                let mut steps = vec![core(Op::GoOnline(script))];
                if reboot {
                    steps.push(core(Op::Reboot));
                }
                steps.extend(person);
                steps.push(all());
                steps
            }
        ),
        1 => Just(Vec::new()),
    ]
}

fn regime() -> impl Strategy<Value = Lifted> {
    prop_oneof![
        3 => Just(Lifted { session_36h: true, month_168h: true }),
        2 => crate::strategy::lifted(),
    ]
}

fn story() -> impl Strategy<Value = Vec<S3Op>> {
    (
        prop::collection::vec(day(), 1..=4),
        prop::collection::vec(receipt(), 0..=2),
        the_link_returns(),
        prop::collection::vec(s3_op(), 0..=2),
    )
        .prop_map(|(days, last_receipts, returns, after)| {
            let mut steps: Vec<S3Op> = days.into_iter().flatten().collect();
            steps.extend(last_receipts.into_iter().map(core));
            steps.extend(returns);
            steps.extend(after);
            steps
        })
}

/// The pool: enough for every day of the story in most cases, short in the rest.
fn codes() -> impl Strategy<Value = i64> {
    prop_oneof![3 => 20_i64..=32, 1 => 4_i64..=14]
}

/// The one-register lane. Baskets and rounded receipts are put between the steps by the pure
/// functions the other lanes use; time is the story's own.
pub fn outage_case() -> impl Strategy<Value = OutageCase> {
    (codes(), any::<bool>(), regime(), story()).prop_map(|(codes, carry, lifted, steps)| {
        let steps = crate::strategy::with_baskets(steps, |_, b| core(Op::Basket(b)));
        let steps = crate::strategy::with_rounding(steps, |_| 0, |_, op| core(op));
        OutageCase {
            codes,
            carry,
            lifted,
            steps,
        }
    })
}

/// What the second register does meanwhile: online work, its shift closed (which frees its
/// cashier) or left open, an outage of its own.
fn neighbour() -> impl Strategy<Value = Vec<S3Op>> {
    let ack = DpsScript::ack_path;
    (
        prop::bool::weighted(0.7),
        prop::bool::weighted(0.7),
        prop::collection::vec(
            prop_oneof![
                3 => (0..CASHIERS.len()).prop_map(|c| S3Op::OfflineShiftOpenBy(
                    u8::try_from(c).expect("a small index")
                )),
                2 => receipt().prop_map(core),
                2 => Just(core(Op::OfflineZReport)),
                1 => Just(core(Op::GoOnline(DpsScript::ack_path()))),
                1 => s3_op(),
            ],
            1..=8,
        ),
    )
        .prop_map(move |(closes, goes_offline, rest)| {
            let mut steps = vec![core(Op::OnlineSell(ack()))];
            if closes {
                steps.push(core(Op::OnlineZReport(ack())));
            }
            if goes_offline {
                steps.push(S3Op::GoOffline);
            }
            steps.extend(rest);
            steps
        })
}

/// The two-register lane: register 0's story and register 1's, each in its own order, merged.
#[derive(Debug, Clone)]
pub struct TwoRegisterCase {
    pub codes: i64,
    pub carry: bool,
    pub lifted: Lifted,
    pub steps: Vec<(usize, S3Op)>,
}

pub fn two_register_case() -> impl Strategy<Value = TwoRegisterCase> {
    (
        codes(),
        any::<bool>(),
        regime(),
        story(),
        neighbour(),
        prop::collection::vec(prop::bool::weighted(0.4), 64),
    )
        .prop_map(|(codes, carry, lifted, first, second, second_goes)| {
            let mut first = first.into_iter().peekable();
            let mut second = second.into_iter().peekable();
            let mut steps = Vec::new();
            for second_next in second_goes.into_iter().chain(std::iter::repeat(false)) {
                let next = if second_next {
                    second
                        .next()
                        .map(|op| (1, op))
                        .or_else(|| first.next().map(|op| (0, op)))
                } else {
                    first
                        .next()
                        .map(|op| (0, op))
                        .or_else(|| second.next().map(|op| (1, op)))
                };
                match next {
                    Some(step) => steps.push(step),
                    None => break,
                }
            }
            let steps = crate::strategy::with_baskets(steps, |(r, _), b| (*r, core(Op::Basket(b))));
            TwoRegisterCase {
                codes,
                carry,
                lifted,
                steps,
            }
        })
}
