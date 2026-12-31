//! Who a request names (operator's decision 2026-12-29, bd `PRRO_GATE-52qe`): nobody, the cashier
//! who opened the shift, or another cashier of the register.
//!
//! Until this lane every request of the fuzzer named the right cashier, so nothing asked what
//! becomes of one that names nobody (offline: the customer's `200`, then the drain refused the
//! document for its signer and the register stopped) or of a cash advance another cashier asks for.
//!
//! The requests enter by the PRODUCTION binding ([`production_binding`]): the cashier is filled in
//! there, before the key is chosen, and not in `inline::run`, where the other lanes enter. Whose a
//! request's document is, and which one is refused, is the model's
//! ([`RefModel::cashier_of`], [`RefModel::signer_refusal`]); the ledger is held to it after every
//! step, and to [`no_document_is_refused_for_its_signer`] at the end of every lane's case.

use std::sync::Arc;

use proptest::prelude::*;

use prro::db::models::enums::{DocState, NodeMode};
use prro::db::repositories::operators as ops_repo;
use prro::runtime::bindings::BindingsRegistry;
use prro::runtime::coding::Coding;
use prro::runtime::ingress::inline_binding::InlineWritePath;

use crate::common::scripted_dps::{ScriptedDps, SignatureBook};
use crate::interp::{self, FuzzCtx};
use crate::model::RefModel;
use crate::op::{DpsScript, Op, RoundedReceipt, WireResponse};
use crate::outage_days::CASHIERS;
use crate::slice3::{self, s3_op, S3Model, S3Op};
use crate::CrashState;

/// The offline codes a register starts with: enough for every case.
const CODES: i64 = 60;

/// Who the request names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Who {
    Nobody,
    Opener,
    /// Another cashier of the register than the one who opened the shift (the last one, when it is
    /// closed).
    Another(u8),
}

impl Who {
    fn names(self, opener: &str) -> Option<String> {
        match self {
            Who::Nobody => None,
            Who::Opener => Some(opener.to_string()),
            Who::Another(i) => {
                let others: Vec<&str> = CASHIERS.into_iter().filter(|c| *c != opener).collect();
                Some(others[usize::from(i) % others.len()].to_string())
            }
        }
    }

    fn word(self) -> &'static str {
        match self {
            Who::Nobody => "nobody",
            Who::Opener => "the opener",
            Who::Another(_) => "another",
        }
    }
}

/// What is asked for; online or offline — by the register's mode when its turn comes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Asked {
    Sell,
    Return,
    ServiceIn,
    ServiceOut,
    CashAdvance,
    ShiftOpen,
    /// A sale or a return sent through the ingress handler under a key it can be sent again by.
    Receipt {
        is_return: bool,
    },
}

/// Every kind the operator's decision speaks of.
const KINDS: [Asked; 6] = [
    Asked::Sell,
    Asked::Return,
    Asked::ServiceIn,
    Asked::ServiceOut,
    Asked::CashAdvance,
    Asked::ShiftOpen,
];

impl Asked {
    fn op(self, mode: NodeMode, wire: &DpsScript) -> Op {
        let offline = mode == NodeMode::Offline;
        match self {
            Asked::Sell if offline => Op::OfflineSell,
            Asked::Sell => Op::OnlineSell(wire.clone()),
            Asked::Return if offline => Op::OfflineReturn,
            Asked::Return => Op::OnlineReturn(wire.clone()),
            Asked::ServiceIn if offline => Op::OfflineServiceIn,
            Asked::ServiceIn => Op::OnlineServiceIn(wire.clone()),
            Asked::ServiceOut if offline => Op::OfflineServiceOut,
            Asked::ServiceOut => Op::OnlineServiceOut(wire.clone()),
            Asked::CashAdvance if offline => Op::OfflineEpz,
            Asked::CashAdvance => Op::OnlineEpz(wire.clone()),
            Asked::ShiftOpen if offline => Op::OfflineShiftOpen,
            Asked::ShiftOpen => Op::OnlineShiftOpen(wire.clone()),
            Asked::Receipt { is_return } => {
                let receipt = RoundedReceipt {
                    is_return,
                    goods_kop: 12_000,
                    rounding_kop: 0,
                    over_kop: 0,
                    split_kop: 0,
                    card_kop: 0,
                    wrong: None,
                };
                Op::Rounded(receipt, wire.clone())
            }
        }
    }
}

