//! Operation-sequence generator (Task 3 Part B) — a shrink-first intent stream.
//!
//! `op_sequence()` produces a FLAT `Vec<Op>` of intents (each op + its
//! `DpsScript`) with NO `prop_filter` / precondition-gating: admissibility is
//! classified by the interpreter at RUNTIME (an out-of-precondition intent
//! degrades to a no-op, it is NOT filtered out of the sample space).  This keeps
//! shrinking clean — proptest can drop any element to minimize a failing case.
//! A filter-heavy or deeply-stateful `prop_flat_map` generator is forbidden as
//! the primary path (poor shrink paths).  Invalid / re-entry ops are first-class
//! intents in the stream.

use proptest::prelude::*;

use crate::op::{
    Basket, DpsScript, L5Kind, Op, OperatorResolutionKind, PaidShape, PeerTruth, ReplenishLeaf,
    ReturnShape, RoundedReceipt, Stage, WireResponse, WrongRounding,
};

/// The result-able wire-response shapes for a wire op.  `timeout_at_call` is
/// intentionally EXCLUDED — the timeout SCENARIO is realized via `Crash`
/// drop-injection, not a queued response.
fn dps_script() -> impl Strategy<Value = DpsScript> {
    prop_oneof![
        Just(DpsScript::ack_path()),
        Just(DpsScript::send_ack_then_last_not_found()),
        Just(DpsScript::send_then_reject()),
        Just(DpsScript::superseded_tip()),
        Just(DpsScript::bad_hash_prev()),
        // CS-3 Slice E — APPENDED LAST (corpus seed indices preserved): a parsed unnamed non-zero
        // status → UnknownStatus → ProbeRequired HELD. `-4` is the effect-class representative; the
        // directed corpus (`directed_unknown_status_probe.rs` + the fuzzer's directed pins) covers
        // `-17` / outside-enum. Feeds the REAL decode via `interp::load_script` obs-override.
        Just(DpsScript::unknown_status(-4)),
        // Peer-tip axis PHASE C-2 — APPENDED LAST (corpus seed indices preserved): the HELD leaf
        // whose PEER-side truth the generator names. Client-side it is `Superseded` byte for byte,
        // so it adds no new production contract to verify; what it adds is that the model's peer
        // mirror keeps asserting THROUGH the hold instead of falling silent (`peer_unknown`).
        // Both branches are emitted: `NotTook` keeps the two sides in agreement (so every
        // downstream assertion stays live), `Took` manufactures a KNOWN divergence — the shape an
        // operator's `Accepted` claim resolves correctly and a `NotAcceptedOffline` claim cannot
        // (spec §5, the C.1 constraint).
        Just(DpsScript::held_with_peer(PeerTruth::Took)),
        Just(DpsScript::held_with_peer(PeerTruth::NotTook)),
    ]
}

