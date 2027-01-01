//! bd `PRRO_GATE-6ax5` — the registration question in the generated lanes: the tax service takes a
//! register off its books ([`Step::OffTheBooks`]), or says so once by mistake ([`Step::Glitch`]),
//! at any step of a slice-3 story, of the two-register one and of an outage of several days; and a
//! person says that the register is over ([`Step::Deregister`]), rightly or not.
//!
//! The register is struck off and asked about in ONE step: what it does between the first refused
//! call and the question is the link lane's (there the gateway's own loop asks). The question is
//! production's own `registration_check::check`, the person's action its own `deregister`; an hour
//! passes as in `tests/registration_check.rs` — the readings' rows are aged with the case's clock
//! ([`Books::time_passes`]).
//!
//! **The model** keeps its own books ([`Books`]: what was answered, and when) and foretells from
//! them and from the mode it holds the register in:
//! - no answer moves the mode, whatever its age: the verdict is a person's alone, and only over a
//!   suspicion an hour old that the tax service confirms once more ([`foretold`]);
//! - while a suspicion stands an OFFLINE register works as without it — the lanes' ordinary steps,
//!   with their own model — but it does not go online and asks for no codes; an online one mints
//!   nothing; one on its way back goes to selling offline in its own session at the drain's tick
//!   ([`held`]);
//! - while a suspicion stands nothing is sent and no document of the online channel is minted, in
//!   any mode, and nothing of a register struck off is ever delivered ([`after_a_step`]);
//! - never the verdict over a glitch ([`Step::Over`]);
//! - after "registered" the register is the lanes' own again: their terminal checks demand it works.

use std::collections::BTreeSet;

use prro::db::models::enums::{NodeMode, OfflineSessionState, ShiftState};
use prro::services::registration_check::{self, AskedBy, NotDeregistered, Verdict};
use prro::transports::dps::dto::RroInfo;
use prro::transports::dps::error::{AuthorizationKind, DpsError};

use proptest::prelude::*;

use crate::common::scripted_dps::PeerLedger;
use crate::deregistered;
use crate::interp::{self, cover, FuzzCtx};
use crate::model::RefModel;
use crate::op::{Aim, DpsScript, Op, PeerTruth};
use crate::oracle::{self, OpClass};
use crate::outage_days::{self, OutageCase};
use crate::slice3::{self, S3Model, S3Op, Scenario};
use crate::stop_oracle;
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
    /// Asked about, and answered `-13` by mistake. While a suspicion stands the answer is the true
    /// one.
    Glitch,
    /// Asked about, and answered the truth.
    Ask,
    /// The end of a case: over, if struck off; nothing left of a glitch.
    Over,
    /// A person says the register is over; the question the action puts first is answered the
    /// truth, or (`cut`) the link is down.
    Deregister { cut: bool },
}

/// What the tax service's answers leave of a register.
#[derive(Debug, Clone, Default)]
pub struct Books {
    struck: bool,
    /// The seconds since the first standing `-13`.
    age: Option<i64>,
    /// What was delivered before the first `-13` about a register struck off.
    delivered: Option<BTreeSet<i64>>,
    /// How many documents of the online channel there were when the standing suspicion began.
    online: Option<i64>,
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

    /// A `-13` stands, whatever mode it found the register in; or it is struck off (the verdict
    /// included).
    pub fn is_held(&self) -> bool {
        self.age.is_some() || self.struck
    }

    /// A `-13` stands.
    pub fn is_suspected(&self) -> bool {
        self.age.is_some()
    }
}

/// How a person's word ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Word {
    /// No `-13` stands: nothing is asked.
    NotSuspected,
    /// The first one is younger than an hour: nothing is asked.
    TooEarly,
    /// Asked, and nobody answered.
    CannotAsk,
    /// Asked, and the register is registered: the suspicion is over.
    Registered,
    /// The register is over.
    Done,
}

impl Word {
    fn of(said: &Result<usize, NotDeregistered>) -> Self {
        match said {
            Ok(_) => Word::Done,
            Err(NotDeregistered::NoSuspicion) => Word::NotSuspected,
            Err(NotDeregistered::TooEarly { .. }) => Word::TooEarly,
            Err(NotDeregistered::IsRegistered) => Word::Registered,
            Err(NotDeregistered::CheckUnavailable { .. }) => Word::CannotAsk,
            Err(other) => panic!("a person's word on a register that is not over: {other:?}"),
        }
    }
}