#[derive(Debug, Clone)]
pub enum Step {
    Ask {
        who: Who,
        what: Asked,
        wire: DpsScript,
    },
    /// The last [`Asked::Receipt`] once more, under its key.
    Again(Who),
    /// The opener's Z.
    Z,
    /// Any step of the slice-3 alphabet; its requests name the opener.
    Other(S3Op),
}

/// A register with no shift open — online, or offline in an open session — and what follows.
#[derive(Debug, Clone)]
pub struct CashierCase {
    pub offline: bool,
    pub steps: Vec<Step>,
}

// ─── the generator ───

fn who() -> impl Strategy<Value = Who> {
    prop_oneof![
        4 => Just(Who::Nobody),
        3 => Just(Who::Opener),
        3 => (0u8..2).prop_map(Who::Another),
    ]
}

fn asked() -> impl Strategy<Value = Asked> {
    prop_oneof![
        3 => Just(Asked::Sell),
        2 => Just(Asked::Return),
        2 => Just(Asked::ServiceIn),
        2 => Just(Asked::ServiceOut),
        3 => Just(Asked::CashAdvance),
        1 => Just(Asked::ShiftOpen),
    ]
}

fn wire() -> impl Strategy<Value = DpsScript> {
    prop_oneof![
        16 => Just(DpsScript::ack_path()),
        1 => Just(DpsScript::send_then_reject()),
        1 => Just(DpsScript(vec![WireResponse::Timeout])),
    ]
}

/// One request; or a receipt and its repeat, by nobody again or by the opener by name.
fn request() -> impl Strategy<Value = Vec<Step>> {
    let ask = (who(), asked(), wire()).prop_map(|(who, what, wire)| Step::Ask { who, what, wire });
    let twice = (
        who(),
        any::<bool>(),
        prop_oneof![2 => Just(Who::Nobody), 1 => Just(Who::Opener)],
    );
    prop_oneof![
        8 => ask.prop_map(|step| vec![step]),
        2 => twice.prop_map(|(who, is_return, again)| vec![
            Step::Ask {
                who,
                what: Asked::Receipt { is_return },
                wire: DpsScript::ack_path(),
            },
            Step::Again(again),
        ]),
    ]
}

fn requests(n: std::ops::RangeInclusive<usize>) -> impl Strategy<Value = Vec<Step>> {
    prop::collection::vec(request(), n).prop_map(|steps| steps.into_iter().flatten().collect())
}

/// The shift's opening, and a sale of nobody's behind it: there is money in the drawer.
fn opening() -> impl Strategy<Value = Vec<Step>> {
    (who(), wire()).prop_map(|(who, wire)| {
        vec![
            Step::Ask {
                who,
                what: Asked::ShiftOpen,
                wire,
            },
            Step::Ask {
                who: Who::Nobody,
                what: Asked::Sell,
                wire: DpsScript::ack_path(),
            },
        ]
    })
}

/// Requests offline — in the shift of the morning, or in one closed and opened again meanwhile —
/// and the delivery.
fn offline_till_the_delivery() -> impl Strategy<Value = Vec<Step>> {
    let next_shift = (opening(), requests(0..=2));
    (requests(2..=5), prop::option::weighted(0.4, next_shift)).prop_map(|(mut steps, next)| {
        if let Some((opening, after)) = next {
            steps.push(Step::Z);
            steps.extend(opening);
            steps.extend(after);
        }
        steps.push(Step::Other(S3Op::Core(Op::GoOnline(DpsScript::ack_path()))));
        steps
    })
}

fn day() -> impl Strategy<Value = Vec<Step>> {
    (
        opening(),
        requests(1..=5),
        prop::option::weighted(0.7, offline_till_the_delivery()),
        prop::option::weighted(0.15, s3_op()),
        requests(0..=2),
    )
        .prop_map(|(mut steps, online, outage, any_step, after)| {
            steps.extend(online);
            if let Some(outage) = outage {
                steps.push(Step::Other(S3Op::GoOffline));
                steps.extend(outage);
            }
            steps.extend(any_step.map(Step::Other));
            steps.extend(after);
            steps.push(Step::Z);
            steps
        })
}

pub fn case() -> impl Strategy<Value = CashierCase> {
    let morning_offline = (opening(), offline_till_the_delivery()).prop_map(|(mut open, rest)| {
        open.extend(rest);
        open.push(Step::Z);
        open
    });
    (
        prop::option::weighted(0.5, morning_offline),
        prop::collection::vec(requests(0..=1), 1),
        prop::collection::vec(day(), 1..=2),
    )
        .prop_map(|(offline, before_any_shift, days)| CashierCase {
            offline: offline.is_some(),
            steps: before_any_shift
                .into_iter()
                .flatten()
                .chain(offline.into_iter().flatten())
                .chain(days.into_iter().flatten())
                .collect(),
        })
}