/// Tier-1 shift/Z generator slice.  ACK is the happy path; `Ack, NotFound`
/// covers the D5 held-at-SENT path; Reject exercises the shift RMR lane.
///
/// RAGE W1 (PRRO_GATE-eid resolved): `Superseded` is now exercised on live
/// SHIFT_OPEN / Z_REPORT sends.  Contract adjudicated (prod=correct, model=gap):
/// prod routes `ServerFiscalIdMismatch` doc-type-agnostically to
/// `ErrorRetryable` (`error_routing.rs:350`, `WrapperBug`, CRITICAL — W9
/// escalates to RMR downstream, NOT at send).  The doc-state prediction was
/// already right — `online_outcome_state`'s `_` arm returns `ErrorRetryable`
/// (`model.rs:1464`), no seed advance, no `Rejected` RMR escalation.  The gap
/// was `shift_state`: prod stamps the mid-lifecycle state at ACQUIRE
/// (SHIFT_OPEN → `Opening`, `stage_acquire.rs:883-910`; Z_REPORT → `Closing`,
/// `stage_acquire.rs:917-935`) and the confirm edge runs ONLY on
/// `WireDecision::Sent` (`stage_send.rs:1758`), so a retryable send leaves the
/// shift resting at `Opening` / `Closing` (no rollback).  The model's
/// `apply_online_shift_open` / `apply_online_z_report` previously left the
/// shift at its PRE-op state (`Closed` / `Opened`) on the `ErrorRetryable`
/// fall-through — fixed to persist the acquire-time mid-state (TEST-ONLY model
/// change; the Ack / [Ack,NotFound] / Reject arms are unchanged).
fn shift_dps_script() -> impl Strategy<Value = DpsScript> {
    prop_oneof![
        Just(DpsScript::ack_path()),
        Just(DpsScript::send_ack_then_last_not_found()),
        Just(DpsScript::send_then_reject()),
        Just(DpsScript::superseded_tip()),
        // CS-3 Slice E — APPENDED LAST: SHIFT_OPEN / Z_REPORT also meet the UnknownStatus leaf
        // (doc-type-agnostic — `-4` is not the `-2/-15` close-shift split). ProbeRequired HELD.
        Just(DpsScript::unknown_status(-4)),
    ]
}

/// One `Op` intent.  `Crash` is drawn from the wire stages {Send, Kvt1}
/// (drop-injection: the in-flight wire future drops — TRANSPORT collapse; the
/// process may live on, so later ops legitimately run) and, since U3, the
/// stage-composition stages {Sign, OfflineAck} (the pipeline runs to a
/// committed-envelope boundary and STOPS — PROCESS death, so the harness
/// enforces "no new op until the resolving Reboot": dead-until-reboot in
/// `run_harness`).  That realism is what makes generative emission safe —
/// pre-U3 a `[Crash(Sign), OnlineSell, …]` buried the SIGNED doc under later
/// issuance, an unreachable production state (single-writer +
/// boot-recon-before-serve), so Crash(Sign) was directed-only.
/// `Crash(OfflineAck)` reaches the #192 birth-site window generatively.
/// {Finalize} is DEFERRED (its true window sits inside `inline::run`'s private
/// ladder — see the interp dispatch comment); {Acquire, Kvt2, Drain} stay
/// unimplemented; none of those is generated, so no generated op can hit
/// `unimplemented!`.
///
/// Paid receipts (audit 2026-12-13 row 20, F12) — the core alphabet below, one weight unit per
/// arm as before (29 arms), plus the paid SELL / RETURN family weighted up so a short sequence
/// meets change, card legs and the refusals next to the fixture's one-cash-leg receipts.
pub fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        29 => core_op(),
        3 => paid_shape().prop_map(Op::PaidSell),
        1 => return_shape().prop_map(Op::PaidReturn),
        // Lost answer (audit row 10, F10) — APPENDED LAST. Weighted so a 256-case run of the
        // online lane meets a held resend several times (pinned by
        // `lost_answer_and_paid_receipts_meet_their_paths`): a lost answer needs an accepted
        // document before it (the resend door opens only on the predecessor) and a resolver
        // pass after it.
        4 => lost_answer_op(),
        4 => held_resolve_script().prop_map(Op::HeldResolve),
    ]
}

/// A document whose answer is lost with the service alive, annotated with the server's truth:
/// mostly sales, some service cash-in (both resolvable by the held resolver).
fn lost_answer_op() -> impl Strategy<Value = Op> {
    let truth = || prop_oneof![Just(PeerTruth::Took), Just(PeerTruth::NotTook)];
    prop_oneof![
        3 => truth().prop_map(|t| Op::OnlineSell(DpsScript::lost_with_peer(t))),
        1 => truth().prop_map(|t| Op::OnlineServiceIn(DpsScript::lost_with_peer(t))),
    ]
}