/// How a person's word must end; this near the hour, two answers are right.
fn foretold(books: &Books, cut: bool) -> Vec<Word> {
    let asked = if cut {
        Word::CannotAsk
    } else if books.struck {
        Word::Done
    } else {
        Word::Registered
    };
    match books.age {
        None => vec![Word::NotSuspected],
        Some(age) if age >= HOUR => vec![asked],
        Some(age) if age + SLACK > HOUR => vec![Word::TooEarly, asked],
        Some(_) => vec![Word::TooEarly],
    }
}

/// The delivered documents of the register.
async fn delivered(ctx: &FuzzCtx) -> BTreeSet<i64> {
    let lnds: Vec<i64> = sqlx::query_scalar(
        "SELECT lnd FROM fiscal_documents WHERE fiscal_number = ? \
         AND state IN ('SENT', 'KVT1', 'KVT2', 'ACK')",
    )
    .bind(ctx.fn_id())
    .fetch_all(&ctx.pool)
    .await
    .expect("the delivered documents");
    lnds.into_iter().collect()
}

/// How many documents of the online channel the register has: all but those of an offline session
/// (its END is an online one).
async fn online_documents(ctx: &FuzzCtx) -> i64 {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM fiscal_documents \
         WHERE fiscal_number = ? AND offline_session_id IS NULL",
    )
    .bind(ctx.fn_id())
    .fetch_one(&ctx.pool)
    .await
    .expect("the online documents")
}

fn not_registered() -> DpsError {
    DpsError::Authorization {
        code: -13,
        kind: AuthorizationKind::FiscalNumberNotRegistered,
        message: "ERROR_NOT_REGISTERED_RRO".into(),
    }
}

/// Production asks the tax service: a register struck off is refused by the service itself, a
/// mistake is scripted, anything else is answered with the register's card.
async fn ask(ctx: &FuzzCtx, mistake: bool) -> Verdict {
    let dps = ctx.new_dps();
    // The tip guard after a suspicion asks for the latest check.
    dps.answer_last_chk_from_peer();
    dps.push_info(if mistake {
        Err(not_registered())
    } else {
        Ok(card())
    });
    let view = ctx.view(&dps);
    let asked = registration_check::check(&ctx.app, &view, ctx.fn_id(), AskedBy::Schedule, None);
    Box::pin(asked).await.expect("the answer is recorded")
}