/// The unjudged half: who opens the shift offline, and what is asked for in it.
pub fn unjudged_case() -> impl Strategy<Value = (Who, Vec<(Who, Asked)>)> {
    (who(), prop::collection::vec((who(), asked()), 1..=8))
}

// ─── the register ───

/// The register's write path as production builds it — `InlineWritePath` over the register's keys —
/// with the case's clock, the scripted tax service, and keys that record whose signed what.
pub async fn production_binding(
    ctx: &FuzzCtx,
    book: &SignatureBook,
    dps: Arc<ScriptedDps>,
) -> InlineWritePath {
    let keys = crate::stop_oracle::LoopKeys {
        book: Some(book.clone()),
    };
    let registry = BindingsRegistry::build_from_db(&ctx.pool_secure, &ctx.pool, dps, &keys)
        .await
        .expect("the register's keys");
    InlineWritePath::new_with_clock(ctx.app.clone(), Arc::new(registry), ctx.clock_handle())
}

struct Till {
    ctx: FuzzCtx,
    model: RefModel,
    s3: S3Model,
    book: SignatureBook,
    st: CrashState,
    /// Who the last [`Asked::Receipt`] with a document named.
    receipt_named: Option<Who>,
    /// The offline documents of requests that named nobody.
    nobodys_offline: Vec<(i64, Asked)>,
}

/// The register: its three cashiers, the primary first, and no shift.
async fn till(offline: bool) -> Till {
    let (mut ctx, model) = if offline {
        (
            FuzzCtx::new_offline_closed_shift(CODES).await,
            RefModel::new_offline_closed_shift(CODES),
        )
    } else {
        let ctx = FuzzCtx::new_online_closed_shift().await;
        slice3::seed_codes(&ctx, CODES).await;
        let mut model = RefModel::new_online_closed_shift();
        model.codes_issued = CODES;
        (ctx, model)
    };
    for cashier in CASHIERS {
        ops_repo::insert(
            &ctx.pool_secure,
            &ops_repo::NewOperator {
                operator_id: cashier.to_string(),
                fiscal_number: ctx.fn_id().to_string(),
                name: cashier.to_string(),
                key_path: format!("/keys/{cashier}.jks"),
                key_pass_enc: Coding::encode(b"secret").expect("encode"),
            },
        )
        .await
        .expect("a cashier of the register");
    }
    let book = SignatureBook::default();
    ctx.set_sign_ctx(crate::reality::signing_ctx(&book, CASHIERS[0]));
    ctx.binding = Some(book.clone());
    let mut s3 = crate::s3_model_for(&ctx).await;
    s3.roles = slice3::seed_roles(&ctx).await;
    slice3::enable_tax_service_session_rule(&ctx, &mut s3);
    Till {
        ctx,
        model,
        s3,
        book,
        st: CrashState::default(),
        receipt_named: None,
        nobodys_offline: Vec::new(),
    }
}

/// What a refused request leaves as it was: the documents, the next local number, the codes spent.
async fn spent(ctx: &FuzzCtx) -> (i64, i64, i64) {
    (
        ctx.observed_doc_count().await,
        ctx.read_next_lnd().await,
        ctx.consumed_codes_count().await,
    )
}

impl Till {
    fn name(&mut self, who: Who) {
        let named = who.names(&self.model.opener);
        self.ctx.name_in_requests(named.as_deref());
        self.model.named = named;
    }

    async fn step(&mut self, step: &Step) {
        let ack = DpsScript::ack_path;
        match step {
            Step::Ask { who, what, wire } => self.ask(*who, *what, wire).await,
            Step::Again(who) => self.again(*who).await,
            Step::Z if self.model.mode == NodeMode::Offline => {
                self.other(&S3Op::Core(Op::OfflineZReport)).await
            }
            Step::Z => self.other(&S3Op::Core(Op::OnlineZReport(ack()))).await,
            Step::Other(step) => self.other(step).await,
        }
    }

    async fn run(&mut self, step: &S3Op) -> bool {
        let class = crate::s3_step_by(
            &mut self.ctx,
            &mut self.model,
            &mut self.s3,
            step,
            &mut self.st,
        );
        Box::pin(class).await.is_some()
    }