/// The answer to the held resolver's resend (consumed only when it resends): accepted, or lost
/// again with the server's truth.
fn held_resolve_script() -> impl Strategy<Value = DpsScript> {
    prop_oneof![
        3 => Just(DpsScript(vec![WireResponse::Ack])),
        1 => Just(DpsScript::lost_with_peer(PeerTruth::NotTook)),
        1 => Just(DpsScript::lost_with_peer(PeerTruth::Took)),
    ]
}

/// The paid SELL shapes: five that convert (exact cash, change from one cash leg, card only,
/// card + cash with change from the cash leg, two cash legs) and the two refused ones.
pub fn paid_shape() -> impl Strategy<Value = PaidShape> {
    prop_oneof![
        Just(PaidShape::ExactCash),
        Just(PaidShape::OverpaidCash),
        Just(PaidShape::CardOnly),
        Just(PaidShape::CardAndCashWithChange),
        Just(PaidShape::TwoCashLegs),
        Just(PaidShape::ChangeExceedsCash),
        Just(PaidShape::DeclaredTotalMismatch),
    ]
}

/// The paid RETURN shapes.
pub fn return_shape() -> impl Strategy<Value = ReturnShape> {
    prop_oneof![
        Just(ReturnShape::Cash),
        Just(ReturnShape::Card),
        Just(ReturnShape::CardAndCash),
    ]
}

