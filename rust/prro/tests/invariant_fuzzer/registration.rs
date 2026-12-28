//! bd `PRRO_GATE-6ax5` — the registration question in the generated lanes: the tax service takes a
//! register off its books ([`Step::OffTheBooks`]), or says so once by mistake ([`Step::Glitch`]),
//! at any step of a slice-3 story, of the two-register one and of an outage of several days.
//!
//! The register is struck off and asked about in ONE step: what it does between the first refused
//! call and the question is the link lane's (there the gateway's own loop asks). The question is
//! production's own `registration_check::check`; an hour passes as in `tests/registration_check.rs`
//! — the readings' rows are aged with the case's clock ([`Books::time_passes`]).
//!
//! **The model** ([`predict`]) is production's predicate: the answer, the age of the first standing
//! `-13` (`conclude_tx`), the mode (`suspect_tx`), the unresolved delivery and the live session
//! (`lift_tx`, `tip_block::lift_block_tx`). From it follow, at every step:
//! - a register blocked by a suspicion is run through every seam like a deregistered one — its
//!   ledger does not change and no wire call is made ([`held_step`]); a start leaves it so;
//! - while a suspicion stands no document is minted in any mode, and a register struck off issues
//!   nothing from its first `-13` on ([`after_a_step`]);
//! - the verdict comes an hour later or not at all, and never over a glitch ([`Step::Over`]);
//! - after a lift the register is the lanes' own again: their terminal checks demand it works.

use std::collections::BTreeSet;

use prro::db::models::enums::{NodeMode, OfflineSessionState};
use prro::services::registration_check::{self, AskedBy, Verdict};
use prro::transports::dps::dto::RroInfo;
use prro::transports::dps::error::{AuthorizationKind, DpsError};

use proptest::prelude::*;

use crate::common::scripted_dps::PeerLedger;
use crate::deregistered;
use crate::interp::{self, cover, FuzzCtx};
use crate::model::RefModel;
use crate::op::{DpsScript, Op, PeerTruth};
use crate::oracle::{self, OpClass};
use crate::outage_days::{self, OutageCase};
use crate::slice3::{self, S3Model, S3Op, Scenario};
use crate::{time_checks, tip_guard, CrashState};

/// `registration_check::DEREGISTRATION_CONFIRM_GAP_SECS`.
const HOUR: i64 = 3_600;
/// The rows are written by SQLite's own clock, and a case takes seconds of it: this near the hour
/// either answer is right.
const SLACK: i64 = 120;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// The register is struck off, and asked about.
    OffTheBooks,
    /// Asked about, and answered `-13` by mistake. Two mistakes an hour apart are the verdict's own
    /// rule, so while a suspicion stands the answer is the true one.
    Glitch,
    /// Asked about, and answered the truth.
    Ask,
    /// The end of a case: over, if struck off; nothing left of a glitch.
    Over,
}

/// What the tax service's answers leave of a register.
#[derive(Debug, Clone, Default)]
pub struct Books {
    struck: bool,
    /// The seconds since the first standing `-13`.
    age: Option<i64>,
    /// A suspicion moved it to `BLOCKED`.
    blocked: bool,
    /// What was issued before the first `-13` about a register struck off.
    issued: Option<BTreeSet<i64>>,
    /// How many documents there were when the standing suspicion began.
    minted: Option<i64>,
    /// The mode the first standing `-13` found it in.
    found: Option<NodeMode>,
}

impl Books {
    /// `seconds` pass: the readings' rows are that much older.
    pub async fn time_passes(&mut self, ctx: &FuzzCtx, seconds: i64) {
        if let Some(age) = &mut self.age {
            *age += seconds;
            sqlx::query(
                "UPDATE audit_log SET created_at = datetime(created_at, ?) \
                 WHERE event_type LIKE 'REGISTRATION_CHECK_%' AND entity_id = ?",
            )
            .bind(format!("-{seconds} seconds"))
            .bind(ctx.fn_id())
            .execute(&ctx.pool)
            .await
            .expect("age the readings");
        }
    }

    /// Blocked by a suspicion, or struck off (the verdict included).
    pub fn is_held(&self) -> bool {
        self.blocked || self.struck
    }

    /// A `-13` stands, whatever mode it found the register in.
    pub fn is_suspected(&self) -> bool {
        self.age.is_some()
    }
}

