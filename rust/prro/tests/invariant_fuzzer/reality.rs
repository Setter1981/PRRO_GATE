//! Fuzzer reality lane (audit 2026-12-13, `fuzzer-reality-audit.md` Table 1 rows 1–3 and 14–16,
//! slice order items 4 and 5(a)) — several registers on ONE simulated tax server with every live
//! rule on (`ServerRules::REALISTIC`, one shared `KeyShiftRegistry`), four cashiers (two senior,
//! two ordinary; operator decision "3 registers, 4 cashiers"), and registers that start from a
//! CLOSED shift as a real register does, not only from a seeded open one.
//!
//! What the lane exercises that no other lane can:
//! - **one key, one open shift across registers** (rehearsal 2026-12-13): a shift open by a
//!   cashier whose shift is open on another register — online the server refuses it `-2 "this key
//!   opens a shift on another device fn <N>"` and the gateway leaves the register closed and
//!   usable (#512); offline the gateway cannot know, and the drain meets the refusal;
//! - **one signer per shift** (E9, E39): a sale / return / service cash by anybody but the shift's
//!   opener is refused by the gateway before anything is minted (#514); the Z may be another
//!   cashier's (E9b — the gateway asks the opener or a senior cashier);
//! - **the END of an offline session moves the shift's signer** (E40): production signs the END
//!   with the register's PRIMARY key; with the primary not the opener the server accepts the END
//!   and then refuses the opener's sales `-2` until the Z. A KNOWN defect scheduled after the
//!   pilot — the model predicts what the server does, behind [`END_SIGNED_BY_PRIMARY`];
//! - an offline session BEGIN signed with the shift opener's key (#514), checked by the server.
//!
//! **Who signed what.** Every key of the lane is a recording key over the fuzzer's deterministic
//! crypto: it writes down which cashier signed which canonical XML ([`SignatureBook`]), and the
//! simulated server reads a document's signer from that book — the key that really signed it, the
//! BEGIN and the END included. The registers' keys are loaded through production's own registry
//! (`BindingsRegistry::build_from_db`, an `operators` row per cashier per register) and handed to
//! `inline::run` the way the production binding hands them, so the BEGIN's key is chosen by
//! production (`inline::begin_signer`), not by the harness.
//!
//! **What the model predicts.** The generator never scripts a refusal: every answer is the link's
//! clean one (`[Ack, Ack]`), and the SERVER's rules decide. [`ServerWorld`] is the model's own
//! mirror of the server (per register: the shift, its opener, its signer, the offline session;
//! across registers: which key holds an open shift where), moved only by the documents the model
//! predicts the server takes. Before a step the lane asks it for the server's verdict on every
//! document the step puts on the wire; a predicted refusal turns the core model's script into the
//! refusal leaf (production routes the server's `-2` exactly like the leaf), and after the step
//! the refusals the simulated server really gave must be exactly the predicted ones
//! (`PeerLedger::take_rule_refusals`). The gateway's own refusals (#514's signer check, the
//! shift-close role check) are predicted here too.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use proptest::prelude::*;
use sha2::{Digest, Sha256};

use prro::crypto::errors::CryptoError;
use prro::crypto::provider::{
    CertDer, CryptoProvider, DstuVerifyResult, SignCmsRequest, SignedCmsBytes,
};
use prro::crypto::session::SigningSession;
use prro::db::models::enums::{DocState, DocType, NodeMode, ShiftState};
use prro::db::repositories::cashier_roles::{self, CashierRole};
use prro::db::repositories::operators as ops_repo;
use prro::runtime::bindings::{BindingsRegistry, KeyLoadFailure, OperatorKeyLoader};
use prro::runtime::coding::Coding;
use prro::services::write_path::stage_sign::SigningContext;
use prro::transports::dps::channel::DpsChannel;

use crate::common::scripted_dps::{
    KeyShiftRegistry, PeerLedger, ScriptedDps, ServerRules, SignatureBook,
};
use crate::common::DetCrypto;
use crate::interp::FuzzCtx;
use crate::model::{ExpectedOutcome, RefModel};
use crate::op::{Aim, Basket, DpsScript, Op, RoundedReceipt};
use crate::slice3::{self, S3Model, S3Op};

/// The lane's cashiers: two senior, two ordinary. Every register knows all four (an `operators`
/// row each), so any of them can sign anywhere — what the server then makes of it is the point.
pub const CASHIERS: [&str; 4] = [
    "fuzz-senior-1",
    "fuzz-senior-2",
    "fuzz-cashier-1",
    "fuzz-cashier-2",
];

/// The cached role (`cashier_roles.senior`) of a lane cashier.
pub fn is_senior(cashier: &str) -> bool {
    cashier.starts_with("fuzz-senior")
}

/// Register `r`'s PRIMARY cashier — the first `operators` row, whose key signs what the gateway
/// signs without a cashier in hand (the drain's END). Spread over both roles.
pub fn primary_of(r: usize) -> &'static str {
    [CASHIERS[0], CASHIERS[2], CASHIERS[1], CASHIERS[3]][r % 4]
}