/// The alphabet before the paid receipts (one arm, one weight unit).
fn core_op() -> impl Strategy<Value = Op> {
    prop_oneof![
        // ── valid (wire ops carry a DpsScript) ──
        dps_script().prop_map(Op::OnlineSell),
        Just(Op::OfflineSell),
        // PR-R-fuzz — Return ops carry the same weight as their Sell twins, so
        // Return / mixed SELL+RETURN sequences really appear in runs (asserted
        // by `generator_emits_online_and_offline_returns`).
        dps_script().prop_map(Op::OnlineReturn),
        Just(Op::OfflineReturn),
        // Tier-1 shift/Z surface.  These stay flat intents too: if the current
        // node mode/shift precondition is wrong, the interpreter/model classify
        // the refusal or no-op at runtime instead of filtering the sample space.
        shift_dps_script().prop_map(Op::OnlineShiftOpen),
        Just(Op::OfflineShiftOpen),
        shift_dps_script().prop_map(Op::OnlineZReport),
        Just(Op::OfflineZReport),
        dps_script().prop_map(Op::GoOnline),
        dps_script().prop_map(Op::Drain),
        Just(Op::Reboot),
        // ── crash — wire drop-injection {Send, Kvt1} + stage-composition
        //    process-death {Sign, OfflineAck} (dead-until-reboot realism) ──
        prop_oneof![
            Just(Stage::Send),
            Just(Stage::Kvt1),
            Just(Stage::Sign),
            Just(Stage::OfflineAck)
        ]
        .prop_map(Op::Crash),
        // ── invalid / re-entry / replay (first-class intents) ──
        Just(Op::RepeatDrain),
        Just(Op::RepeatReboot),
        Just(Op::DuplicateIdemKey),
        Just(Op::GoOnlineWithoutBacklog),
        Just(Op::OfflineSellDuringGoingOnline),
        Just(Op::SellWithClosedShift),
        // L3 service cash-in/out — APPENDED AFTER existing ops to preserve
        // regression-seed indices (proptest encodes by prop_oneof! position;
        // inserting before existing arms would re-decode saved seeds to wrong ops).
        // guard-3b cash-floor fires on online ServiceOut with empty drawer (model
        // predicts NoMutation; differential detects mismatch).
        dps_script().prop_map(Op::OnlineServiceIn),
        dps_script().prop_map(Op::OnlineServiceOut),
        Just(Op::OfflineServiceIn),
        Just(Op::OfflineServiceOut),
        // EPZ — видача готівки за ЕПЗ.  APPENDED AFTER service-io (same
        // seed-index-preservation rule).  guard-3c cash-floor fires on online
        // EPZ with an insufficient drawer (model predicts NoMutation; the
        // differential detects any mismatch); a non-terminal EPZ blocks Z-close.
        dps_script().prop_map(Op::OnlineEpz),
        Just(Op::OfflineEpz),
        // L5 — input-guard probe.  APPENDED LAST (same seed-index-preservation
        // rule).  Each violation kind drives a SELL through convert_to_signer_payload
        // so the pre-inbox guard actually fires (model → NoMutation; the harness's
        // ExpectedNoMutation "minted no row" assertion is the durable teeth); the
        // Valid kind converts + issues (model → Mutated, differential-checked).
        prop_oneof![
            Just(L5Kind::OverCap),
            Just(L5Kind::ZeroPrice),
            Just(L5Kind::ZeroPayment),
            Just(L5Kind::Underpaid),
            Just(L5Kind::Valid),
        ]
        .prop_map(Op::L5Probe),
        // L6 — X-report (поточний звіт).  APPENDED LAST (same seed-index-
        // preservation rule).  A pure read carrying no DpsScript, insertable at
        // ANY point: the model predicts NoMutation and the harness asserts the
        // side-effect-free set + turnover snapshot == model totals.  Reverting
        // the side-effect-free property (making X consume an lnd / write a row)
        // makes a seeded harness with Op::XReport go RED — the durable teeth.
        Just(Op::XReport),
        // CS-3 operator-completion (1b) — APPENDED LAST (same seed-index-preservation rule).  A
        // no-op refusal when no held reservation rests (interp guards → no prop_filter), so it is a
        // first-class intent insertable ANYWHERE: the generator combines it with arbitrary
        // HELD/crash/reboot/stale prehistory.  When a hold DOES rest, it drives the REAL
        // `resolve_operator_pending` and the release oracle asserts the anti-BRICK witness — the
        // "next document passes after completion" half of the property.
        // 1b generates `Accepted` + `NotAccepted` + `NotAcceptedOffline` — the kinds that resolve a
        // hold WITHOUT an operator-supplied seed.  `NotAcceptedOffline` on an OFFLINE-origin hold
        // RELEASES with an OLA-cohort cancel + a chain rewind to the held doc's own `previous_hash`
        // (delivery_reservation.rs); on an ONLINE-origin hold it REFUSES (origin cross-check).  Its
        // generative release is re-enabled now that `invariant_scan` is cohort-cancel-aware (bd
        // PRRO_GATE-2nk: `active_chain_tip` + the marker re-anchor no longer false-positive on the
        // rewound cohort).  One kind stays EXCLUDED:
        //   - `MacReseed`: needs the operator's CORRECTED chain seed.  A generatively-arbitrary seed
        //     produces a `ChainSeedMismatch` (the fuzzer surfaced this — prod does NOT validate the
        //     operator's seed against the expected chain tip, so a wrong seed corrupts the chain; a
        //     potential hardening finding, docs/CS3_FUZZER_ORACLE_DOSSIER.md).  A valid-seed MacReseed
        //     is directed-only.
        prop_oneof![
            Just(OperatorResolutionKind::Accepted),
            Just(OperatorResolutionKind::NotAccepted),
            Just(OperatorResolutionKind::NotAcceptedOffline),
        ]
        .prop_map(Op::OperatorComplete),
        // bd PRRO_GATE-hpc / 2ds — T=112 replenish, APPENDED LAST (corpus-index preservation).
        // The only op that moves the chain seed WITHOUT minting a document, so it is what exercises
        // the durable witness (migration 040) and the `active_chain_tip` fold generatively — composed
        // with crashes, drains, operator completions and reports rather than by directed tests alone.
        //
        // Only the two DECIDED leaves are emitted.  `RULING 2` §4 pins the ambiguous /
        // transport-timeout branch as known-red until a live capture lands (bd PRRO_GATE-2ds, blocked
        // on the operator): emitting it would pin a contract that has no evidence behind it yet.
        prop_oneof![
            Just(ReplenishLeaf::Granted),
            Just(ReplenishLeaf::ServerReject),
            // Peer-tip axis PHASE D — APPENDED LAST (corpus-index preservation). The reply is lost
            // after DPS processed the request: our side records nothing, the peer re-bases. Held
            // back until now not because the contract was unknown (the live capture landed in #351)
            // but because the harness had no peer to move — see `ReplenishLeaf::Ambiguous`.
            Just(ReplenishLeaf::Ambiguous),
            // 2026-12-21 — APPENDED LAST (corpus-index preservation). The answer lost AND the
            // question that follows it unanswered: the register holds an outstanding ambiguity
            // that a later replenish settles first.
            Just(ReplenishLeaf::AmbiguousUnasked),
        ]
        .prop_map(Op::Replenish),
        // Peer-tip axis PHASE C-2 — APPENDED LAST (corpus-index preservation). `Crash(Send)` with
        // the peer's truth named: its scripted leaf is provably never consumed (the hang hook
        // precedes the pop), so the choice cannot ride on the script and gets its own dimension.
        // The plain `Crash(Send)` above stays — it is the "nobody can say" case, and both are real.
        prop_oneof![Just(PeerTruth::Took), Just(PeerTruth::NotTook)].prop_map(Op::CrashSend),
    ]
}

