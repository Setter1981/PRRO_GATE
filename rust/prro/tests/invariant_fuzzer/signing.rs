//! Bd `PRRO_GATE-yeue` — a key that signs nothing for ONE document, then works again
//! ([`Op::KeyFails`]), at a generated moment of the lanes that issue shift documents and receipts.
//!
//! What must hold then, derived here from the model's own prediction of the step with a working key
//! ([`Failing::predict`]):
//! - the request is told `SIGN_FAILED`; told `OFFLINE_SESSION_BEGIN_PENDING`, with nothing minted
//!   for it, when the signature that failed was the session's BEGIN's;
//! - the document is `ABORTED` and nothing was issued: no send, the chain's seed where it was. Its
//!   local number is spent, and its offline code, which is taken before the signature;
//! - the shift is where it was before the request, and the Z number a Z took is the next Z's again.
//!   Everything else of the register, the drawer and the opener included, is as it was.
//!
//! The ledger, the seed, the codes, the shift and the mode are held to that state by the step's own
//! differential (`harness_step`); what the model keeps no word for is [`Failing::check_after`]'s.
//! That the register then reaches a closed shift and a closed session by itself is the judgement of
//! the lane's end (the settle, `stop_oracle`, `invariant_scan`) and of the steps in between.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use prro::crypto::errors::{CryptoError, SignKind};
use prro::crypto::provider::{
    CertDer, CryptoProvider, DstuVerifyResult, SignCmsRequest, SignedCmsBytes,
};
use prro::crypto::session::SigningSession;
use prro::db::models::enums::DocState;

use crate::interp::{FuzzCtx, RealOutcome};
use crate::model::{ExpectedOutcome, RefModel};
use crate::op::{DpsScript, Op};
use crate::refusals::Answer;
use crate::rounded_request::Bits;
use crate::slice3::S3Op;

// ─── The key ───

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Phase {
    #[default]
    Healthy,
    /// It fails at the next step, after this many signatures.
    Armed(u8),
    /// The step runs.
    Active { left: u8, failed: bool },
}

/// A register's key, as the steps of a case leave it.
#[derive(Default)]
pub struct Key {
    phase: Mutex<Phase>,
    wrapped: AtomicBool,
}

impl Key {
    /// It fails at the next step. Answers the provider the register signs with from now on:
    /// `inner` behind this key, once for a register.
    pub fn arm(
        self: &Arc<Self>,
        signs: u8,
        inner: Arc<dyn CryptoProvider>,
    ) -> Arc<dyn CryptoProvider> {
        *self.phase.lock().unwrap() = Phase::Armed(signs);
        if self.wrapped.swap(true, Ordering::SeqCst) {
            inner
        } else {
            Arc::new(Signer {
                inner,
                key: Arc::clone(self),
            })
        }
    }

    fn armed(&self) -> Option<u8> {
        match *self.phase.lock().unwrap() {
            Phase::Armed(signs) => Some(signs),
            _ => None,
        }
    }

    /// The step begins.
    fn begin(&self) {
        if let Some(left) = self.armed() {
            *self.phase.lock().unwrap() = Phase::Active {
                left,
                failed: false,
            };
        }
    }

    /// The step is over: the key works again. Did it fail?
    pub fn end(&self) -> bool {
        let phase = std::mem::take(&mut *self.phase.lock().unwrap());
        matches!(phase, Phase::Active { failed: true, .. })
    }

    /// Does this signature fail?
    fn fails_now(&self) -> bool {
        match &mut *self.phase.lock().unwrap() {
            Phase::Active {
                left: 0,
                failed: failed @ false,
            } => {
                *failed = true;
                true
            }
            Phase::Active { left, .. } => {
                *left = left.saturating_sub(1);
                false
            }
            _ => false,
        }
    }
}

struct Signer {
    inner: Arc<dyn CryptoProvider>,
    key: Arc<Key>,
}

#[async_trait::async_trait]
impl CryptoProvider for Signer {
    async fn sign_cms_detached(
        &self,
        request: SignCmsRequest<'_>,
    ) -> Result<SignedCmsBytes, CryptoError> {
        if self.key.fails_now() {
            Err(CryptoError::CmsSign {
                reason: SignKind::BackendError,
            })
        } else {
            self.inner.sign_cms_detached(request).await
        }
    }
    async fn verify_dstu(
        &self,
        digest: &[u8],
        signature: &[u8],
        public_key: &[u8],
    ) -> Result<DstuVerifyResult, CryptoError> {
        self.inner.verify_dstu(digest, signature, public_key).await
    }
    async fn unwrap_envelope(
        &self,
        envelope: &[u8],
        originator: &[u8],
        session: &SigningSession,
    ) -> Result<Vec<u8>, CryptoError> {
        self.inner
            .unwrap_envelope(envelope, originator, session)
            .await
    }
    async fn fetch_cert_by_ski(
        &self,
        urls: &[String],
        ski: &[u8; 32],
        timeout: Duration,
    ) -> Result<CertDer, CryptoError> {
        self.inner.fetch_cert_by_ski(urls, ski, timeout).await
    }
}