/// The mode after an answer; `None` — the verdict and the suspicion are both right this near the
/// hour.
fn predict(books: &Books, not_registered: bool, model: &RefModel) -> Option<NodeMode> {
    use OfflineSessionState as S;
    let session = matches!(model.session, Some(S::Opening | S::Open | S::Draining));
    if not_registered {
        after_a_refusal(books.age.unwrap_or(0), model.mode)
    } else if model.mode == NodeMode::Blocked && books.blocked {
        Some(match (model.fence_active, session) {
            (true, _) => NodeMode::StopMode,
            (false, true) => NodeMode::GoingOnline,
            (false, false) => NodeMode::Online,
        })
    } else {
        Some(model.mode)
    }
}

fn after_a_refusal(age: i64, mode: NodeMode) -> Option<NodeMode> {
    use NodeMode as M;
    match age {
        a if a >= HOUR => Some(M::Deregistered),
        a if a + SLACK > HOUR => None,
        _ => Some(match mode {
            M::Online | M::GoingOffline | M::Offline | M::GoingOnline => M::Blocked,
            M::Blocked | M::StopMode | M::CryptoDegraded | M::Deregistered => mode,
        }),
    }
}

/// The issued documents of the register.
async fn issued(ctx: &FuzzCtx) -> BTreeSet<i64> {
    let lnds: Vec<i64> = sqlx::query_scalar(
        "SELECT lnd FROM fiscal_documents WHERE fiscal_number = ? \
         AND state IN ('OFFLINE_LOCAL_ACK', 'SENT', 'KVT1', 'KVT2', 'ACK')",
    )
    .bind(ctx.fn_id())
    .fetch_all(&ctx.pool)
    .await
    .expect("the issued documents");
    lnds.into_iter().collect()
}

/// Production asks the tax service: a register struck off is refused by the service itself, a
/// mistake is scripted, anything else is answered with the register's card.
async fn ask(ctx: &FuzzCtx, mistake: bool) -> Verdict {
    let dps = ctx.new_dps();
    // The tip guard after a lift asks for the latest check.
    dps.answer_last_chk_from_peer();
    dps.push_info(if mistake {
        Err(DpsError::Authorization {
            code: -13,
            kind: AuthorizationKind::FiscalNumberNotRegistered,
            message: "ERROR_NOT_REGISTERED_RRO".into(),
        })
    } else {
        Ok(card())
    });
    let view = ctx.view(&dps);
    let asked = registration_check::check(&ctx.app, &view, ctx.fn_id(), AskedBy::Schedule, None);
    Box::pin(asked).await.expect("the answer is recorded")
}

fn card() -> RroInfo {
    RroInfo {
        status_rro: 1,
        open_shift: true,
        online: true,
        last_signer: "stub".into(),
        name: "stub".into(),
        name_to: "stub".into(),
        addr: "stub".into(),
        single_tax: false,
        offline_allowed: true,
        add_num: 0,
        pn: String::new(),
        operators: Vec::new(),
        tins: String::new(),
        lnum: 1,
        name_pay: String::new(),
    }
}

/// One event. A dead process asks nothing.
pub async fn event(
    ctx: &mut FuzzCtx,
    model: &mut RefModel,
    s3: &mut S3Model,
    step: Step,
    st: &CrashState,
) -> Option<OpClass> {
    let over = model.mode == NodeMode::Deregistered;
    if step == Step::Over {
        assert_eq!(over, s3.books.struck, "the verdict: {:?}", s3.books);
        assert!(
            over || s3.books.age.is_none(),
            "a suspicion is left: {:?}",
            s3.books
        );
        assert_eq!(ctx.read_node_mode().await, model.mode, "{:?}", s3.books);
        Some(OpClass::ExpectedNoMutation)
    } else if st.dead_until_reboot || st.pending_crash {
        None
    } else if over {
        let calls = deregistered::calls(ctx);
        assert_eq!(ask(ctx, false).await, Verdict::AlreadyDeregistered);
        assert_eq!(deregistered::calls(ctx), calls, "asked after the verdict");
        Some(OpClass::ExpectedNoMutation)
    } else {
        if step == Step::OffTheBooks {
            PeerLedger::lookup(&ctx.pool, ctx.fn_id())
                .expect("the tax service")
                .strike_off();
            s3.books.struck = true;
        }
        Some(asked(ctx, model, s3, step, st).await)
    }
}