/// Register `r`'s fiscal number (`r = 0` is the interpreter's primary fixture register).
pub fn register_fn(r: usize) -> String {
    assert!(r < 9, "the reality lane numbers at most 9 registers");
    format!("400000000{}", r + 1)
}

/// Offline codes each register starts with: two sessions' worth for a short case.
pub const REALITY_CODES: i64 = 12;

/// Print oracle (2026-12-15) — what register `r`'s sales / returns carry: register 0 the untaxed
/// line, register 1 the excise group «ГБ» (the rehearsal's), register 2 the mixed basket («ГА»
/// VAT + excise, «ДБ» 7.5 %, «Ж» no VAT), register 3 «Ж» alone. A property of the register, not a
/// step: the lane's alphabet and its corpus stay as they are, and every case with a sale on
/// registers 1 / 2 puts taxed `<TXS>` rows (`DTI` / `DTO`) into its Z and X.
pub fn basket_of(r: usize) -> Basket {
    [Basket::Plain, Basket::Excise, Basket::Mixed, Basket::NoVat][r % 4]
}

/// KNOWN DEFECT (E40, 2026-12-13; operator decision: fixed after the pilot). The drain signs an
/// offline session's END with the register's PRIMARY key (`backlog_drain.rs` — the drain's signing
/// context is the primary operator's; the lane hands the drain the primary's key exactly so). The
/// server takes an END's signer as the shift's signer (E40), so with the primary not the opener
/// every later document of the opener in that shift — a sale, the next session's BEGIN — is
/// refused `-2 "there can be only one signatory within a shift"` until a Z closes it. The model
/// predicts exactly that. When the fix lands (the END signed with the shift opener's key — and the
/// lane's drain given the register keys to pick it), flip this to `false`: the model then predicts
/// the opener as the END's signer and no lock.
pub const END_SIGNED_BY_PRIMARY: bool = true;

// ─── The alphabet ───

/// Who signs a document: the register's current shift opener (the common case — a cashier selling
/// in their own shift; the primary when no shift is open) or one named cashier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Who {
    Opener,
    Cashier(u8),
}

/// The document a [`ROp::Doc`] asks for. Online or offline is the register's mode, as in
/// production (one request, the write path dispatches by the node's mode).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RKind {
    Open,
    Sell,
    Return,
    ServiceIn,
    ServiceOut,
    Z,
    /// Cash rounding ([`Op::Rounded`]) — never drawn by [`kind`]: put in by
    /// `strategy::with_rounding`.
    Rounded(RoundedReceipt),
    /// The register's last [`RKind::Rounded`] request sent again ([`Op::RoundedRepeat`]).
    RoundedRepeat {
        other: bool,
    },
}

/// One step of the reality lane. `reg` is taken modulo the case's register count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ROp {
    /// A document by `who` on register `reg`.
    Doc { reg: u8, kind: RKind, who: Who },
    /// The register goes offline (`prro::admin::go_offline`).
    GoOffline { reg: u8 },
    /// The register comes back: the return-online probe, then the drain (the clean link).
    GoOnline { reg: u8 },
    /// PRRO_GATE-91b — the clock moves on (every register's: one gateway, one clock).
    AdvanceClock(i64),
    /// PRRO_GATE-91b — the automatic Z's tick for register `reg` (a due shift is closed by its Z,
    /// signed as the shift's opener — `auto_z.rs` recovers the signer from the SHIFT_OPEN).
    AutoZTick { reg: u8 },
    /// bd `PRRO_GATE-ljsc` — the register comes back and the END of its session is answered `how`
    /// (a fault on top of the server's rules, which never refuse an END). Drawn only by
    /// `refused_end::reality_case`, after every other step.
    EndRefused { reg: u8, how: Aim },
}

impl ROp {
    pub fn reg(&self, n: usize) -> usize {
        usize::from(self.drawn_reg()) % n
    }

    fn drawn_reg(&self) -> u8 {
        match self {
            ROp::Doc { reg, .. }
            | ROp::GoOffline { reg }
            | ROp::GoOnline { reg }
            | ROp::EndRefused { reg, .. }
            | ROp::AutoZTick { reg } => *reg,
            ROp::AdvanceClock(_) => 0,
        }
    }
}

/// A case: each register's start (`Some(i)`: a shift open by `CASHIERS[i]`, seeded on both sides;
/// `None`: no shift — a real register's first state), then the step stream.
pub type RealityCase = (Vec<Option<u8>>, Vec<ROp>);

fn who() -> impl Strategy<Value = Who> {
    prop_oneof![
        4 => Just(Who::Opener),
        2 => (0..4u8).prop_map(Who::Cashier),
    ]
}

fn kind() -> impl Strategy<Value = RKind> {
    prop_oneof![
        2 => Just(RKind::Open),
        5 => Just(RKind::Sell),
        1 => Just(RKind::Return),
        1 => Just(RKind::ServiceIn),
        1 => Just(RKind::ServiceOut),
        2 => Just(RKind::Z),
    ]
}