// ─── The model ───

/// The step's wire answer does not matter: nothing is sent.
fn with_a_clean_link(op: &Op) -> Op {
    let ack = DpsScript::ack_path;
    match op {
        Op::OnlineSell(_) => Op::OnlineSell(ack()),
        Op::OnlineReturn(_) => Op::OnlineReturn(ack()),
        Op::OnlineServiceIn(_) => Op::OnlineServiceIn(ack()),
        Op::OnlineServiceOut(_) => Op::OnlineServiceOut(ack()),
        Op::OnlineShiftOpen(_) => Op::OnlineShiftOpen(ack()),
        Op::OnlineZReport(_) => Op::OnlineZReport(ack()),
        Op::OnlineEpz(_) => Op::OnlineEpz(ack()),
        Op::Rounded(receipt, _) => Op::Rounded(*receipt, ack()),
        other => other.clone(),
    }
}

/// A step whose signature fails.
pub struct Failing {
    /// The register after it.
    after: RefModel,
    /// The document nobody signed.
    lnd: i64,
    code: &'static str,
    next_z: Option<i64>,
    sends: usize,
}

impl Failing {
    /// What `op` leaves of the register when the key signs `signs` documents and then fails.
    /// `None`: the step signs no more than that, or nothing.
    fn predict(model: &RefModel, op: &Op, signs: u8) -> Option<Self> {
        let mut healthy = model.clone();
        let with_a_working_key = healthy.apply(&with_a_clean_link(op));
        let minted: Vec<i64> = healthy
            .docs
            .range(model.next_lnd..)
            .map(|(lnd, _)| *lnd)
            .collect();
        // Of an automatic Z on a register that is neither online nor offline the model says nothing:
        // the node refuses it, and nothing is signed.
        let lnd = *minted
            .get(usize::from(signs))
            .filter(|_| with_a_working_key != ExpectedOutcome::Fault)?;
        let begins = healthy.session_has_begin && !model.session_has_begin;

        let mut after = model.clone();
        // Before any signature: the time gate, the Z gate's strict pass, the lost code request.
        after.time = healthy.time.clone();
        for (lnd, state) in &mut after.docs {
            *state = healthy.docs[lnd];
        }
        after.settled_before_document = healthy.settled_before_document;
        if healthy.settled_before_document.is_some() {
            after.seed = healthy.settled_before_document;
        }
        if healthy.pending_t112.is_none() {
            after.pending_t112 = None;
        }
        // The BEGIN signed before it is issued.
        if begins && signs > 0 {
            let begin = minted[0];
            after.docs.insert(begin, DocState::OfflineLocalAck);
            after.doc_prev.insert(begin, healthy.doc_prev[&begin]);
            after.offline_origin_lnds.insert(begin);
            after.session_has_begin = true;
            after.session_from_lnd = Some(begin);
            after.codes_consumed += 1;
            after.seed = healthy.doc_prev[&lnd];
        }
        after.docs.insert(lnd, DocState::Aborted);
        after.doc_prev.insert(lnd, healthy.doc_prev[&lnd]);
        after.next_lnd = lnd + 1;
        if healthy.offline_origin_lnds.contains(&lnd) {
            after.offline_origin_lnds.insert(lnd);
            after.codes_consumed += 1;
        }
        Some(Self {
            after,
            lnd,
            code: if begins && signs == 0 {
                "OFFLINE_SESSION_BEGIN_PENDING"
            } else {
                "SIGN_FAILED"
            },
            next_z: None,
            sends: 0,
        })
    }

    /// The step begins: does its key fail, and what then?
    pub async fn before_a_step(ctx: &FuzzCtx, model: &RefModel, op: &Op) -> Option<Self> {
        let signs = ctx.key.armed().filter(|_| chance(op) > 0)?;
        let failing = Self::predict(model, op, signs);
        ctx.key.begin();
        Some(Self {
            next_z: next_z(ctx).await,
            sends: ctx.send_calls(),
            ..failing?
        })
    }

    pub fn answer(&self) -> Answer {
        Answer::Code(self.code)
    }