    async fn other(&mut self, step: &S3Op) {
        self.name(Who::Opener);
        self.run(step).await;
    }

    /// The request, its answer (`refusals`) and every rule of the step's own; then: refused for its
    /// cashier — nothing was made or spent; made — the document, its request and the key it is
    /// signed with are all of the cashier the model names.
    async fn ask(&mut self, who: Who, what: Asked, wire: &DpsScript) {
        self.name(who);
        let mode = self.model.mode;
        let op = what.op(mode, wire);
        let doc = self.model.time_judged_doc(&op);
        let whose = doc.and_then(|doc| self.model.cashier_of(doc).map(str::to_string));
        let refused = doc.and_then(|doc| self.model.signer_refusal(doc));
        let before = spent(&self.ctx).await;
        if !self.run(&S3Op::Core(op)).await {
            return;
        }
        let Some(doc) = doc else {
            return;
        };
        let label = format!("{} {what:?} {mode:?}", who.word());
        if refused.is_some() {
            assert_eq!(
                spent(&self.ctx).await,
                before,
                "{label}: refused for its cashier, and yet something was made or spent \
                 (documents, the next number, the codes)"
            );
            interp::cover(format!("{NAMED}{label}: refused for the cashier"));
            return;
        }
        type Row = (i64, Option<String>, Option<String>, Option<Vec<u8>>);
        let made: Vec<Row> = sqlx::query_as(
            "SELECT fd.lnd, fd.signed_by_cashier_id, ii.signed_by_cashier_id, \
                    fd.unsigned_xml_sha256 \
             FROM fiscal_documents fd JOIN ingress_inbox ii ON ii.request_id = fd.request_id \
             WHERE fd.fiscal_number = ? AND fd.lnd >= ? AND fd.doc_type = ?",
        )
        .bind(self.ctx.fn_id())
        .bind(before.1)
        .bind(doc.as_str())
        .fetch_all(&self.ctx.pool)
        .await
        .expect("the request's document");
        for (lnd, document, request, sha) in &made {
            let key = sha.as_ref().map(|sha| {
                let book = self.book.lock().unwrap();
                book.get(sha).cloned()
            });
            assert_eq!(
                (document, request, key.as_ref().unwrap_or(&whose)),
                (&whose, &whose, &whose),
                "{label}: the cashier of the document {lnd}, of its request and of the key it is \
                 signed with (left) is the one the model names (right)"
            );
            if who == Who::Nobody && mode == NodeMode::Offline {
                self.nobodys_offline.push((*lnd, what));
            }
        }
        if !made.is_empty() {
            interp::cover(format!("{NAMED}{label}: made"));
            if matches!(what, Asked::Receipt { .. }) {
                self.receipt_named = Some(who);
            }
        }
    }

    /// The same receipt again is answered from the document it has (`interp::rounded_repeat` holds
    /// the answer to it), whoever it names now: nothing is made.
    async fn again(&mut self, who: Who) {
        self.name(who);
        let before = spent(&self.ctx).await;
        let ran = self
            .run(&S3Op::Core(Op::RoundedRepeat { other: false }))
            .await;
        assert_eq!(spent(&self.ctx).await, before, "a repeat made something");
        if let (true, Some(first)) = (ran, self.receipt_named) {
            interp::cover(format!("{AGAIN}{}, then {}", first.word(), who.word()));
        }
    }
}

const NAMED: &str = "cashier named: ";
const AGAIN: &str = "cashier named, sent again: ";
const DELIVERED: &str = "cashier named, nobody, delivered: ";

pub async fn drive(case: &CashierCase) {
    let mut till = till(case.offline).await;
    for step in &case.steps {
        till.step(step).await;
    }
    let Till {
        ctx,
        model,
        st,
        book,
        nobodys_offline,
        ..
    } = till;
    let ctx = crate::finish_s3(ctx, &model, st, Some(&book)).await;
    let ledger = ctx.read_ledger().await;
    for (lnd, what) in nobodys_offline {
        if ledger.get(&lnd) == Some(&DocState::Ack) {
            interp::cover(format!("{DELIVERED}{what:?}"));
        }
    }
}