/// One step on register `reg`.
fn step(reg: u8) -> impl Strategy<Value = ROp> {
    prop_oneof![
        10 => (kind(), who()).prop_map(move |(kind, who)| ROp::Doc { reg, kind, who }),
        2 => Just(ROp::GoOffline { reg }),
        2 => Just(ROp::GoOnline { reg }),
    ]
}

/// A burst: a few steps on ONE register. A register's story (open, go offline, sell, come back,
/// sell again) needs several of its own steps in a row; steps scattered one by one over the
/// registers almost never tell one. Register indices are drawn from `0..60` (a multiple of 3, 4
/// and 5) so every register count of a night run gets an even share.
fn burst() -> impl Strategy<Value = Vec<ROp>> {
    (0..60u8).prop_flat_map(|reg| prop::collection::vec(step(reg), 1..=6))
}

/// A reality case for up to 9 registers (the starts beyond the case's count are ignored). The
/// time steps (PRRO_GATE-91b) are put between the drawn steps by a pure function of them
/// (`strategy::with_time`: no draw of their own, so every seed decodes to the steps it did, plus
/// the time steps); an automatic Z goes to the register of the step it precedes.
pub fn case() -> impl Strategy<Value = RealityCase> {
    (
        prop::collection::vec(prop::option::of(0..4u8), 9),
        prop::collection::vec(burst(), 1..=8),
    )
        .prop_map(|(starts, bursts)| {
            let steps = bursts.into_iter().flatten().collect();
            let steps = crate::strategy::with_time(steps, |next: &ROp, op| match op {
                Op::AdvanceClock(seconds) => ROp::AdvanceClock(seconds),
                _ => ROp::AutoZTick {
                    reg: match *next {
                        ROp::Doc { reg, .. }
                        | ROp::GoOffline { reg }
                        | ROp::GoOnline { reg }
                        | ROp::EndRefused { reg, .. }
                        | ROp::AutoZTick { reg } => reg,
                        ROp::AdvanceClock(_) => 0,
                    },
                },
            });
            // Cash rounding: the shift's opener sells, on the register of the step it precedes.
            let steps = crate::strategy::with_rounding(
                steps,
                |next: &ROp| next.drawn_reg().into(),
                |next, op| ROp::Doc {
                    reg: next.drawn_reg(),
                    kind: match op {
                        Op::Rounded(receipt, _) => RKind::Rounded(receipt),
                        Op::RoundedRepeat { other } => RKind::RoundedRepeat { other },
                        other => unreachable!("not a cash-rounding step: {other:?}"),
                    },
                    who: Who::Opener,
                },
            );
            (starts, steps)
        })
}

/// The starts actually used for `n` registers: a cashier holds at most one open shift on the
/// server, so a start naming a cashier already opening another register starts closed instead.
pub fn effective_starts(starts: &[Option<u8>], n: usize) -> Vec<Option<&'static str>> {
    let mut used = BTreeSet::new();
    (0..n)
        .map(|r| {
            let c = starts.get(r).copied().flatten()?;
            let cashier = CASHIERS[usize::from(c) % 4];
            used.insert(cashier).then_some(cashier)
        })
        .collect()
}

// ─── The model's mirror of the tax server ───

/// A document as the server judges it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocKind {
    Begin,
    End,
    ShiftOpen,
    Z,
    /// A sale, a return, service cash in / out — any document of a shift that neither opens nor
    /// closes it.
    Receipt,
}

impl DocKind {
    fn of(kind: RKind) -> Self {
        match kind {
            RKind::Open => DocKind::ShiftOpen,
            RKind::Z => DocKind::Z,
            _ => DocKind::Receipt,
        }
    }
}

/// What the server holds for one register.
#[derive(Debug, Clone, Default)]
pub struct ServerReg {
    pub shift_open: bool,
    /// The key that opened the open shift (the key the cross-register rule holds).
    pub opener: Option<String>,
    /// The key the one-signer rule compares with: the opener's until an END by another key
    /// (E40).
    pub signer: Option<String>,
    pub session_open: bool,
}

/// The model's mirror of the ONE tax server all registers talk to.
#[derive(Debug, Clone, Default)]
pub struct ServerWorld {
    pub fns: Vec<String>,
    pub regs: Vec<ServerReg>,
    /// key → the register where it holds an open shift.
    pub holders: BTreeMap<String, usize>,
}