/// The question on a register that is not over, against [`predict`].
async fn asked(
    ctx: &mut FuzzCtx,
    model: &mut RefModel,
    s3: &mut S3Model,
    step: Step,
    st: &CrashState,
) -> OpClass {
    let mistake = step == Step::Glitch && !s3.books.struck && s3.books.age.is_none();
    let not_registered = s3.books.struck || mistake;
    let want = predict(&s3.books, not_registered, model);
    let before = model.mode;
    let verdict = ask(ctx, mistake).await;
    let mode = ctx.read_node_mode().await;
    let said = format!("{step:?} in {before:?} ({:?}): {verdict:?}", s3.books);
    let class = if not_registered {
        match want {
            Some(want) => assert_eq!(mode, want, "{said}"),
            None => assert!(
                mode == NodeMode::Deregistered || Some(mode) == after_a_refusal(0, before),
                "{said}: {mode:?}"
            ),
        }
        model.mode = mode;
        refused(ctx, model, s3, before, &said).await;
        OpClass::ExpectedNoMutation
    } else {
        assert!(matches!(verdict, Verdict::Registered { .. }), "{said}");
        registered(ctx, model, s3, want.expect("one mode"), &said).await
    };
    time_checks(ctx, model, &said).await;
    if !st.defer_scan {
        oracle::assert_clean(&ctx.pool).await;
    }
    class
}

/// The books after a `-13` that found the register in `before`.
async fn refused(ctx: &FuzzCtx, model: &RefModel, s3: &mut S3Model, before: NodeMode, said: &str) {
    if s3.books.struck && s3.books.issued.is_none() {
        s3.books.issued = Some(issued(ctx).await);
    }
    let found = *s3.books.found.get_or_insert(before);
    if s3.books.age.is_none() {
        s3.books.minted = Some(ctx.observed_doc_count().await);
        cover(format!("registration: the first -13 in {before:?}"));
    }
    s3.books.age.get_or_insert(0);
    s3.books.blocked |= model.mode == NodeMode::Blocked && before != NodeMode::Blocked;
    if model.mode == NodeMode::Deregistered {
        assert!(s3.books.struck, "a glitch ended in the verdict: {said}");
        s3.books.blocked = false;
        cover(format!("registration: the verdict, found in {found:?}"));
        if !model.detached.is_empty() {
            cover("registration: the verdict beside a detached shift".into());
        }
    }
}

/// "Registered": a suspicion's block is lifted into the predicted mode (unless the tip guard, which
/// runs at once, blocks a diverged register under its own cause), and the model is grounded in the
/// ledger as after any recovery.
async fn registered(
    ctx: &mut FuzzCtx,
    model: &mut RefModel,
    s3: &mut S3Model,
    want: NodeMode,
    said: &str,
) -> OpClass {
    let mode = ctx.read_node_mode().await;
    let lifted = std::mem::take(&mut s3.books.blocked);
    let suspected = s3.books.age.take().is_some();
    let found = s3.books.found.take();
    s3.books.minted = None;
    if !(lifted && tip_guard::parked_by_legitimate_block(ctx).await) {
        assert_eq!(mode, want, "{said}");
    }
    if let (true, Some(found)) = (suspected, found) {
        cover(format!("registration: a glitch over, found in {found:?}"));
    }
    if lifted {
        cover(format!("registration: the block lifted to {mode:?}"));
        crate::ground_the_model(ctx, model, s3).await;
        assert_eq!(model.mode, mode, "{said}");
        OpClass::FaultOrRecovery
    } else {
        OpClass::ExpectedNoMutation
    }
}

/// What becomes of a step while a suspicion stands.
enum Held {
    /// The lanes' ordinary step.
    Ordinary,
    /// Production does not let it through (or the process is dead).
    NotRun,
    /// Run through its seam, which must do nothing.
    Silent,
    /// The held document of a register struck off is asked about, and the question is refused.
    Document,
}

/// Not run: what production refuses before the seam the interpreter calls — a ruling (its one door
/// is `operator_actions`; the link lane goes through it), the drain and the way online
/// (`App::drain_under_reconcile_mutex` does not run it) — a code request that first asks about the
/// lost answer of an earlier one, and the steps in which the interpreter sets a state by hand.
///
/// A code request does nothing in any mode (`offline_code_replenish`, its door).
///
/// A register the suspicion did not block (it was stopped) and whose stop has ended since is in a
/// selling mode, and still mints nothing (`stage_acquire`, Step 3a′): its steps are silent too, but
/// for the questions about a held document and going offline, which are not a document.
fn held(books: &Books, model: &RefModel, step: &S3Op, st: &CrashState) -> Held {
    use S3Op::Core;
    let mode = model.mode;
    let start = matches!(step, Core(Op::Reboot | Op::RepeatReboot));
    let ruling = matches!(step, Core(Op::OperatorComplete(_)));
    let by_hand = matches!(
        step,
        Core(Op::SellWithClosedShift | Op::OfflineSellDuringGoingOnline | Op::Deregister)
    );
    let drain = matches!(
        step,
        Core(Op::GoOnline(_) | Op::Drain(_) | Op::RepeatDrain | Op::GoOnlineWithoutBacklog)
    );
    let codes = matches!(step, Core(Op::Replenish(_)));
    let question = matches!(step, Core(Op::HeldResolve(_)));
    let asks_first = codes && model.pending_t112.is_some();
    let no_document = question || matches!(step, S3Op::GoOffline | Core(Op::XReport));
    let dead = st.dead_until_reboot || st.pending_crash;
    let selling = matches!(
        mode,
        NodeMode::Online | NodeMode::GoingOffline | NodeMode::Offline | NodeMode::GoingOnline
    );
    if books.age.is_none() || start {
        Held::Ordinary
    } else if ruling || by_hand || dead || asks_first || (drain && selling) {
        Held::NotRun
    } else if books.blocked || codes || (selling && !no_document) {
        Held::Silent
    } else if books.struck && question {
        Held::Document
    } else {
        Held::Ordinary
    }
}