    /// The step's prediction, and the model moved on.
    pub fn outcome(&self, model: &mut RefModel) -> ExpectedOutcome {
        *model = self.after.clone();
        ExpectedOutcome::NoIssuanceRow
    }

    /// After the step's differential: what the model keeps no word for.
    pub async fn check_after(&self, ctx: &FuzzCtx, op: &Op) {
        let (doc_type, state, offline): (String, String, bool) = sqlx::query_as(
            "SELECT doc_type, state, offline_fiscal_no IS NOT NULL FROM fiscal_documents \
             WHERE fiscal_number = ? AND lnd = ?",
        )
        .bind(ctx.fn_id())
        .bind(self.lnd)
        .fetch_one(&ctx.pool)
        .await
        .expect("the document nobody signed");
        assert_eq!(state, "ABORTED", "{op:?}: the {doc_type} nobody signed");
        assert_eq!(
            ctx.send_calls(),
            self.sends,
            "{op:?}: a send although the {doc_type} was not signed"
        );
        assert_eq!(
            next_z(ctx).await,
            self.next_z,
            "{op:?}: the Z number of a Z nobody signed is the next Z's"
        );
        let lane = if offline { "offline" } else { "online" };
        reached(format!("{doc_type} {lane}, told {}", self.code));
    }
}

/// After the step's request: the key failed exactly when the model says so. (After [`Op::KeyFails`]
/// itself it stays armed, for the step behind it.)
pub fn after_the_request(ctx: &FuzzCtx, failing: Option<&Failing>, op: &Op, real: &RealOutcome) {
    if !matches!(op, Op::KeyFails { .. }) {
        assert_eq!(
            ctx.key.end(),
            failing.is_some(),
            "{op:?}: the key failed (left) exactly when the model has a document for it (right) — \
             {real:?}"
        );
    }
}

async fn next_z(ctx: &FuzzCtx) -> Option<i64> {
    sqlx::query_scalar("SELECT next_z_report_number FROM node_state WHERE fiscal_number = ?")
        .bind(ctx.fn_id())
        .fetch_one(&ctx.pool)
        .await
        .expect("the register's next Z number")
}

// ─── What the run reached ───

struct Reach(std::collections::BTreeMap<String, usize>);

impl Drop for Reach {
    fn drop(&mut self) {
        for (what, n) in &self.0 {
            eprintln!("TRACE a key that failed: {n:>6}  {what}");
        }
    }
}

thread_local! {
    static REACH: std::cell::RefCell<Reach> = const {
        std::cell::RefCell::new(Reach(std::collections::BTreeMap::new()))
    };
}

fn reached(what: String) {
    crate::interp::cover(format!("signing: {what}"));
    REACH.with(|r| *r.borrow_mut().0.entry(what).or_default() += 1);
}

// ─── The generator ───

/// At most so many failures in one case: five attempts at a session's BEGIN is the gateway's own
/// cap, and a case is there to see what comes after one.
const AT_MOST: usize = 2;

/// Of a hundred steps of this kind, before how many the key fails. Zero: the step signs nothing, or
/// signs what the model does not predict (an END of a delivery, a crash, a code request).
fn chance(op: &Op) -> u64 {
    match op {
        Op::OnlineShiftOpen(_)
        | Op::OfflineShiftOpen
        | Op::OnlineZReport(_)
        | Op::OfflineZReport
        | Op::AutoZTick => 25,
        Op::OnlineSell(_)
        | Op::OfflineSell
        | Op::OnlineReturn(_)
        | Op::OfflineReturn
        | Op::OnlineServiceIn(_)
        | Op::OnlineServiceOut(_)
        | Op::OfflineServiceIn
        | Op::OfflineServiceOut
        | Op::OnlineEpz(_)
        | Op::OfflineEpz
        | Op::PaidSell(_)
        | Op::PaidReturn(_) => 8,
        _ => 0,
    }
}

/// A step of a lane, as the generator sees it.
pub trait Step: Clone + std::fmt::Debug {
    fn chance(&self) -> u64;
    /// `op` on this step's register.
    fn put(&self, op: Op) -> Self;
}

impl Step for Op {
    fn chance(&self) -> u64 {
        chance(self)
    }
    fn put(&self, op: Op) -> Self {
        op
    }
}

impl Step for S3Op {
    fn chance(&self) -> u64 {
        match self {
            S3Op::Core(op) => chance(op),
            S3Op::OfflineShiftOpenBy(_) => chance(&Op::OfflineShiftOpen),
            _ => 0,
        }
    }
    fn put(&self, op: Op) -> Self {
        S3Op::Core(op)
    }
}