impl ServerWorld {
    /// The server's verdict on a document of `kind` signed by `signer` on register `r`, as the
    /// simulated server's rules decide it (`scripted_dps.rs` `server_rule_reject`, same order:
    /// the offline session, the shift, the one signer, the one shift per key; the chain and the
    /// single-use codes are the clean link's and never refuse here). `None`: accepted;
    /// `Some("<code>:<text>")`: refused.
    pub fn verdict(&self, r: usize, kind: DocKind, signer: &str, offline: bool) -> Option<String> {
        let s = &self.regs[r];
        // Rule 2 — the offline session (E12 a–c).
        if s.session_open {
            if kind == DocKind::Begin {
                return Some("-5:go offline in offline mode".into());
            }
            if !offline && kind != DocKind::End {
                return Some("-16:".into());
            }
        }
        // Rule 1 — the shift (E17; E6: the BEGIN and the END need none).
        match kind {
            DocKind::ShiftOpen if s.shift_open => return Some("-2:shift is already open".into()),
            DocKind::ShiftOpen | DocKind::Begin | DocKind::End => {}
            _ if !s.shift_open => return Some("-15:".into()),
            _ => {}
        }
        // Rule 7a — one signer per shift; the close and the END are the exceptions (E9, E11b,
        // E39; E9b, E11, E40).
        if s.shift_open
            && matches!(kind, DocKind::Receipt | DocKind::Begin)
            && s.signer.as_deref().is_some_and(|k| k != signer)
        {
            return Some("-2:there can be only one signatory within a shift".into());
        }
        // Rule 7b — one open shift per key across registers.
        if kind == DocKind::ShiftOpen {
            if let Some(&other) = self.holders.get(signer) {
                if other != r {
                    return Some(format!(
                        "-2:this key opens a shift on another device fn {}",
                        self.fns[other]
                    ));
                }
            }
        }
        None
    }

    /// The server took the document (`scripted_dps.rs` `server_takes`).
    pub fn take(&mut self, r: usize, kind: DocKind, signer: &str) {
        let s = &mut self.regs[r];
        match kind {
            DocKind::ShiftOpen => {
                s.shift_open = true;
                s.opener = Some(signer.to_string());
                s.signer = Some(signer.to_string());
                self.holders.insert(signer.to_string(), r);
            }
            DocKind::Z => {
                s.shift_open = false;
                s.signer = None;
                if let Some(opener) = s.opener.take() {
                    if self.holders.get(&opener) == Some(&r) {
                        self.holders.remove(&opener);
                    }
                }
            }
            DocKind::Begin => s.session_open = true,
            DocKind::End => {
                s.session_open = false;
                // E40 — the END's signer becomes the shift's signer.
                if s.shift_open {
                    s.signer = Some(signer.to_string());
                }
            }
            DocKind::Receipt => {}
        }
    }
}

// ─── The register's own facts ───

/// What the lane keeps per register beyond the core models.
#[derive(Debug, Clone)]
pub struct RegReality {
    pub fn_id: String,
    pub primary: &'static str,
    /// The cashier who opened the register's current shift (`shifts.opened_by_cashier_id`) — what
    /// the gateway's signer check (#514) and its BEGIN key choice read while a shift is open.
    pub opener: Option<String>,
    /// Every offline document the model minted, by lnd: what the drain will present and who
    /// signed it.
    pub offline_docs: BTreeMap<i64, (DocKind, String)>,
}

impl RegReality {
    /// The cashier a step's `who` names.
    pub fn resolve(&self, who: Who) -> String {
        match who {
            Who::Opener => self
                .opener
                .clone()
                .unwrap_or_else(|| self.primary.to_string()),
            Who::Cashier(i) => CASHIERS[usize::from(i) % 4].to_string(),
        }
    }

    /// The key the drain signs the END with (see [`END_SIGNED_BY_PRIMARY`]).
    pub fn end_signer(&self) -> String {
        if END_SIGNED_BY_PRIMARY {
            self.primary.to_string()
        } else {
            self.opener
                .clone()
                .unwrap_or_else(|| self.primary.to_string())
        }
    }

    /// After an offline step: record the documents it minted. A newly minted BEGIN comes first
    /// (the write path mints it before the step's own document) and is signed, as production
    /// chooses it (`inline::begin_signer`, #514), with the open shift's opener's key — with no
    /// shift open, with the request's own key; every other new document is the step's, by `who`.
    #[allow(clippy::too_many_arguments)]
    pub fn note_offline_docs(
        &mut self,
        docs_before: &BTreeMap<i64, DocState>,
        model: &RefModel,
        had_begin: bool,
        open_before: bool,
        opener_before: Option<String>,
        kind: Option<RKind>,
        who: &str,
    ) {
        let new: Vec<i64> = model
            .docs
            .iter()
            .filter(|(lnd, st)| !docs_before.contains_key(lnd) && **st == DocState::OfflineLocalAck)
            .map(|(lnd, _)| *lnd)
            .collect();
        let mut rest = new.as_slice();
        if !had_begin && model.session_has_begin {
            if let Some((begin, tail)) = rest.split_first() {
                let signer = match (open_before, opener_before) {
                    (true, Some(opener)) => opener,
                    _ => who.to_string(),
                };
                self.offline_docs.insert(*begin, (DocKind::Begin, signer));
                rest = tail;
            }
        }
        let Some(kind) = kind else {
            assert!(
                rest.is_empty(),
                "reality lane: a non-document step minted offline documents {rest:?}"
            );
            return;
        };
        assert!(
            rest.len() <= 1,
            "reality lane: one offline step minted {rest:?} beside its BEGIN"
        );
        for lnd in rest {
            self.offline_docs
                .insert(*lnd, (DocKind::of(kind), who.to_string()));
            if kind == RKind::Open {
                self.opener = Some(who.to_string());
            }
        }
    }
}