/// Print oracle — the share of steps a basket is put before ([`with_baskets`]), in percent.
const BASKET_PERCENT: u64 = 15;

/// Print oracle — the basket put before step `i` of a case whose drawn steps read `case`
/// (their `Debug` form), if any: an FNV-1a hash of the two decides, so the basket is a pure
/// function of what was drawn and takes NO draw of its own.
fn basket_at(case: &str, i: usize) -> Option<Basket> {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in case.bytes().chain(i.to_le_bytes()) {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    let kind =
        [Basket::Excise, Basket::NoVat, Basket::Mixed, Basket::Plain][((h >> 32) % 4) as usize];
    (h % 100 < BASKET_PERCENT).then_some(kind)
}

/// Print oracle — put an [`Op::Basket`] step (made by `basket_step` from the step it precedes,
/// so a routed lane routes it to the same register) before some steps of a drawn case.
///
/// Why not an `op()` arm: an arm re-rolls every draw after it — the regression corpus decodes to
/// other sequences, and the deterministic coverage pins (the lost-answer / paid-receipt pin, the
/// density pins) meet other counts (measured: an arm of weight 1 took the lost-answer slice's
/// held resends from 5 to 1 in its 384 deterministic cases, under its floor of 3). A pure
/// function of the drawn case leaves every draw where it was: every seed and every pin decodes
/// to the same steps as without the baskets, plus the no-mutation basket steps.
pub fn with_baskets<T: std::fmt::Debug>(
    steps: Vec<T>,
    basket_step: impl Fn(&T, Basket) -> T,
) -> Vec<T> {
    let case = format!("{steps:?}");
    let mut out = Vec::with_capacity(steps.len() * 2);
    for (i, step) in steps.into_iter().enumerate() {
        if let Some(b) = basket_at(&case, i) {
            out.push(basket_step(&step, b));
        }
        out.push(step);
    }
    out
}

/// A flat intent-stream of 1..=8 ops — shrink-first, no precondition gating. The print oracle's
/// baskets are put between them by a pure function of the drawn ops ([`with_baskets`]), and so
/// are the time steps ([`with_time`]) and the cash-rounding steps ([`with_rounding`]).
pub fn op_sequence() -> impl Strategy<Value = Vec<Op>> {
    prop::collection::vec(op(), 1..=8).prop_map(|ops| {
        let steps = with_baskets(ops, |_, b| Op::Basket(b));
        let steps = with_time(steps, |_, op| op);
        with_rounding(steps, |_| 0, |_, op| op)
    })
}

/// W6 slice 2b — the multi-FN intent-stream: each op is routed to one of two tenants by index.
/// A NEW strategy fn (appended, its own capstone + regression namespace) rather than a changed
/// `op_sequence`: the single-FN corpus indices must keep decoding to the same ops.  Sequences
/// run a little longer (1..=10) than the single-FN lane so a two-tenant interleave still gives
/// each tenant a usable share. A basket goes to the register of the step it precedes, and so does
/// a time step (the clock itself is the case's, whoever's step it is).
pub fn multi_fn_op_sequence() -> impl Strategy<Value = Vec<(usize, Op)>> {
    prop::collection::vec((0..2usize, op()), 1..=10).prop_map(|steps| {
        let steps = with_baskets(steps, |(r, _), b| (*r, Op::Basket(b)));
        let steps = with_time(steps, |(r, _), op| (*r, op));
        with_rounding(steps, |(r, _)| *r, |(r, _), op| (*r, op))
    })
}

// ─── The time axis (PRRO_GATE-91b) ───

/// The share of steps a time step is put before ([`with_time`]), in percent — about two per case.
const TIME_PERCENT: u64 = 40;

/// The ranges [`Op::AdvanceClock`] moves the clock by, in seconds: a mix in which every limit is
/// within reach of an 8–10 step case — minutes, about an hour, 23–25 h (the 24 h shift limit from
/// either side), 36–40 h (the session), several days (the 168 h month; up to 23 days, so a case
/// started on 9 June crosses the Kyiv month boundary of 30 June 21:00 UTC in one step or two).
pub const ADVANCE_RANGES: [(i64, i64); 5] = [
    (60, 3_540),
    (3_000, 4_200),
    (82_800, 90_000),
    (129_600, 144_000),
    (172_800, 1_987_200),
];

/// The time step put before step `i` of a case whose steps read `case` (their `Debug` form), if
/// any: an FNV-1a hash of the two (salted apart from the baskets') picks it — an advance from one
/// of [`ADVANCE_RANGES`] (five in six) or the automatic Z's tick (one in six). A pure function of
/// what was drawn, like [`basket_at`], and for the same reason: no draw of its own, so every seed
/// and every deterministic pin decodes to the steps it decoded to before the time axis, plus the
/// time steps.
fn time_at(case: &str, i: usize) -> Option<Op> {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in b"time axis"
        .iter()
        .copied()
        .chain(case.bytes())
        .chain(i.to_le_bytes())
    {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    if h % 100 >= TIME_PERCENT {
        return None;
    }
    let pick = (h >> 16) % 6;
    let Some(&(lo, hi)) = ADVANCE_RANGES.get(pick as usize) else {
        return Some(Op::AutoZTick);
    };
    let span = u64::try_from(hi - lo + 1).expect("an advance range is ordered");
    Some(Op::AdvanceClock(
        lo + i64::try_from((h >> 24) % span).expect("a span fits"),
    ))
}

/// Put a time step (made by `time_step` from the step it precedes, so a routed lane routes an
/// automatic Z to that step's register) before some steps of a drawn case ([`time_at`]).
pub fn with_time<T: std::fmt::Debug>(steps: Vec<T>, time_step: impl Fn(&T, Op) -> T) -> Vec<T> {
    let case = format!("{steps:?}");
    let mut out = Vec::with_capacity(steps.len() * 2);
    for (i, step) in steps.into_iter().enumerate() {
        if let Some(op) = time_at(&case, i) {
            out.push(time_step(&step, op));
        }
        out.push(step);
    }
    out
}

// ─── Cash rounding ───

/// The share of steps a cash-rounding story is put before ([`with_rounding`]), in percent —
/// about one per case.
const ROUNDING_PERCENT: u64 = 18;

/// Numbers read off one hash: a splitmix64 stream, so a step's amounts do not repeat its choice.
pub struct Bits(u64);

impl Bits {
    /// The stream of step `i` of the case whose steps read `case`.
    pub fn of(salt: &str, case: &str, i: usize) -> Self {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for b in salt.bytes().chain(case.bytes()).chain(i.to_le_bytes()) {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
        Self(h)
    }

    /// A number of `0..n`.
    pub fn below(&mut self, n: u64) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        (z ^ (z >> 31)) % n
    }

    /// A number of `lo..=hi`.
    fn kop(&mut self, lo: i64, hi: i64) -> i64 {
        lo + i64::try_from(self.below(u64::try_from(hi - lo + 1).expect("ordered"))).expect("fits")
    }
}

/// The rounding the National Bank's table gives a total (what a till asks for by itself): to the
/// nearest 50 kopecks. The gateway does not demand it.
fn table_rounding(goods_kop: i64) -> i64 {
    let tail = goods_kop % 100;
    match tail {
        1..=24 => -tail,
        25..=74 => 50 - tail,
        75..=99 => 100 - tail,
        _ => 0,
    }
}

/// Another rounding the gateway takes: whole tens to pay, at most 50 kopecks, not the table's.
fn off_table_rounding(goods_kop: i64, bits: &mut Bits) -> i64 {
    let down = -(goods_kop % 10);
    let all: Vec<i64> = (-5..=5)
        .map(|k| down + 10 * k)
        .filter(|r| *r != 0 && r.abs() <= 50 && goods_kop + r > 0)
        .filter(|r| *r != table_rounding(goods_kop))
        .collect();
    all[usize::try_from(bits.below(all.len() as u64)).expect("small")]
}

/// A sale of a kopeck total, paid in cash: mostly rounded (by the table, now and then off it), one
/// in five not at all; one in four with change, one in six in two notes.
fn rounded_sale(bits: &mut Bits) -> RoundedReceipt {
    let goods_kop = bits.kop(125, 20_124);
    let rounding_kop = match bits.below(10) {
        0..=1 => 0,
        2..=3 => off_table_rounding(goods_kop, bits),
        _ => table_rounding(goods_kop),
    };
    let owed = goods_kop + rounding_kop;
    let over_kop = if bits.below(4) == 0 {
        bits.kop(1, owed.min(5_000) / 2)
    } else {
        0
    };
    RoundedReceipt {
        is_return: false,
        goods_kop,
        rounding_kop,
        over_kop,
        // The change comes from the larger note, so the smaller is at most half.
        split_kop: if bits.below(6) == 0 {
            bits.kop(1, owed / 3)
        } else {
            0
        },
        wrong: None,
    }
}

/// The return of `sale` (or, with none, of a sale nobody saw): the whole of it, with its
/// rounding, or a part, rounded by the table.
fn return_of(sale: Option<RoundedReceipt>, bits: &mut Bits) -> RoundedReceipt {
    let sale = sale.unwrap_or_else(|| rounded_sale(bits));
    let (goods_kop, rounding_kop) = if sale.goods_kop < 200 || bits.below(2) == 0 {
        (sale.goods_kop, sale.rounding_kop)
    } else {
        let part = bits.kop(75, sale.goods_kop - 1);
        (part, table_rounding(part))
    };
    RoundedReceipt {
        is_return: true,
        goods_kop,
        rounding_kop,
        over_kop: 0,
        split_kop: 0,
        wrong: None,
    }
}

/// A wrong request, each of the six ways alike.
fn wrong_rounding(bits: &mut Bits) -> RoundedReceipt {
    let wrong = [
        WrongRounding::TooLarge,
        WrongRounding::WithoutCash,
        WrongRounding::WithNonCash,
        WrongRounding::TotalNotPositive,
        WrongRounding::NotTenKopecks,
        WrongRounding::NotSupported,
    ][bits.below(6) as usize];
    let goods_kop = match wrong {
        WrongRounding::TotalNotPositive => bits.kop(1, 50),
        _ => bits.kop(20, 200) * 100 + bits.kop(1, 9) + 10 * bits.kop(0, 9),
    };
    let rounding_kop = match wrong {
        WrongRounding::TooLarge => {
            let down = -(goods_kop % 10);
            if bits.below(2) == 0 {
                down - 50
            } else {
                down + 60
            }
        }
        WrongRounding::TotalNotPositive => -goods_kop,
        WrongRounding::NotTenKopecks => {
            let r = off_table_rounding(goods_kop, bits);
            if r > 0 {
                r - 1
            } else {
                r + 1
            }
        }
        _ => off_table_rounding(goods_kop, bits),
    };
    RoundedReceipt {
        is_return: wrong != WrongRounding::NotSupported && bits.below(3) == 0,
        goods_kop,
        // One kopeck off a rounding of one kopeck is none at all: take two.
        rounding_kop: if rounding_kop == 0 { 2 } else { rounding_kop },
        over_kop: 0,
        split_kop: 0,
        wrong: Some(wrong),
    }
}

/// The cash-rounding steps put before one step: a sale, a return of the register's last one, a
/// wrong request and the same sent again right, a request sent twice.
fn rounding_story(bits: &mut Bits, last_sale: &mut Option<RoundedReceipt>) -> Vec<Op> {
    let sent = |r| Op::Rounded(r, DpsScript::ack_path());
    let mut sale = |bits: &mut Bits| {
        let r = rounded_sale(bits);
        *last_sale = Some(r);
        r
    };
    match bits.below(20) {
        0..=6 => vec![sent(sale(bits))],
        7..=9 => {
            let first = sent(sale(bits));
            let other = bits.below(2) == 0;
            vec![first, Op::RoundedRepeat { other }]
        }
        10..=11 => vec![Op::RoundedRepeat {
            other: bits.below(2) == 0,
        }],
        12..=13 => vec![sent(wrong_rounding(bits)), sent(sale(bits))],
        14..=16 => vec![sent(return_of(*last_sale, bits))],
        _ => {
            let r = sale(bits);
            vec![sent(r), sent(return_of(Some(r), bits))]
        }
    }
}

/// Put cash-rounding steps ([`rounding_story`]) before some steps of a drawn case, on the register
/// of the step they precede (`register`; `rounding_step` makes the step from it). A pure function
/// of what was drawn, like [`with_baskets`] and [`with_time`], and applied after them: every seed
/// and every deterministic pin decodes to the steps it decoded to before, plus these. This is
/// where a goods total of any number of kopecks comes from — the alphabet's own receipts keep
/// their round amounts.
pub fn with_rounding<T: std::fmt::Debug>(
    steps: Vec<T>,
    register: impl Fn(&T) -> usize,
    rounding_step: impl Fn(&T, Op) -> T,
) -> Vec<T> {
    let case = format!("{steps:?}");
    let mut last_sales = std::collections::BTreeMap::new();
    let mut out = Vec::with_capacity(steps.len() * 2);
    for (i, step) in steps.into_iter().enumerate() {
        let mut bits = Bits::of("cash rounding", &case, i);
        if bits.below(100) < ROUNDING_PERCENT {
            let last_sale = last_sales.entry(register(&step)).or_default();
            for op in rounding_story(&mut bits, last_sale) {
                out.push(rounding_step(&step, op));
            }
        }
        out.push(step);
    }
    out
}

/// The emergency regime of a case (production's `[offline]` config): none (most cases), the
/// regime itself (both offline limits lifted), or one of the two lifted by its own key.
pub fn lifted() -> impl Strategy<Value = crate::time_model::Lifted> {
    use crate::time_model::Lifted;
    prop_oneof![
        3 => Just(Lifted::default()),
        1 => Just(Lifted { session_36h: true, month_168h: true }),
        1 => Just(Lifted { session_36h: true, month_168h: false }),
        1 => Just(Lifted { session_36h: false, month_168h: true }),
    ]
}