/// What runs in the place of the lanes' step: the registration's own events, and a step of a
/// register a suspicion holds. `None` — the lanes' own (the clock and a register that is over too).
pub async fn instead_of_the_step(
    ctx: &mut FuzzCtx,
    model: &mut RefModel,
    s3: &mut S3Model,
    step: &S3Op,
    st: &mut CrashState,
) -> Option<Option<OpClass>> {
    match step {
        S3Op::Core(Op::AdvanceClock(_)) => None,
        S3Op::Registration(asked) => Some(event(ctx, model, s3, *asked, st).await),
        _ if model.mode == NodeMode::Deregistered => None,
        _ => held_step(ctx, model, s3, step, st).await,
    }
}

/// A step of a register whose suspicion stands ([`held`]); `None` — the lanes' ordinary step runs.
async fn held_step(
    ctx: &mut FuzzCtx,
    model: &mut RefModel,
    s3: &mut S3Model,
    step: &S3Op,
    st: &mut CrashState,
) -> Option<Option<OpClass>> {
    match held(&s3.books, model, step, st) {
        Held::Ordinary => None,
        Held::NotRun => Some(None),
        Held::Silent => {
            let mode = model.mode;
            deregistered::silent_step(ctx, model, s3, step, mode).await;
            cover(format!(
                "registration: a step under a suspicion in {mode:?}"
            ));
            Some(Some(OpClass::ExpectedNoMutation))
        }
        Held::Document => {
            let refused = Op::HeldResolve(DpsScript::not_registered());
            let (docs, mode) = (issued(ctx).await, ctx.read_node_mode().await);
            let answer = Box::pin(interp::run_op(ctx, &refused)).await;
            assert_eq!(issued(ctx).await, docs, "{answer:?}");
            assert_eq!(ctx.read_node_mode().await, mode, "{answer:?}");
            cover("registration: a held document of a register struck off".into());
            Some(Some(OpClass::ExpectedNoMutation))
        }
    }
}

/// The calls made for a register a suspicion stands over, before a step of it.
pub struct Calls {
    /// All of them, for a register it blocked: only a start is run then.
    blocked: Option<usize>,
    sends: Option<usize>,
}

pub fn before_a_step(ctx: &FuzzCtx, s3: &S3Model) -> Calls {
    Calls {
        blocked: s3.books.blocked.then(|| deregistered::calls(ctx)),
        sends: s3.books.age.map(|_| ctx.send_calls()),
    }
}

/// After every step the lanes ran: a register struck off has issued nothing since its first `-13`;
/// while a suspicion stands nothing is sent, in any mode; a start leaves a suspicion's block where
/// it was and asks the tax service nothing.
pub async fn after_a_step(ctx: &FuzzCtx, s3: &S3Model, calls: Calls, step: &S3Op) {
    if let Some(sends) = calls.sends {
        assert_eq!(ctx.send_calls(), sends, "sent under a suspicion, {step:?}");
    }
    if let Some(calls) = calls.blocked {
        assert_eq!(ctx.read_node_mode().await, NodeMode::Blocked, "{step:?}");
        assert_eq!(
            deregistered::calls(ctx),
            calls,
            "suspected, {step:?} called"
        );
    }
    if let Some(before) = s3.books.minted {
        let now = ctx.observed_doc_count().await;
        assert_eq!(now, before, "minted under a suspicion on {step:?}");
    }
    if let Some(before) = &s3.books.issued {
        let now = issued(ctx).await;
        assert!(
            now.is_subset(before),
            "issued after the first -13 on {step:?}: {before:?} -> {now:?}"
        );
    }
}