/// Is the model's shift open the way the gateway's signer check reads it (`OPENED` /
/// `OPENED_LOCAL_PENDING_DRAIN`, `inline.rs` `open_shift_opener`)?
pub fn locally_open(model: &RefModel) -> bool {
    matches!(
        model.shift_state,
        ShiftState::Opened | ShiftState::OpenedLocalPendingDrain
    )
}

// ─── The plan of one step ───

/// What the lane predicts for one step, before it runs.
#[derive(Debug, Clone)]
pub enum Plan {
    /// Run through the full per-op stack (`s3_step`). `wire`: the document the step puts on the
    /// wire online, its signer and the server's predicted verdict.
    Core {
        op: S3Op,
        kind: Option<RKind>,
        wire: Option<(DocKind, String, Option<String>)>,
    },
    /// The gateway refuses before anything is minted; `code` must appear in its answer.
    Refused { op: Op, code: Option<&'static str> },
    /// The drain of the offline backlog `cohort` (lnd, kind, signer) and the END the drain then
    /// mints, signed by `end_signer` (when the session has none yet); `halt`: the cohort index
    /// the server refuses, and its refusal.
    Drain {
        cohort: Vec<(i64, DocKind, String)>,
        end_signer: Option<String>,
        halt: Option<(usize, String)>,
        /// The END's answer, when it is not taken ([`ROp::EndRefused`]).
        end_refused: Option<Aim>,
    },
    /// Not driven (the reason names the composite the lane does not model).
    Skip(&'static str),
}

impl Plan {
    /// A short name of what the step does, for the lane's coverage pin.
    pub fn label(&self) -> &'static str {
        match self {
            Plan::Core {
                wire: Some((_, _, Some(_))),
                ..
            } => "online document the server refuses",
            Plan::Core { wire: Some(_), .. } => "online document the server takes",
            Plan::Core {
                op: S3Op::GoOffline,
                ..
            } => "go offline",
            Plan::Core { kind: Some(_), .. } => "offline or locally decided document",
            Plan::Core { .. } => "go online, nothing to send",
            Plan::Refused {
                code: Some("SIGNER_CASHIER_MISMATCH"),
                ..
            } => "refused: not the opener",
            Plan::Refused {
                code: Some("CashierShiftOpenElsewhere"),
                ..
            } => "refused: the cashier's shift is open elsewhere",
            Plan::Refused { code: Some(_), .. } => "refused: the close rule",
            Plan::Refused { code: None, .. } => "refused: Z on a held shift",
            Plan::Drain {
                halt: None,
                end_refused: Some(_),
                ..
            } => "drain taken but for its END",
            Plan::Drain { halt: None, .. } => "drain taken whole",
            Plan::Drain {
                halt: Some((0, _)), ..
            } => "drain refused at its head",
            Plan::Drain { .. } => "drain refused part-way",
            Plan::Skip(_) => "skipped composite",
        }
    }
}

fn core_op(kind: RKind, offline: bool) -> Op {
    let ack = DpsScript::ack_path;
    match (kind, offline) {
        (RKind::Open, false) => Op::OnlineShiftOpen(ack()),
        (RKind::Open, true) => Op::OfflineShiftOpen,
        (RKind::Sell, false) => Op::OnlineSell(ack()),
        (RKind::Sell, true) => Op::OfflineSell,
        (RKind::Return, false) => Op::OnlineReturn(ack()),
        (RKind::Return, true) => Op::OfflineReturn,
        (RKind::ServiceIn, false) => Op::OnlineServiceIn(ack()),
        (RKind::ServiceIn, true) => Op::OfflineServiceIn,
        (RKind::ServiceOut, false) => Op::OnlineServiceOut(ack()),
        (RKind::ServiceOut, true) => Op::OfflineServiceOut,
        (RKind::Z, false) => Op::OnlineZReport(ack()),
        (RKind::Z, true) => Op::OfflineZReport,
        (RKind::Rounded(receipt), _) => Op::Rounded(receipt, ack()),
        (RKind::RoundedRepeat { other }, _) => Op::RoundedRepeat { other },
    }
}

/// The same online op with the refusal leaf as its script — how a server refusal reaches the
/// core model (production routes the server's `-2` / `-15` / `-16` on these documents to
/// `REJECTED` exactly as it routes the leaf, `error_routing.rs` `route_server_code`).
fn refused_op(op: Op) -> Op {
    let reject = DpsScript::send_then_reject;
    match op {
        Op::OnlineShiftOpen(_) => Op::OnlineShiftOpen(reject()),
        Op::OnlineSell(_) => Op::OnlineSell(reject()),
        Op::OnlineReturn(_) => Op::OnlineReturn(reject()),
        Op::OnlineServiceIn(_) => Op::OnlineServiceIn(reject()),
        Op::OnlineServiceOut(_) => Op::OnlineServiceOut(reject()),
        Op::OnlineZReport(_) => Op::OnlineZReport(reject()),
        Op::Rounded(receipt, _) => Op::Rounded(receipt, reject()),
        other => unreachable!("reality lane: {other:?} puts nothing on the wire"),
    }
}

/// Does the core model expect `op` to mint (the request reaches the shift-close role check / the
/// wire)? A dry run on a copy, with the slice-3 lending of the online Z's earlier-shift receipts.
fn mints(model: &RefModel, op: &Op) -> bool {
    let mut probe = model.clone();
    let _lent = slice3::lend_earlier_shift_receipts(&mut probe, op);
    matches!(probe.apply(op), ExpectedOutcome::Mutated(_))
}

/// Predict one step.
pub fn plan(
    world: &ServerWorld,
    r: usize,
    reg: &RegReality,
    model: &RefModel,
    s3: &S3Model,
    op: &ROp,
    who: &str,
) -> Plan {
    match *op {
        ROp::GoOffline { .. } => Plan::Core {
            op: S3Op::GoOffline,
            kind: None,
            wire: None,
        },
        ROp::GoOnline { .. } => plan_drain(world, r, reg, model, None),
        ROp::EndRefused { how, .. } => plan_drain(world, r, reg, model, Some(how)),
        ROp::Doc { kind, .. } => plan_doc(world, r, reg, model, s3, kind, who),
        ROp::AutoZTick { .. } => plan_auto_z(world, r, model, who),
        ROp::AdvanceClock(_) => {
            unreachable!("reality lane: the clock is moved by the driver, not planned per register")
        }
    }
}

/// PRRO_GATE-91b — the automatic Z on register `r`, signed as the shift's opener (`opener`): not
/// due — nothing; due online — the shift's Z on the wire (taken when the server's rules take a Z
/// by the opener); due offline — the shift's offline Z, minted locally by the opener (the drain
/// presents it later).
fn plan_auto_z(world: &ServerWorld, r: usize, model: &RefModel, opener: &str) -> Plan {
    let op = S3Op::Core(Op::AutoZTick);
    match model.auto_z_equivalent() {
        None => Plan::Core {
            op,
            kind: None,
            wire: None,
        },
        Some(None) => {
            Plan::Skip("an automatic Z due on a register in a mode the model does not predict")
        }
        Some(Some(z @ Op::OnlineZReport(_))) => {
            if !mints(model, &z) {
                return Plan::Core {
                    op,
                    kind: Some(RKind::Z),
                    wire: None,
                };
            }
            match world.verdict(r, DocKind::Z, opener, false) {
                None => Plan::Core {
                    op,
                    kind: Some(RKind::Z),
                    wire: Some((DocKind::Z, opener.to_string(), None)),
                },
                Some(_) => Plan::Skip("an automatic Z the tax server refuses (not modelled)"),
            }
        }
        Some(Some(_)) => Plan::Core {
            op,
            kind: Some(RKind::Z),
            wire: None,
        },
    }
}

fn plan_doc(
    world: &ServerWorld,
    r: usize,
    reg: &RegReality,
    model: &RefModel,
    s3: &S3Model,
    kind: RKind,
    who: &str,
) -> Plan {
    let offline = model.mode == NodeMode::Offline;
    let op = core_op(kind, offline);
    // The ingress refuses a wrong rounding request, and a cash return the drawer cannot pay,
    // before it looks at who asks.
    if let Some(code) = crate::model::paid_refusal(&op, model.drawer_as_read()) {
        return Plan::Refused {
            op,
            code: Some(code),
        };
    }
    match kind {
        // Answered from what is stored, whoever asks: nothing is written.
        RKind::RoundedRepeat { .. } => {
            return Plan::Core {
                op: S3Op::Core(op),
                kind: None,
                wire: None,
            }
        }
        RKind::Sell | RKind::Return | RKind::ServiceIn | RKind::ServiceOut | RKind::Rounded(_) => {
            // #514 — only the shift's opener signs its sales, returns and service cash: anybody
            // else is refused pre-acquire, online and offline, before anything is minted.
            if early_signer_refusal(reg, model, who) {
                return Plan::Refused {
                    op,
                    code: Some("SIGNER_CASHIER_MISMATCH"),
                };
            }
        }
        RKind::Z => {
            // A Z on a shift in manual reconciliation is the #459 release (needs a ruling the
            // lane never makes): refused, whoever asks.
            if model.shift_state == ShiftState::RequiresManualReconciliation {
                return Plan::Refused { op, code: None };
            }
            // The gateway's close rule (`stage_acquire` 6b″): the opener or a senior cashier. Its
            // refusal comes at acquire — after the slice-3 Z gate and, offline, after the BEGIN.
            let allowed = reg.opener.as_deref() == Some(who) || is_senior(who);
            let gated = offline
                && s3
                    .offline_z_quiescence(model)
                    .is_some_and(|(_, blocked)| blocked);
            if !allowed && !gated && mints(model, &op) {
                if offline && !model.session_has_begin {
                    return Plan::Skip(
                        "an offline Z the close rule refuses as its session's first document \
                         (the BEGIN mints, the Z is refused) — composite not modelled",
                    );
                }
                return Plan::Refused {
                    op,
                    code: Some("SHIFT_CLOSE_BY_OTHER_CASHIER"),
                };
            }
        }
        RKind::Open => {
            // Item 5b — production's offline open guard (`inline::cashier_shift_open_elsewhere`):
            // an offline register with no active shift of its own, or with one closing in the
            // drain, refuses, before anything is minted, a cashier who is the opener of a shift
            // active on another register (`model.cashier_busy_elsewhere`, set by the lane from
            // the other registers). The code reserve and the time limits are asked before it.
            if offline
                && model.cashier_busy_elsewhere
                && matches!(
                    model.shift_state,
                    ShiftState::Created
                        | ShiftState::Closed
                        | ShiftState::Error
                        | ShiftState::ClosingLocalPendingDrain
                )
                && !model.close_reserve_refuses(DocType::ShiftOpen)
                && model.time_would_refuse(DocType::ShiftOpen).is_none()
            {
                // The interpreter reports the refusal as the `FiscalError`'s Debug, which names
                // this variant (its HTTP code, CASHIER_SHIFT_OPEN_ELSEWHERE, is pinned by
                // `tests/offline_open_cashier_busy_elsewhere.rs`).
                return Plan::Refused {
                    op,
                    code: Some("CashierShiftOpenElsewhere"),
                };
            }
        }
    }
    let wire = (!offline && model.mode == NodeMode::Online && mints(model, &op)).then(|| {
        let dk = DocKind::of(kind);
        (dk, who.to_string(), world.verdict(r, dk, who, false))
    });
    let op = match &wire {
        Some((_, _, Some(_))) => refused_op(op),
        _ => op,
    };
    Plan::Core {
        op: S3Op::Core(op),
        kind: Some(kind),
        wire,
    }
}

/// #514's early check, as the model predicts it: a shift is open (`OPENED` /
/// `OPENED_LOCAL_PENDING_DRAIN`) and the request names somebody other than its opener.
pub fn early_signer_refusal(reg: &RegReality, model: &RefModel, who: &str) -> bool {
    locally_open(model) && reg.opener.as_deref() != Some(who)
}

fn plan_drain(
    world: &ServerWorld,
    r: usize,
    reg: &RegReality,
    model: &RefModel,
    how: Option<Aim>,
) -> Plan {
    let go_online = || Plan::Core {
        op: S3Op::Core(Op::GoOnline(DpsScript::ack_path())),
        kind: None,
        wire: None,
    };
    // Nothing reaches the server: the node is not offline (the core model's refusal / no-op),
    // the shift is in manual reconciliation (the drain's re-entry guard), or the session is
    // empty (it closes with no BEGIN and no END).
    if !matches!(model.mode, NodeMode::Offline | NodeMode::GoingOnline)
        || model.shift_state == ShiftState::RequiresManualReconciliation
    {
        return go_online();
    }
    let cohort: Vec<i64> = model
        .docs
        .iter()
        .filter(|(_, st)| **st == DocState::OfflineLocalAck)
        .map(|(lnd, _)| *lnd)
        .collect();
    if cohort.is_empty() {
        return go_online();
    }
    if !matches!(
        model.shift_state,
        ShiftState::Opened
            | ShiftState::OpenedLocalPendingDrain
            | ShiftState::ClosingLocalPendingDrain
    ) {
        return Plan::Skip(
            "a backlog over a shift the drain cannot finalize (the core model defers)",
        );
    }
    let cohort: Vec<(i64, DocKind, String)> = cohort
        .into_iter()
        .map(|lnd| {
            let (kind, signer) = reg.offline_docs.get(&lnd).cloned().unwrap_or_else(|| {
                panic!(
                    "reality lane: the drain cohort holds lnd {lnd} the lane never recorded \
                     (offline documents {:?})",
                    reg.offline_docs
                )
            });
            (lnd, kind, signer)
        })
        .collect();
    let mut w = world.clone();
    for (i, (_, kind, signer)) in cohort.iter().enumerate() {
        if let Some(refusal) = w.verdict(r, *kind, signer, true) {
            return Plan::Drain {
                cohort,
                end_signer: None,
                halt: Some((i, refusal)),
                end_refused: None,
            };
        }
        w.take(r, *kind, signer);
    }
    let end_signer = (!model.session_has_end).then(|| reg.end_signer());
    if let Some(signer) = &end_signer {
        assert_eq!(
            w.verdict(r, DocKind::End, signer, false),
            None,
            "reality lane: the server's rules never refuse an END"
        );
    }
    Plan::Drain {
        cohort,
        end_refused: how.filter(|_| end_signer.is_some()),
        end_signer,
        halt: None,
    }
}

// ─── Keys: recording, loaded through production's registry ───

/// A crypto provider that records which cashier's key signed which canonical XML, then signs
/// exactly as the fuzzer's deterministic provider does (so every other byte is unchanged).
struct Recorder {
    book: SignatureBook,
}

#[async_trait]
impl CryptoProvider for Recorder {
    async fn sign_cms_detached(
        &self,
        req: SignCmsRequest<'_>,
    ) -> Result<SignedCmsBytes, CryptoError> {
        let sha: [u8; 32] = Sha256::digest(req.canonical_xml).into();
        self.book
            .lock()
            .unwrap()
            .insert(sha.to_vec(), req.session.operator_id().to_string());
        DetCrypto.sign_cms_detached(req).await
    }
    async fn verify_dstu(
        &self,
        a: &[u8],
        b: &[u8],
        c: &[u8],
    ) -> Result<DstuVerifyResult, CryptoError> {
        DetCrypto.verify_dstu(a, b, c).await
    }
    async fn unwrap_envelope(
        &self,
        a: &[u8],
        b: &[u8],
        s: &SigningSession,
    ) -> Result<Vec<u8>, CryptoError> {
        DetCrypto.unwrap_envelope(a, b, s).await
    }
    async fn fetch_cert_by_ski(
        &self,
        a: &[String],
        b: &[u8; 32],
        t: std::time::Duration,
    ) -> Result<CertDer, CryptoError> {
        DetCrypto.fetch_cert_by_ski(a, b, t).await
    }
}

/// `cashier`'s recording key.
pub fn signing_ctx(book: &SignatureBook, cashier: &str) -> SigningContext {
    SigningContext {
        provider: Arc::new(Recorder { book: book.clone() }) as Arc<dyn CryptoProvider>,
        session: SigningSession::new_for_test(cashier.to_string(), [0u8; 32], vec![]),
        profile: prro_crypto::cms::profile::CmsProfile::Dstu4145WithGost34311Pb,
    }
}

/// Loads every cashier's recording key (production's registry calls it per `operators` row).
struct RecordingLoader {
    book: SignatureBook,
}

#[async_trait]
impl OperatorKeyLoader for RecordingLoader {
    async fn load(
        &self,
        operator_id: &str,
        _key_path: &Path,
        _password: &[u8],
    ) -> Result<SigningContext, KeyLoadFailure> {
        Ok(signing_ctx(&self.book, operator_id))
    }
}

/// Seed register `ctx`'s four cashiers (the primary first — the first active `operators` row is
/// the primary), their cached roles, and its offline codes.
pub async fn seed_register(ctx: &FuzzCtx, r: usize) {
    let primary = primary_of(r);
    let mut order = vec![primary];
    order.extend(CASHIERS.iter().copied().filter(|c| *c != primary));
    for cashier in order {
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
    let rows: Vec<CashierRole> = CASHIERS
        .iter()
        .map(|c| CashierRole {
            fiscal_number: ctx.fn_id().to_string(),
            cashier_id: (*c).to_string(),
            senior: is_senior(c),
            dps_status: Some(1),
            matched_by: "SKI".into(),
            refreshed_at: "2026-12-14T08:00:00Z".into(),
        })
        .collect();
    cashier_roles::replace_for_register(&ctx.pool, ctx.fn_id(), &rows)
        .await
        .expect("seed the cashier roles");
    slice3::seed_codes(ctx, REALITY_CODES).await;
}

/// The registers' keys, loaded by production's registry over the recording loader.
pub async fn load_registry(ctx: &FuzzCtx, book: &SignatureBook) -> Arc<BindingsRegistry> {
    let dps: Arc<dyn DpsChannel> = Arc::new(ScriptedDps::new(
        Arc::new(AtomicUsize::new(0)),
        Arc::new(AtomicUsize::new(0)),
    ));
    let registry = BindingsRegistry::build_from_db(
        &ctx.pool_secure,
        &ctx.pool,
        dps,
        &RecordingLoader { book: book.clone() },
    )
    .await
    .expect("the registers' keys");
    Arc::new(registry)
}

/// A started register's shift opener on both sides: the shift row names `opener`, the simulated
/// server holds the shift open by `opener`'s key (in the shared key registry).
pub async fn seed_opener(ctx: &FuzzCtx, opener: &str) {
    sqlx::query("UPDATE shifts SET opened_by_cashier_id = ? WHERE fiscal_number = ?")
        .bind(opener)
        .bind(ctx.fn_id())
        .execute(&ctx.pool)
        .await
        .expect("name the seeded shift's opener");
}

/// Switch register `ctx`'s simulated server to the realistic one: every rule, the shared key
/// registry, the primary key, the signature book — and, for a started register, its open shift.
pub fn realistic_server(
    ctx: &FuzzCtx,
    keys: &Arc<KeyShiftRegistry>,
    book: &SignatureBook,
    primary: &str,
    opener: Option<&str>,
) -> Arc<PeerLedger> {
    let peer = PeerLedger::lookup(&ctx.pool, ctx.fn_id()).expect("the register's simulated server");
    peer.set_server_rules(ServerRules::REALISTIC);
    peer.share_key_registry(Arc::clone(keys));
    peer.set_primary_signer(primary);
    peer.set_signature_book(Arc::clone(book));
    if let Some(opener) = opener {
        peer.seed_open_shift(Some(opener));
    }
    peer
}

/// A fresh signature book.
pub fn new_book() -> SignatureBook {
    Arc::new(Mutex::new(HashMap::new()))
}