/// The ledger's rule on its own, with no model in front of it: whatever anybody asks for offline,
/// whatever the answers, the link's return delivers every document there is and the register works.
pub async fn drive_unjudged(opens: Who, asks: &[(Who, Asked)]) {
    let mut ctx = till(true).await.ctx;
    let mut opener = CASHIERS[0].to_string();
    let requests = std::iter::once((opens, Asked::ShiftOpen)).chain(asks.iter().copied());
    for (who, what) in requests {
        ctx.name_in_requests(who.names(&opener).as_deref());
        let op = what.op(NodeMode::Offline, &DpsScript::ack_path());
        let _ = Box::pin(interp::run_op(&mut ctx, &op)).await;
        let now: Option<String> = sqlx::query_scalar(
            "SELECT s.opened_by_cashier_id FROM node_state ns \
             JOIN shifts s ON s.shift_id = ns.current_shift_id WHERE ns.fiscal_number = ?",
        )
        .bind(ctx.fn_id())
        .fetch_optional(&ctx.pool)
        .await
        .expect("the shift's opener");
        opener = now.expect("a shift is open");
    }
    let delivery = Op::GoOnline(DpsScript::ack_path());
    let answer = Box::pin(interp::run_op(&mut ctx, &delivery)).await;
    no_document_is_refused_for_its_signer(&ctx).await;
    let ledger = ctx.read_ledger().await;
    assert_eq!(ctx.read_node_mode().await, NodeMode::Online, "{answer:?}");
    assert!(
        ledger.values().all(|state| *state == DocState::Ack),
        "a document is not delivered: {ledger:?}"
    );
}

/// The ledger's rule, held at the end of every lane's case: the gateway never refuses a document of
/// its own for its signer at the send — offline that is a receipt the customer holds, refused in
/// the drain, and a register stopped by it. And, said of what stands before the drain: every
/// document issued offline that only the shift's opener may sign is his.
pub async fn no_document_is_refused_for_its_signer(ctx: &FuzzCtx) {
    let refused: Vec<String> = sqlx::query_scalar(
        "SELECT event_payload_json FROM audit_log \
         WHERE event_type = 'SIGNER_CASHIER_MISMATCH' AND entity_type = 'fiscal_document'",
    )
    .fetch_all(&ctx.pool)
    .await
    .expect("the refusals at the send");
    assert!(
        refused.is_empty(),
        "a document was refused for its signer when it was to be sent (the register is {:?} now, \
         its shift {:?}): {refused:?}",
        ctx.read_node_mode().await,
        ctx.read_shift_state().await
    );
    let strangers: Vec<(i64, String, Option<String>, String)> = sqlx::query_as(
        "SELECT fd.lnd, fd.doc_type, fd.signed_by_cashier_id, s.opened_by_cashier_id \
         FROM fiscal_documents fd JOIN shifts s ON s.shift_id = fd.shift_id \
         WHERE fd.fiscal_number = ? AND fd.offline_fiscal_no IS NOT NULL \
           AND fd.doc_type IN ('SELL', 'RETURN', 'SERVICE_IN', 'SERVICE_OUT', 'CASH_ADVANCE_EPZ') \
           AND fd.signed_by_cashier_id IS NOT s.opened_by_cashier_id",
    )
    .bind(ctx.fn_id())
    .fetch_all(&ctx.pool)
    .await
    .expect("the offline documents and their shifts");
    assert!(
        strangers.is_empty(),
        "issued offline by another cashier than the shift's opener (number, type, his, the \
         opener): {strangers:?}"
    );
}

/// Each kind is asked by nobody and by another cashier, online and offline, and what nobody's
/// request made offline is delivered.
pub fn hold_the_reach(cases: u32) {
    let met = interp::coverage();
    for (label, n) in met.iter().filter(|(l, _)| l.starts_with("cashier named")) {
        eprintln!("TRACE {n:>5}  {label}");
    }
    let mut demanded = vec![
        format!("{AGAIN}nobody, then nobody"),
        format!("{AGAIN}nobody, then the opener"),
    ];
    for kind in KINDS {
        for mode in [NodeMode::Online, NodeMode::Offline] {
            demanded.push(format!("{NAMED}nobody {kind:?} {mode:?}: made"));
            demanded.push(match kind {
                // Whoever opens a shift is its opener.
                Asked::ShiftOpen => format!("{NAMED}another {kind:?} {mode:?}: made"),
                _ => format!("{NAMED}another {kind:?} {mode:?}: refused for the cashier"),
            });
        }
        demanded.push(format!("{DELIVERED}{kind:?}"));
    }
    let at_least = usize::try_from(cases / 16).expect("a number").max(1);
    for label in demanded {
        let n = met.get(&label).copied().unwrap_or(0);
        assert!(n >= at_least, "{label}: {n} in {cases} cases");
    }
}