// ─── the generators ───────────────────────────────────────────────────────────────

fn core(op: Op) -> S3Op {
    S3Op::Core(op)
}

/// What the event finds: as the story has it, or a mode a flat stream meets too rarely.
fn before() -> impl Strategy<Value = Vec<S3Op>> {
    let lost = |truth| core(Op::OnlineSell(DpsScript::lost_with_peer(truth)));
    prop_oneof![
        3 => Just(vec![]),
        1 => Just(vec![S3Op::GoOffline, core(Op::OfflineSell)]),
        1 => Just(vec![lost(PeerTruth::Took)]),
        1 => Just(vec![lost(PeerTruth::NotTook)]),
        1 => Just(vec![
            S3Op::GoOffline,
            core(Op::OfflineSell),
            core(Op::GoOnline(DpsScript::send_ack_then_last_not_found())),
        ]),
    ]
}

fn after() -> impl Strategy<Value = Vec<S3Op>> {
    let ask = || S3Op::Registration(Step::Ask);
    let clock = |seconds| core(Op::AdvanceClock(seconds));
    prop_oneof![
        2 => Just(vec![]),
        2 => Just(vec![ask()]),
        2 => Just(vec![core(Op::Reboot)]),
        2 => Just(vec![clock(1_800), ask(), clock(1_900), ask()]),
        1 => Just(vec![clock(3_700), S3Op::Registration(Step::Glitch)]),
    ]
}

fn block() -> impl Strategy<Value = Vec<S3Op>> {
    let event = prop_oneof![Just(Step::OffTheBooks), Just(Step::Glitch)];
    (before(), event, after()).prop_map(|(mut steps, event, after)| {
        steps.push(S3Op::Registration(event));
        steps.extend(after);
        steps
    })
}

/// A block and where it goes.
fn placed() -> impl Strategy<Value = (prop::sample::Index, Vec<S3Op>)> {
    (any::<prop::sample::Index>(), block())
}

/// What ends a case: a start (a crash resolved), and an hour between two true answers.
fn the_end() -> Vec<S3Op> {
    let ask = S3Op::Registration(Step::Ask);
    vec![
        core(Op::Reboot),
        ask.clone(),
        core(Op::AdvanceClock(3_700)),
        ask,
        S3Op::Registration(Step::Over),
    ]
}

fn with(mut steps: Vec<S3Op>, blocks: Vec<(prop::sample::Index, Vec<S3Op>)>) -> Vec<S3Op> {
    for (at, block) in blocks {
        let at = at.index(steps.len() + 1);
        steps.splice(at..at, block);
    }
    steps.extend(the_end());
    steps
}

/// A slice-3 case with one or two events in it.
pub fn s3_case() -> impl Strategy<Value = (Scenario, Vec<S3Op>)> {
    (slice3::s3_case(), prop::collection::vec(placed(), 1..=2))
        .prop_map(|((scenario, steps), blocks)| (scenario, with(steps, blocks)))
}

/// The two-register stream with an event on one of them, or on each.
pub fn s3_multi_case() -> impl Strategy<Value = Vec<(usize, S3Op)>> {
    let blocks = prop::collection::vec((0..2usize, placed()), 1..=2);
    (slice3::s3_multi_sequence(), blocks).prop_map(|(mut steps, blocks)| {
        for (reg, (at, block)) in blocks {
            let at = at.index(steps.len() + 1);
            steps.splice(at..at, block.into_iter().map(|step| (reg, step)));
        }
        for step in the_end() {
            steps.push((0, step.clone()));
            if matches!(step, S3Op::Registration(_)) {
                steps.push((1, step));
            }
        }
        steps
    })
}

/// An outage of several days with an event in it: a detached shift stands beside the current one.
pub fn outage_case() -> impl Strategy<Value = OutageCase> {
    (outage_days::outage_case(), placed()).prop_map(|(mut case, block)| {
        case.steps = with(case.steps, vec![block]);
        case
    })
}

/// The run's counters; what of `demanded` was not reached.
pub fn print_reach(lane: &str, demanded: &[&'static str]) -> Vec<&'static str> {
    let met = interp::coverage();
    let of_the_lane = |l: &str| l.starts_with("registration") || l.starts_with("refused end");
    for (label, n) in met.iter().filter(|(l, _)| of_the_lane(l)) {
        eprintln!("TRACE {lane} {n:>5}  {label}");
    }
    let missing = demanded.iter().filter(|label| !met.contains_key(**label));
    missing.copied().collect()
}