impl<T: Step> Step for (usize, T) {
    fn chance(&self) -> u64 {
        self.1.chance()
    }
    fn put(&self, op: Op) -> Self {
        (self.0, self.1.put(op))
    }
}

/// Put [`Op::KeyFails`] right before some steps of a drawn case that sign, on their register. A
/// pure function of what was drawn, like `strategy::with_baskets`, and applied after everything
/// else: every seed and every deterministic pin decodes to the steps it decoded to before, plus
/// these. Where the key fails at once, the step nobody signed is mostly one more, put before the
/// drawn one: the drawn step is then asked with a working key, and a seed keeps the story it was
/// committed for.
pub fn with_a_failing_key<T: Step>(steps: Vec<T>) -> Vec<T> {
    let case = format!("{steps:?}");
    let mut put = 0;
    let mut out = Vec::with_capacity(steps.len() + 2 * AT_MOST);
    for (i, step) in steps.into_iter().enumerate() {
        let mut bits = Bits::of("a failing key", &case, i);
        if put < AT_MOST && bits.below(100) < step.chance() {
            put += 1;
            let signs = u8::from(bits.below(4) == 0);
            out.push(step.put(Op::KeyFails { signs }));
            if signs == 0 && bits.below(6) != 0 {
                out.push(step.clone());
            }
        }
        out.push(step);
    }
    out
}

// ─── The step does what it says ───

/// The key failed on `what`.
fn met(what: &str) {
    let met = crate::interp::coverage();
    assert!(
        met.contains_key(&format!("signing: {what}")),
        "{what} not met: {met:?}"
    );
}

/// Drive `steps` from the lanes' open shift, and see that the key failed on `what`.
fn sees(what: &str, offline: bool, steps: &[Op]) {
    crate::drive(steps, offline);
    met(what);
}

const SIGNS_NOTHING: Op = Op::KeyFails { signs: 0 };

#[test]
fn a_receipt_nobody_signed_online_is_seen() {
    let sale = || Op::OnlineSell(DpsScript::ack_path());
    let steps = [sale(), SIGNS_NOTHING, sale(), sale()];
    sees("SELL online, told SIGN_FAILED", false, &steps);
}

#[test]
fn a_receipt_nobody_signed_offline_is_seen() {
    let steps = [Op::KeyFails { signs: 1 }, Op::OfflineSell, Op::OfflineSell];
    sees("SELL offline, told SIGN_FAILED", true, &steps);
}

#[test]
fn a_session_begin_nobody_signed_is_seen() {
    let steps = [SIGNS_NOTHING, Op::OfflineSell, Op::OfflineSell];
    let what = "OFFLINE_SESSION_BEGIN offline, told OFFLINE_SESSION_BEGIN_PENDING";
    sees(what, true, &steps);
}

/// Bd `PRRO_GATE-yeue`.
#[test]
fn a_z_nobody_signed_online_is_seen() {
    let z = || Op::OnlineZReport(DpsScript::ack_path());
    let steps = [SIGNS_NOTHING, z(), z()];
    sees("Z_REPORT online, told SIGN_FAILED", false, &steps);
}

/// Bd `PRRO_GATE-yeue`.
#[test]
fn a_z_nobody_signed_offline_is_seen() {
    let z = Op::OfflineZReport;
    let steps = [Op::OfflineSell, SIGNS_NOTHING, z.clone(), z];
    sees("Z_REPORT offline, told SIGN_FAILED", true, &steps);
}

/// Bd `PRRO_GATE-yeue`.
#[test]
fn an_opening_nobody_signed_online_is_seen() {
    let open = || Op::OnlineShiftOpen(DpsScript::ack_path());
    let z = Op::OnlineZReport(DpsScript::ack_path());
    let steps = [z, SIGNS_NOTHING, open(), open()];
    sees("SHIFT_OPEN online, told SIGN_FAILED", false, &steps);
}

/// Bd `PRRO_GATE-yeue`: the next shift of a long outage, beside the one closed offline.
#[test]
fn an_opening_nobody_signed_offline_is_seen() {
    let open = Op::OfflineShiftOpen;
    let steps = [
        Op::OfflineSell,
        Op::OfflineZReport,
        SIGNS_NOTHING,
        open.clone(),
        open,
        Op::OfflineSell,
    ];
    crate::drive_outage(&crate::outage_days::OutageCase {
        codes: 20,
        carry: false,
        lifted: crate::time_model::Lifted::default(),
        steps: steps.map(S3Op::Core).to_vec(),
    });
    met("SHIFT_OPEN offline, told SIGN_FAILED");
}