/// A person's word, the way the command and the page say it.
async fn say_it_is_over(ctx: &FuzzCtx, cut: bool) -> Result<usize, NotDeregistered> {
    let dps = ctx.new_dps();
    dps.answer_last_chk_from_peer();
    dps.push_info(Ok(card()));
    let view = if cut {
        ctx.view(&stop_oracle::Nowhere)
    } else {
        ctx.view(&dps)
    };
    let said = registration_check::deregister(&ctx.app, &view, ctx.fn_id(), "a person");
    Box::pin(said).await.expect("the word is heard")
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
        if let Step::Deregister { cut } = step {
            let again = say_it_is_over(ctx, cut).await;
            assert_eq!(again, Err(NotDeregistered::AlreadyDeregistered));
        } else {
            assert_eq!(ask(ctx, false).await, Verdict::AlreadyDeregistered);
        }
        assert_eq!(deregistered::calls(ctx), calls, "asked after the verdict");
        Some(OpClass::ExpectedNoMutation)
    } else if let Step::Deregister { cut } = step {
        Some(a_persons_word(ctx, model, s3, cut, st).await)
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

/// The question on a register that is not over: whatever is answered, and however long the
/// suspicion stands, the mode is what it was.
async fn asked(
    ctx: &mut FuzzCtx,
    model: &mut RefModel,
    s3: &mut S3Model,
    step: Step,
    st: &CrashState,
) -> OpClass {
    let mistake = step == Step::Glitch && !s3.books.struck && s3.books.age.is_none();
    let not_registered = s3.books.struck || mistake;
    let before = model.mode;
    let docs = ctx.read_ledger().await;
    let verdict = ask(ctx, mistake).await;
    let said = format!("{step:?} in {before:?} ({:?}): {verdict:?}", s3.books);
    assert_eq!(ctx.read_ledger().await, docs, "{said}: a document moved");
    let class = if not_registered {
        assert!(
            matches!(verdict, Verdict::Suspected { mode, .. } if mode == before),
            "{said}"
        );
        assert_eq!(ctx.read_node_mode().await, before, "{said}: the mode moved");
        if s3.books.age.is_some_and(|age| age >= HOUR) {
            cover("registration: asked past the hour, and no verdict".into());
        }
        refused(ctx, s3, before).await;
        OpClass::ExpectedNoMutation
    } else {
        assert!(matches!(verdict, Verdict::Registered { .. }), "{said}");
        registered(ctx, model, s3, &said).await
    };
    settled(ctx, model, st, &said).await;
    class
}

async fn settled(ctx: &FuzzCtx, model: &RefModel, st: &CrashState, said: &str) {
    time_checks(ctx, model, said).await;
    if !st.defer_scan {
        oracle::assert_clean(&ctx.pool).await;
    }
}

/// A person says that the register is over ([`foretold`]). Refused, it changes nothing — but that
/// "registered" ends the suspicion.
async fn a_persons_word(
    ctx: &mut FuzzCtx,
    model: &mut RefModel,
    s3: &mut S3Model,
    cut: bool,
    st: &CrashState,
) -> OpClass {
    let before = deregistered::whole_ledger(&ctx.pool).await;
    let word = Word::of(&say_it_is_over(ctx, cut).await);
    let said = format!(
        "a person's word (cut: {cut}) in {:?} ({:?}): {word:?}",
        model.mode, s3.books
    );
    assert!(foretold(&s3.books, cut).contains(&word), "{said}");
    cover(format!("registration: a person's word, {word:?}"));
    let class = match word {
        Word::Registered => registered(ctx, model, s3, &said).await,
        Word::Done => {
            assert!(s3.books.struck, "the verdict over a glitch: {said}");
            assert_eq!(ctx.read_node_mode().await, NodeMode::Deregistered, "{said}");
            model.mode = NodeMode::Deregistered;
            let found = s3.books.found.expect("a suspicion has a beginning");
            cover(format!("registration: the verdict, found in {found:?}"));
            if !model.detached.is_empty() {
                cover("registration: the verdict beside a detached shift".into());
            }
            OpClass::ExpectedNoMutation
        }
        Word::NotSuspected | Word::TooEarly | Word::CannotAsk => {
            let after = deregistered::whole_ledger(&ctx.pool).await;
            for (was, is) in before.iter().zip(&after) {
                assert_eq!(was, is, "{said}: the ledger changed");
            }
            OpClass::ExpectedNoMutation
        }
    };
    settled(ctx, model, st, &said).await;
    class
}

/// The books after a `-13` that found the register in `before`.
async fn refused(ctx: &FuzzCtx, s3: &mut S3Model, before: NodeMode) {
    if s3.books.struck && s3.books.delivered.is_none() {
        s3.books.delivered = Some(delivered(ctx).await);
    }
    s3.books.found.get_or_insert(before);
    if s3.books.age.is_none() {
        s3.books.online = Some(online_documents(ctx).await);
        s3.books.age = Some(0);
        cover(format!("registration: the first -13 in {before:?}"));
    }
}

/// "Registered": the suspicion is over and the mode is where it stood (unless the tip guard, which
/// runs at once, blocks a diverged register under its own cause); what that guard's question may
/// have settled the model takes from the ledger, as after any recovery.
async fn registered(
    ctx: &mut FuzzCtx,
    model: &mut RefModel,
    s3: &mut S3Model,
    said: &str,
) -> OpClass {
    let before = model.mode;
    let suspected = s3.books.age.take().is_some();
    let found = s3.books.found.take();
    s3.books.online = None;
    if !(suspected && tip_guard::parked_by_legitimate_block(ctx).await) {
        assert_eq!(ctx.read_node_mode().await, before, "{said}");
    }
    if let (true, Some(found)) = (suspected, found) {
        cover(format!("registration: a glitch over, found in {found:?}"));
        cover(format!("registration: a glitch over in {before:?}"));
        crate::ground_the_model(ctx, model, s3).await;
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
    /// The tick of the drain over a register on its way back.
    DrainTick,
}

/// Not run: what production refuses before the seam the interpreter calls — a ruling (its one door
/// is `operator_actions`; the link lane goes through it); a code request that first asks about the
/// lost answer of an earlier one; a senior cashier's Z over a shift in manual reconciliation, whose
/// release asks the tax service and is no document; and the steps in which the interpreter sets a
/// state by hand.
///
/// A code request does nothing in any mode, and nothing takes an offline register online. A register
/// that works offline is otherwise the lanes' own. An online one makes no document of any kind
/// (`GoOffline` and a report are none), one on its way back neither, and the drain's tick puts that
/// one back to selling offline. A stopped one refuses by its stop.
fn held(books: &Books, model: &RefModel, step: &S3Op, st: &CrashState) -> Held {
    use S3Op::Core;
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
    let releases = matches!(step, S3Op::ZBy { senior: true, .. })
        && model.shift_state == ShiftState::RequiresManualReconciliation;
    let offline = matches!(model.mode, NodeMode::Offline | NodeMode::GoingOffline);
    let online = model.mode == NodeMode::Online;
    let returning = model.mode == NodeMode::GoingOnline;
    let dead = st.dead_until_reboot || st.pending_crash;
    if books.age.is_none() || start {
        Held::Ordinary
    } else if ruling || by_hand || dead || asks_first || (releases && (online || returning)) {
        Held::NotRun
    } else if returning && drain {
        Held::DrainTick
    } else if codes || (offline && drain) || ((online || returning) && !no_document) {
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
        Held::Ordinary => {
            if s3.books.age.is_some() {
                cover(format!(
                    "registration: an ordinary step under a suspicion in {:?}",
                    model.mode
                ));
                let question = matches!(step, S3Op::Core(Op::HeldResolve(_)));
                if question && model.held_reservation.is_some() {
                    cover("registration: a held document asked about under a suspicion".into());
                }
            }
            None
        }
        Held::NotRun => Some(None),
        Held::Silent => {
            let mode = model.mode;
            deregistered::silent_step(ctx, model, s3, step, mode).await;
            cover(format!(
                "registration: a step refused under a suspicion in {mode:?}"
            ));
            Some(Some(OpClass::ExpectedNoMutation))
        }
        Held::Document => {
            let refused = Op::HeldResolve(DpsScript::not_registered());
            let (docs, mode) = (ctx.read_ledger().await, ctx.read_node_mode().await);
            let answer = Box::pin(interp::run_op(ctx, &refused)).await;
            assert_eq!(ctx.read_ledger().await, docs, "{answer:?}");
            assert_eq!(ctx.read_node_mode().await, mode, "{answer:?}");
            cover("registration: a held document of a register struck off".into());
            Some(Some(OpClass::ExpectedNoMutation))
        }
        Held::DrainTick => Some(Some(drain_tick(ctx, model, s3, st).await)),
    }
}

/// The drain's tick over a register on its way back while a suspicion stands: nothing is delivered
/// and nothing is asked. A register with a session it can go on in — no END of it yet, no delivery
/// unresolved, no shift of its own in manual reconciliation — sells offline again in it; any other
/// stays as it is. Of the session only a live one is compared: one that is over is no session to the
/// model after an ordinary step and the newest row's `CLOSED` / `ABORTED` after a grounding.
async fn drain_tick(
    ctx: &mut FuzzCtx,
    model: &mut RefModel,
    s3: &mut S3Model,
    st: &CrashState,
) -> OpClass {
    use OfflineSessionState as S;
    let manual = ShiftState::RequiresManualReconciliation;
    let live = |session: Option<S>| session.filter(|s| matches!(s, S::Open | S::Draining));
    let goes_on = live(model.session).is_some()
        && !(model.session_has_end || model.end_refused || model.fence_active)
        && model.shift_state != manual
        && model.detached.iter().all(|shift| shift.state != manual);
    let (docs, calls) = (ctx.read_ledger().await, deregistered::calls(ctx));
    stop_oracle::drain_tick(ctx, stop_oracle::model_shift_open(model.shift_state)).await;
    let said = format!("the drain's tick under a suspicion ({:?})", s3.books);
    assert_eq!(ctx.read_ledger().await, docs, "{said}: a document moved");
    assert_eq!(deregistered::calls(ctx), calls, "{said}: called");
    let want = if goes_on {
        cover("registration: a register on its way back put OFFLINE".into());
        (NodeMode::Offline, Some(S::Open))
    } else {
        cover("registration: a register on its way back, and nothing to go on in".into());
        (NodeMode::GoingOnline, live(model.session))
    };
    crate::ground_the_model(ctx, model, s3).await;
    assert_eq!((model.mode, live(model.session)), want, "{said}");
    settled(ctx, model, st, &said).await;
    OpClass::FaultOrRecovery
}

/// The sends made for a register a suspicion stands over, before a step of it.
pub struct Calls {
    sends: Option<usize>,
}

pub fn before_a_step(ctx: &FuzzCtx, s3: &S3Model) -> Calls {
    Calls {
        sends: s3.books.age.map(|_| ctx.send_calls()),
    }
}

/// After every step the lanes ran: while a suspicion stands nothing is sent and no document of the
/// online channel is minted, in any mode; nothing of a register struck off has been delivered since
/// its first `-13`; and no step but a person's word ends a register.
pub async fn after_a_step(ctx: &FuzzCtx, s3: &S3Model, calls: Calls, step: &S3Op) {
    if let Some(sends) = calls.sends {
        assert_eq!(ctx.send_calls(), sends, "sent under a suspicion, {step:?}");
        assert_ne!(
            ctx.read_node_mode().await,
            NodeMode::Deregistered,
            "{step:?} ended a register"
        );
    }
    if let Some(before) = s3.books.online {
        let now = online_documents(ctx).await;
        assert_eq!(
            now, before,
            "an online document under a suspicion, {step:?}"
        );
    }
    if let Some(before) = &s3.books.delivered {
        let now = delivered(ctx).await;
        assert!(
            now.is_subset(before),
            "delivered after the first -13 on {step:?}: {before:?} -> {now:?}"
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

/// What ends a case: a start (a crash resolved), an hour between two true answers, and a person's
/// word.
fn the_end() -> Vec<S3Op> {
    let ask = S3Op::Registration(Step::Ask);
    vec![
        core(Op::Reboot),
        ask.clone(),
        core(Op::AdvanceClock(3_700)),
        ask,
        S3Op::Registration(Step::Deregister { cut: false }),
        S3Op::Registration(Step::Over),
    ]
}

fn with(mut steps: Vec<S3Op>, blocks: Vec<(prop::sample::Index, Vec<S3Op>)>) -> Vec<S3Op> {
    for (at, block) in blocks {
        let at = at.index(steps.len() + 1);
        steps.splice(at..at, block);
    }
    steps
}

/// What a case has besides, each at a place of its own in one register's steps. Drawn AFTER the
/// rest of the case, by the lanes themselves: a stored case keeps the steps it was stored with.
pub type Extras = Vec<(usize, prop::sample::Index, Vec<S3Op>)>;

/// A person's words, and an outage whose delivery is refused `-13` at one place, with what comes of
/// it: a suspicion, an answer, a pass over the hold.
pub fn extras() -> impl Strategy<Value = Extras> {
    let word = |cut| S3Op::Registration(Step::Deregister { cut });
    let hour = || core(Op::AdvanceClock(3_700));
    let words = prop_oneof![
        2 => Just(vec![word(false)]),
        1 => Just(vec![word(true)]),
        2 => Just(vec![hour(), word(true), word(false)]),
        2 => Just(vec![S3Op::Registration(Step::Glitch), hour(), word(true), word(false)]),
    ];
    let glitch = || S3Op::Registration(Step::Glitch);
    let pass = || core(Op::HeldResolve(DpsScript::ack_path()));
    let next = prop_oneof![
        1 => Just(vec![]),
        1 => Just(vec![pass()]),
        2 => Just(vec![glitch(), pass(), S3Op::Registration(Step::Ask), pass()]),
        1 => Just(vec![glitch(), core(Op::Reboot), core(Op::OfflineSell)]),
    ];
    let refused = (0..=2_u8, next).prop_map(|(from_end, next)| {
        let refused = DpsScript::aimed(from_end, Aim::NotRegistered);
        let mut steps = vec![
            S3Op::GoOffline,
            core(Op::OfflineSell),
            core(Op::GoOnline(refused)),
        ];
        steps.extend(next);
        steps
    });
    let first = Just(vec![
        S3Op::GoOffline,
        core(Op::OfflineSell),
        core(Op::GoOnline(DpsScript::not_registered())),
    ]);
    let extra = prop_oneof![3 => words, 2 => refused, 1 => first];
    prop::collection::vec((0..2usize, any::<prop::sample::Index>(), extra), 0..=2)
}

/// The steps with the extras in them, and the end of a case.
pub fn finished(mut steps: Vec<S3Op>, extras: Extras) -> Vec<S3Op> {
    let blocks = extras.into_iter().map(|(_, at, block)| (at, block));
    steps = with(steps, blocks.collect());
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
        steps
    })
}

/// [`finished`] for the two registers.
pub fn finished_multi(mut steps: Vec<(usize, S3Op)>, extras: Extras) -> Vec<(usize, S3Op)> {
    for (reg, at, block) in extras {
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
