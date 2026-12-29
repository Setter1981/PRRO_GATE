//! Fuzzer slice 3 (bd `PRRO_GATE-hlk`) — the offline-session lifecycle and the shift release the
//! 2026-12-09 rehearsal and #457 / #459 made real:
//!
//! 1. **Going offline again** ([`S3Op::GoOffline`]) — production's own entry
//!    (`prro::admin::go_offline`, the machinery the automatic entry shares), so a register can
//!    live through a SECOND (and later) offline session in one shift. Each session carries its
//!    own BEGIN / END; the model derives their identity per session the way production does
//!    ([`begin_request_id`] / [`end_request_id`]) and the harness checks every BEGIN / END row
//!    production mints against it.
//! 2. **The tax service refuses an offline document outside its session** with `-5` — the
//!    simulated DPS's own rule (`common::scripted_dps`, `PeerLedger::session_reject`); never fired
//!    on a correct production, it turns a regression of #457 into a drain reject the model never
//!    predicted.
//! 3. **A restart while offline / mid-drain** — the fuzzer's `Reboot` now ends with production's
//!    boot inbox-reaper sweep (`tip_guard::start_one_fn`); the scenarios below put it in front of a
//!    drain.
//! 4. **A Z by a senior / a plain cashier after the operator's ruling** ([`S3Op::ZBy`]) — the
//!    #459 release (`services::reconciliation::shift_release`), predicted from its FULL
//!    precondition list P1–P10 ([`S3Model::predict_z_by`]) with the cashier roles held by the
//!    model.
//!
//! **Why a module of its own.** The reference model (`model.rs`) and the interpreter
//! (`interp.rs`) are CS-1 frozen (`cs1_test_provenance.rs`, `CS1_MODIFIED_FILES`), and both match
//! on `Op` exhaustively — a new `Op` variant cannot compile without editing them. So the new ops
//! form their own alphabet ([`S3Op`], whose `Core` arm carries every existing op unchanged), the
//! model logic for them lives in [`S3Model`] (which moves the frozen `RefModel`'s public fields,
//! exactly as a model arm would), and their interpreter arms live here, driving production through
//! the same tax-service stub the interpreter builds (`ScriptedDps::twin_for`).
//! (Released 2026-12-13, operator decision: `model.rs` and `interp.rs` are no longer frozen —
//! `docs/cs1r/pins/post_cs1_released.tsv` — so new ops may now go into them directly.)

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use proptest::prelude::*;
use sha2::{Digest, Sha256};

use prro::db::models::enums::{DocState, NodeMode, OfflineSessionState, Protocol, ShiftState};
use prro::db::models::ids::RequestId;
use prro::db::repositories::cashier_roles::{self, CashierRole};
use prro::db::repositories::ingress_inbox::{self as inbox, InboxRow, NewInboxEntry};
use prro::services::write_path::inline;
use prro::transports::dps::dto::{CheckAck, CheckSignBlob};
use prro::transports::dps::error::{AuthorizationKind, DpsError};

use crate::common::scripted_dps::ScriptedDps;
use crate::interp::{FuzzCtx, ObservedDoc, RealOutcome};
use crate::model::{ExpectedOutcome, ModelTipClass, RefModel};
use crate::op::{DpsScript, Op, OperatorResolutionKind, WireResponse};

/// The cashier whose cached role is SENIOR (`cashier_roles.senior = 1`).
pub const SENIOR_CASHIER: &str = "fuzz-senior-cashier";
/// The cashier whose cached role is ORDINARY (`cashier_roles.senior = 0`).
pub const PLAIN_CASHIER: &str = "fuzz-plain-cashier";
/// The id the fuzzer's tax service gives every document (mirrors `interp.rs` — the Z's own
/// replies carry it, as every scripted reply there does).
const SERVER_FISCAL_NO: &str = "DPS-FN-ONLINE-1";
/// The offline codes each slice-3 register starts with: enough for two sessions' BEGINs and
/// their documents.
pub const S3_CODES: i64 = 8;

/// The slice-3 alphabet: every existing op, plus the new ones.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum S3Op {
    /// Any op of the existing alphabet, run through the unchanged per-op oracle stack.
    Core(Op),
    /// The register goes offline (`prro::admin::go_offline`): node `ONLINE → OFFLINE` and a NEW
    /// offline session opened, in one envelope.
    GoOffline,
    /// A `Z_REPORT` by the senior (`senior = true`) or the plain cashier, on a shift in manual
    /// reconciliation — the #459 release trigger. The interpreter arm refuses up front on any
    /// other shift state (the alphabet's other Z ops own those), and the model predicts the same.
    ZBy { senior: bool, script: DpsScript },
    /// An offline SHIFT_OPEN by a named cashier of the outage lanes
    /// (`outage_days::CASHIERS`): opened, the shift is theirs and so are the requests after it;
    /// refused, the register's cashier is who they were.
    OfflineShiftOpenBy(u8),
    /// The tax service is asked whether it still holds the register (see `registration`).
    Registration(crate::registration::Step),
}

/// The register a slice-3 case starts from, and the fixed prefix (run through the FULL harness,
/// not a fixture shortcut) that brings it to the state the case explores.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scenario {
    /// An online register with an open shift (+ offline codes).
    OnlinePlain,
    /// An offline register with an open shift and session.
    OfflinePlain,
    /// One offline session drained clean, then the register goes offline again.
    SecondSession,
    /// An offline document, then a restart while offline.
    RestartOffline,
    /// Two offline documents, a drain that stops part-way (`[Ack, NotFound]`), then a restart.
    RestartMidDrain,
    /// An online-opened shift, closed offline, whose offline session's BEGIN the tax service
    /// rejected at the drain and the operator ruled `NotAcceptedOffline` on: the shift's own Z is
    /// cancelled with the documents behind the BEGIN, so the register does not return by itself —
    /// `GOING_ONLINE`, the shift in manual reconciliation, the state of the 2026-12-09 demo
    /// register. (Without the Z the ruling returns the shift; the core lanes draw that.)
    Ruled,
}

impl Scenario {
    /// Does the case start from the offline fixture?
    pub fn offline_fixture(self) -> bool {
        matches!(
            self,
            Scenario::OfflinePlain
                | Scenario::SecondSession
                | Scenario::RestartOffline
                | Scenario::RestartMidDrain
        )
    }

    /// The scenario's prefix.
    pub fn prefix(self) -> Vec<S3Op> {
        use S3Op::{Core, GoOffline};
        match self {
            Scenario::OnlinePlain | Scenario::OfflinePlain => Vec::new(),
            Scenario::SecondSession => vec![
                Core(Op::OfflineSell),
                Core(Op::GoOnline(DpsScript::ack_path())),
                GoOffline,
            ],
            Scenario::RestartOffline => vec![Core(Op::OfflineSell), Core(Op::Reboot)],
            Scenario::RestartMidDrain => vec![
                Core(Op::OfflineSell),
                Core(Op::OfflineSell),
                Core(Op::GoOnline(DpsScript::send_ack_then_last_not_found())),
                Core(Op::Reboot),
            ],
            Scenario::Ruled => vec![
                Core(Op::OnlineZReport(DpsScript::ack_path())),
                Core(Op::OnlineShiftOpen(DpsScript::ack_path())),
                Core(Op::OnlineSell(DpsScript::ack_path())),
                GoOffline,
                Core(Op::OfflineSell),
                Core(Op::OfflineZReport),
                Core(Op::GoOnline(DpsScript::send_then_reject())),
                Core(Op::OperatorComplete(
                    OperatorResolutionKind::NotAcceptedOffline,
                )),
            ],
        }
    }
}

// ─── Identity: the BEGIN / END of an offline session, derived as production derives it ───

fn first16(digest: impl AsRef<[u8]>) -> [u8; 16] {
    let mut r = [0u8; 16];
    r.copy_from_slice(&digest.as_ref()[..16]);
    r
}

/// The BEGIN's `request_id` of offline session `session_hex`: `sha256("b10-begin-<fn>-<session
/// hex>")[..16]` — the derivation of `inline.rs` `begin_idempotency_key` / `begin_request_id`,
/// mirrored (not imported, not a constant): one per SESSION, so a later session's BEGIN is never
/// the first session's.
pub fn begin_request_id(fiscal_number: &str, session_hex: &str) -> [u8; 16] {
    first16(Sha256::digest(
        format!("b10-begin-{fiscal_number}-{session_hex}").as_bytes(),
    ))
}

/// The END's `request_id`: `sha256("b10-end-<fn>-<session hex>")[..16]` (`backlog_drain.rs`
/// `session_end_idempotency_key` / `session_end_request_id`).
pub fn end_request_id(fiscal_number: &str, session_hex: &str) -> [u8; 16] {
    first16(Sha256::digest(
        format!("b10-end-{fiscal_number}-{session_hex}").as_bytes(),
    ))
}

fn hex_lower(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

// ─── The model's slice-3 half ───

/// Why the model expects a `ZBy` to be refused (production's refusal code, for the message).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ZByVerdict {
    /// The shift is not in manual reconciliation: the interpreter arm does not submit.
    NotInManualReconciliation,
    /// `SHIFT_RELEASE_NEEDS_SENIOR_CASHIER`.
    NotSenior,
    /// A release precondition fails (P2–P10); the code is production's.
    Refused(&'static str),
    /// Every precondition holds: the shift is released, then the normal Z runs.
    Released,
}

/// The facts the model keeps beyond `RefModel` for the slice-3 ops — each one moved by the model's
/// own predictions (or, for the session id and the roles, an INPUT production chose).
#[derive(Debug, Clone, Default)]
pub struct S3Model {
    /// The offline session production opened last (hex-lower id). An input, not a prediction —
    /// production mints the id at random; what the model derives from it is the BEGIN / END
    /// identity.
    pub session_hex: Option<String>,
    /// lnd → the session it was minted in, for every offline-origin document (the BEGIN included —
    /// it consumes the session's first code).
    session_of: BTreeMap<i64, String>,
    /// lnds that reached the tax service — a server fiscal number was stamped (observed at
    /// `SENT` / `KVT1` / `KVT2` / `ACK`; the number stays when a document moves on).
    sfn_lnds: BTreeSet<i64>,
    /// lnds the operator's "not accepted" ruling (`NotAccepted` online, `NotAcceptedOffline`
    /// offline) marked chain-superseded: the held document itself, and only it
    /// (`delivery_reservation.rs` `mark_ruled_out`, the sole writer of `chain_superseded_at`).
    superseded: BTreeSet<i64>,
    /// The cached cashier roles (`cashier_roles`): cashier → senior. Unknown ⇒ ordinary, as
    /// production reads it.
    pub roles: BTreeMap<String, bool>,
    /// The tax service of this lane enforces the offline-session rule (`-5`) — the slice-3 lanes
    /// ([`enable_tax_service_session_rule`]).
    pub session_rule: bool,
    /// In the slice-3 lanes a crash inside the wire call is a PROCESS crash: nothing reaches the
    /// gateway until the restart (see `s3_step`). Since #471 the write path runs detached from
    /// the request, so a send cut off with the service still running is no longer reachable —
    /// a client leaving mid-send no longer cancels it.
    pub wire_crash_is_process_death: bool,
    /// lnds of the register's BEGIN / END documents — the identity oracle reads every one a step
    /// mints and checks it against the model's per-session derivation, then records it here, so
    /// the model can tell a session boundary from a receipt (the frozen model keeps no doc type).
    boundary_lnds: BTreeSet<i64>,
    known: BTreeSet<i64>,
    z_seq: u64,
    /// What the tax service's answers about the registration leave of the register.
    pub books: crate::registration::Books,
}

/// Switch the register's tax service to the real offline-session rule (`-5` for an offline
/// document outside a session it opened). Needs the interpreter's peer (built with the ctx).
pub fn enable_tax_service_session_rule(ctx: &FuzzCtx, s3: &mut S3Model) {
    crate::common::scripted_dps::PeerLedger::lookup(&ctx.pool, ctx.fn_id())
        .expect("the register's tax-service peer")
        .enable_session_rejects();
    s3.session_rule = true;
    // The slice-3 lanes also read a crash inside the wire call as a process crash (#471).
    s3.wire_crash_is_process_death = true;
}

/// Since #471 (finding S3-F2) the write path's BEGIN step refuses an offline register's first
/// document `OFFLINE_SESSION_BEGIN_PENDING` BEFORE minting the session's BEGIN while the S7-2
/// fence is up (`inline.rs` `ensure_offline_session_begin`: the pre-mint probe reads the fence in
/// the same transaction as the BEGIN's state and the code pool). The frozen model's offline arms
/// predate it; this is its mirror for the alphabet's offline-document ops: the node OFFLINE, the
/// session OPEN without its BEGIN, the fence up (`model.fence_active`, synced through
/// production's `ACTIVE_FENCE_STATE_PREDICATE`) → refused, nothing minted. With going offline
/// refused under the fence the state is not expected to arise in a sequential run; the arm
/// is there so that if it does, the prediction is production's, not the old one.
pub fn offline_begin_refused_under_fence(model: &RefModel, op: &Op) -> bool {
    matches!(
        op,
        Op::OfflineSell
            | Op::OfflineReturn
            | Op::OfflineServiceIn
            | Op::OfflineServiceOut
            | Op::OfflineShiftOpen
            | Op::OfflineZReport
            | Op::OfflineEpz
    ) && model.mode == NodeMode::Offline
        && model.session == Some(OfflineSessionState::Open)
        && !model.session_has_begin
        && model.fence_active
}

/// With the offline-session rule on, the interpreter's composition crashes (`Crash(Sign)`,
/// `Crash(OfflineAck)`) on an offline register whose session has no BEGIN yet would stage an
/// offline document past the write path's BEGIN hoist (they drive `stage_acquire` / `stage_sign`
/// directly) — a ledger production cannot make, which the tax service refuses `-5` exactly as it
/// would refuse the #457 regression. Such a step is not driven in the slice-3 lanes.
pub fn skips_unreachable_crash(s3: &S3Model, model: &RefModel, op: &Op) -> bool {
    s3.session_rule
        && matches!(
            op,
            Op::Crash(crate::op::Stage::Sign | crate::op::Stage::OfflineAck)
        )
        && matches!(model.mode, NodeMode::Offline | NodeMode::GoingOffline)
        && !model.session_has_begin
}

/// The first lnd of the register's CURRENT shift, as the model reads `shift_id = current shift`:
/// the current shift began at the latest SHIFT_OPEN (the frozen model reads it the same way,
/// `escalate_orphaned_pending_drain_shift`); with none, the fixture's seeded shift is current and
/// every document is its own.
fn current_shift_from(model: &RefModel) -> i64 {
    model
        .shift_open_lnds
        .iter()
        .next_back()
        .copied()
        .unwrap_or(i64::MIN)
}

/// Fuzzer find 2026-12-13 (seed `cc e90495b2…` in `invariant_fuzzer.multi.regressions`;
/// adjudicated: production right) — the ONLINE Z's quiescence is the CURRENT shift's.
///
/// Production's Z gate (`inline::run_z_dispatch` → `z_builder::z_gate` →
/// `fiscal_documents::list_shift_pending_receipts_for_z_quiescence`) reads the receipts of the
/// node's `current_shift_id` only. The frozen online-Z arm (`RefModel::has_z_quiescence_blocker`)
/// reads every receipt of the register, so an unconfirmed sale of an EARLIER shift refused a Z
/// that production issues — and rightly: a Z reports its own shift, and the earlier sale is that
/// shift's (`[OnlineSell([Ack, NotFound]), SellWithClosedShift, OnlineShiftOpen, OnlineZReport]`:
/// the sale rests SENT in the force-closed shift, the new shift's Z carries no sale).
///
/// The frozen check's one exclusion set is `shift_lifecycle_lnds`, so for the Z's step the
/// receipts of earlier shifts are lent to it — exactly the documents before
/// [`current_shift_from`], the scope [`S3Model::z_quiescence_pending`] reads — and
/// [`give_back_earlier_shift_receipts`] takes back what was lent. Returns the lent lnds.
pub fn lend_earlier_shift_receipts(model: &mut RefModel, op: &Op) -> Vec<i64> {
    if !matches!(op, Op::OnlineZReport(_)) {
        return Vec::new();
    }
    let lent: Vec<i64> = model
        .docs
        .range(..current_shift_from(model))
        .map(|(lnd, _)| *lnd)
        .filter(|lnd| !model.shift_lifecycle_lnds.contains(lnd))
        .collect();
    model.shift_lifecycle_lnds.extend(lent.iter().copied());
    lent
}

/// Undo [`lend_earlier_shift_receipts`] after the step.
pub fn give_back_earlier_shift_receipts(model: &mut RefModel, lent: &[i64]) {
    for lnd in lent {
        model.shift_lifecycle_lnds.remove(lnd);
    }
}

impl S3Model {
    /// The model's slice-3 half for a register whose active offline session is `session_hex`
    /// (an offline fixture seeds one), with no cached cashier roles.
    pub fn for_session(session_hex: Option<String>) -> Self {
        Self {
            session_hex,
            ..Self::default()
        }
    }

    /// Fold the model's documents after a step: new documents join the active session (if
    /// offline-origin) and every document seen at a submitted state has a server number.
    pub fn observe(&mut self, model: &RefModel) {
        for (lnd, st) in &model.docs {
            if matches!(
                st,
                DocState::Sent | DocState::Kvt1 | DocState::Kvt2 | DocState::Ack
            ) {
                self.sfn_lnds.insert(*lnd);
            }
            if self.known.insert(*lnd) && model.offline_origin_lnds.contains(lnd) {
                if let Some(h) = &self.session_hex {
                    self.session_of.insert(*lnd, h.clone());
                }
            }
        }
    }

    /// The "not accepted" ruling just released the held document `lnd` to manual reconciliation: it
    /// is the one document production stamps `chain_superseded_at` on.
    pub fn record_ruling(&mut self, lnd: i64) {
        self.superseded.insert(lnd);
    }

    /// Record the BEGIN / END rows (already checked by the identity oracle).
    pub fn note_boundaries(&mut self, rows: &BoundaryRows) {
        self.boundary_lnds
            .extend(rows.iter().map(|(_, _, lnd)| *lnd));
    }

    /// Production's Z-quiescence set over the CURRENT shift
    /// (`fiscal_documents::list_shift_pending_receipts_for_z_quiescence`), in lnd order, every
    /// clause mirrored:
    /// - the shift: `shift_id` = the node's current shift — the model's documents from the latest
    ///   SHIFT_OPEN on (all of them while the fixture's seeded shift is current);
    /// - the doc type: SELL / RETURN / SERVICE_IN / SERVICE_OUT / CASH_ADVANCE_EPZ — every
    ///   document of the alphabet that is neither a shift-lifecycle document nor a session
    ///   boundary;
    /// - the state: PREPARED / SIGNED / ENCRYPTED / SENDING / SENT / KVT1 / KVT2 /
    ///   ERROR_RETRYABLE, OR manual reconciliation of a document that got a server number, online or
    ///   offline, and that nobody ruled out (`UNDECIDED_WITH_NUMBER_SQL`).
    ///
    /// No production constant carries the set (it is a SQL literal); this is the model's own fork
    /// of it, like `MODEL_OFFLINE_ISSUED_STATES`.
    pub fn z_quiescence_pending(&self, model: &RefModel) -> Vec<(i64, DocState)> {
        model
            .docs
            .range(current_shift_from(model)..)
            .filter(|(lnd, _)| {
                !model.shift_lifecycle_lnds.contains(lnd) && !self.boundary_lnds.contains(lnd)
            })
            .filter(|(lnd, st)| {
                matches!(
                    st,
                    DocState::Prepared
                        | DocState::Signed
                        | DocState::Encrypted
                        | DocState::Sending
                        | DocState::Sent
                        | DocState::Kvt1
                        | DocState::Kvt2
                        | DocState::ErrorRetryable
                ) || (**st == DocState::RequiresManualReconciliation
                    && !model.ruled_out_lnds.contains(lnd)
                    && self.sfn_lnds.contains(lnd))
            })
            .map(|(lnd, st)| (*lnd, *st))
            .collect()
    }

    /// An offline `Z_REPORT` at production's Z gate (`inline::run_z_dispatch` →
    /// `z_builder::z_gate`), which runs BEFORE the BEGIN hoist and every acquire
    /// guard: `None` when the Z never reaches the gate (the interpreter's offline-Z arm needs the
    /// node OFFLINE; the Z surface flag; a shift in manual reconciliation takes the senior
    /// pre-step; a CLOSED shift has no current shift — `ShiftNotOpen` first). Otherwise
    /// `Some((finalized, blocked))`: the leading contiguous KVT2 run the gate finalizes to ACK
    /// first (pass 1), and whether anything still pending after it (pass 2) holds the Z
    /// ([`Self::z_goes_over`]) — then it is refused `Z_QUIESCENCE_PENDING`, minting nothing.
    pub fn offline_z_quiescence(&self, model: &RefModel) -> Option<(Vec<i64>, bool)> {
        if !prro::runtime::ingress::z_builder::FULL_Z_SURFACE_READY
            || model.mode != NodeMode::Offline
            || matches!(
                model.shift_state,
                ShiftState::RequiresManualReconciliation | ShiftState::Closed
            )
        {
            return None;
        }
        let pending = self.z_quiescence_pending(model);
        let finalized: Vec<i64> = pending
            .iter()
            .take_while(|(_, st)| *st == DocState::Kvt2)
            .map(|(lnd, _)| *lnd)
            .collect();
        let rest = &pending[finalized.len()..];
        let blocked = !rest.is_empty() && !self.z_goes_over(model, rest);
        Some((finalized, blocked))
    }

    /// Production's `z_builder::z_gate` over what is still pending after its strict pass (bd
    /// `PRRO_GATE-tqmr`), every clause mirrored: the node OFFLINE, or ONLINE with the shift over
    /// 24 h (`Budgets::shift_over_24h`, whatever the lifted limits — `None`: a shift without a
    /// SHIFT_OPEN has no age); and EVERY document pending of the kind
    /// `fiscal_documents::awaits_only_confirmation` names — born online, numbered by the tax
    /// service, `SENT` / `KVT1` / `KVT2`. The gate's other kind, the resting hold an OFFLINE register
    /// sells over, has no clause: no lane of this model leaves a hold on an OFFLINE register
    /// (`RefModel`'s fence); the link lane reaches it (`lane::REACH`, "a Z over a held receipt").
    fn z_goes_over(&self, model: &RefModel, rest: &[(i64, DocState)]) -> bool {
        (model.mode == NodeMode::Offline
            || model.mode == NodeMode::Online
                && model
                    .time
                    .shift_seconds()
                    .is_some_and(|s| s >= crate::time_model::SHIFT_LIMIT_SECONDS))
            && rest.iter().all(|(lnd, st)| {
                matches!(st, DocState::Sent | DocState::Kvt1 | DocState::Kvt2)
                    && !model.offline_origin_lnds.contains(lnd)
                    && self.sfn_lnds.contains(lnd)
            })
    }

    /// The local numbers of the documents an offline Z asked for NOW is let through over — what its
    /// `Z_OVER_UNCONFIRMED_DOCUMENT` row names. Empty: nothing pending after the strict pass, or the
    /// Z waits, or never reaches the gate.
    pub fn offline_z_goes_over(&self, model: &RefModel) -> Vec<i64> {
        match self.offline_z_quiescence(model) {
            Some((finalized, false)) => self.z_quiescence_pending(model)[finalized.len()..]
                .iter()
                .map(|(lnd, _)| *lnd)
                .collect(),
            _ => Vec::new(),
        }
    }

    /// The same of an ONLINE Z asked for NOW (whether it passes the gate at all is the reference
    /// model's: `RefModel::has_z_quiescence_blocker`).
    pub fn online_z_goes_over(&self, model: &RefModel) -> Vec<i64> {
        let reaches = prro::runtime::ingress::z_builder::FULL_Z_SURFACE_READY
            && model.mode == NodeMode::Online
            && model.shift_state == ShiftState::Opened;
        let rest: Vec<(i64, DocState)> = self
            .z_quiescence_pending(model)
            .into_iter()
            .skip_while(|(_, st)| *st == DocState::Kvt2)
            .collect();
        if reaches && self.z_goes_over(model, &rest) {
            rest.into_iter().map(|(lnd, _)| lnd).collect()
        } else {
            Vec::new()
        }
    }

    /// `GoOffline` — `admin::go_offline_inner`'s FULL predicate: the surface gate (the production
    /// constant), a non-empty reason (the fuzzer always gives one), the node `ONLINE` (the pre-read
    /// AND the `set_mode_offline_tx` CAS), and no other active offline session — the partial unique
    /// index `ux_offline_active` (`OPENING` / `OPEN` / `DRAINING`) refuses the insert otherwise —
    /// and, since #471 (finding S3-F2), no delivery in flight: the envelope refuses
    /// `DeliveryInFlight` on the S7-2 fence. `model.fence_active` is that fence, re-synced from
    /// reality after every step through production's own `ACTIVE_FENCE_STATE_PREDICATE`.
    pub fn predict_go_offline(model: &RefModel) -> bool {
        prro::services::offline_sync::offline_surface::FULL_OFFLINE_SURFACE_READY
            && model.mode == NodeMode::Online
            && !model.fence_active
            && !matches!(
                model.session,
                Some(
                    OfflineSessionState::Opening
                        | OfflineSessionState::Open
                        | OfflineSessionState::Draining
                )
            )
    }

    /// Apply an accepted `GoOffline`: node `OFFLINE`, a fresh `OPEN` session with no BEGIN / END
    /// yet — the next offline document must mint this session's own BEGIN.
    pub fn apply_go_offline(&mut self, model: &mut RefModel, session_hex: String) {
        model.mode = NodeMode::Offline;
        model.session = Some(OfflineSessionState::Open);
        model.session_has_begin = false;
        model.session_has_end = false;
        model.end_refused = false;
        model.session_from_lnd = None;
        self.session_hex = Some(session_hex);
    }

    /// A document neither counts nor blocks (`shift_release.rs` `dead_sql`): never owed —
    /// cancelled, aborted, rejected before it got a server number (`fiscal_documents`
    /// `NEVER_OWED_SQL`) — or ruled out by a person, online or offline: in manual reconciliation
    /// with the ruling's mark (`RULED_OUT_SQL`). (`REJECTED` never carries a server number: a
    /// post-SEND refusal goes to manual reconciliation, never `REJECTED` — the A.3 pin.)
    fn dead(&self, lnd: i64, st: DocState) -> bool {
        matches!(
            st,
            DocState::Cancelled | DocState::Aborted | DocState::Rejected
        ) || (st == DocState::RequiresManualReconciliation && self.superseded.contains(&lnd))
    }

    /// Does the release's own `lastChk` settle a lost code-request answer as processed
    /// (`offline_code_replenish::settle_with_latest_check`): nothing accepted since the loss, the
    /// seed still the one the request was built on, the peer's latest check the request. An
    /// undelivered backlog or a fence, which also stop the settling, are refused before it
    /// (P3, P6). The model's seed moves where the Z's own arm settles it
    /// (`RefModel::settle_before_online_document`): the end state is the same.
    fn settles_a_lost_request(&self, model: &RefModel) -> bool {
        let accepted = model.docs.iter().rev().find(|(_, s)| {
            matches!(
                s,
                DocState::Sent | DocState::Kvt1 | DocState::Kvt2 | DocState::Ack
            )
        });
        model.pending_t112.is_some_and(|pending| {
            accepted.map(|(lnd, _)| *lnd) <= pending.accepted_lnd
                && model.seed == pending.built_on
                && pending.peer_latest_is_request
        })
    }

    /// `ZBy` — the write path's pre-step (`inline.rs` `release_for_senior_z`) and the release's
    /// preconditions (`shift_release.rs` `check` + P9), in production's order.
    pub fn predict_z_by(&self, model: &RefModel, cashier: &str) -> ZByVerdict {
        // The pre-step runs only on a shift in manual reconciliation (and the arm submits nothing
        // otherwise).
        if model.shift_state != ShiftState::RequiresManualReconciliation {
            return ZByVerdict::NotInManualReconciliation;
        }
        // The cached role; an unknown cashier is an ordinary one.
        if !self.roles.get(cashier).copied().unwrap_or(false) {
            return ZByVerdict::NotSenior;
        }
        // P1 — node_state and the current shift row in manual reconciliation: the model's shift
        // state is both (they move together in every model arm).
        // P2 — the node GOING_ONLINE / ONLINE.
        if !matches!(model.mode, NodeMode::GoingOnline | NodeMode::Online) {
            return ZByVerdict::Refused("SHIFT_RELEASE_NODE_MODE");
        }
        // P3 — no active and no pending-apply delivery reservation: the fence (in flight) or the
        // completable hold.
        if model.fence_active || model.held_reservation.is_some() {
            return ZByVerdict::Refused("SHIFT_RELEASE_DELIVERY_PENDING");
        }
        // The current shift's documents: from its SHIFT_OPEN on (a shift's documents are minted
        // after its opening document; the fixture's seeded shift has none, which P4 refuses).
        let Some(&open_lnd) = model.shift_open_lnds.iter().next_back() else {
            return ZByVerdict::Refused("SHIFT_RELEASE_SHIFT_OPEN_NOT_ACCEPTED");
        };
        // P4 — the shift's SHIFT_OPEN accepted (`shift_release.rs` `accepted_sql`): ACK (it carries
        // its server number), or issued online with that number and waiting for its confirmation.
        let accepted = |lnd: i64, st: DocState| {
            st == DocState::Ack
                || (matches!(st, DocState::Sent | DocState::Kvt1 | DocState::Kvt2)
                    && !model.offline_origin_lnds.contains(&lnd)
                    && self.sfn_lnds.contains(&lnd))
        };
        if !(model.docs.get(&open_lnd)).is_some_and(|st| accepted(open_lnd, *st)) {
            return ZByVerdict::Refused("SHIFT_RELEASE_SHIFT_OPEN_NOT_ACCEPTED");
        }
        let shift_docs: Vec<(i64, DocState)> = model
            .docs
            .range(open_lnd..)
            .map(|(l, s)| (*l, *s))
            .collect();
        // P5 — no closing document of the shift other than a dead one.
        for (lnd, st) in &shift_docs {
            let closing =
                model.shift_lifecycle_lnds.contains(lnd) && !model.shift_open_lnds.contains(lnd);
            if closing && !self.dead(*lnd, *st) {
                return ZByVerdict::Refused("SHIFT_RELEASE_CLOSE_DOCUMENT_PRESENT");
            }
        }
        // P6 — every document of the shift accepted or dead.
        for (lnd, st) in &shift_docs {
            if !accepted(*lnd, *st) && !self.dead(*lnd, *st) {
                return ZByVerdict::Refused("SHIFT_RELEASE_DOCUMENT_NOT_RULED_OUT");
            }
        }
        // P7 — an OFFLINE ruling happened in this shift: only it follows an escalation of the
        // shift (an online ruling never does). P11 — and no detached shift stands beside it: with
        // one the offline ruling itself is refused, so P7 is the clause that answers there.
        if !model.detached.is_empty()
            || !shift_docs.iter().any(|(lnd, _)| {
                self.superseded.contains(lnd) && model.offline_origin_lnds.contains(lnd)
            })
        {
            return ZByVerdict::Refused("SHIFT_RELEASE_NO_RULING");
        }
        // P8 — the seed is the active chain tip. Not re-derived: the harness's phase-C tip check
        // and `invariant_scan`'s seed check hold the model's seed to the ledger's projection on
        // every step, so a P8 refusal here would already have failed there.
        //
        // P9 — the tax service's latest check is our tip: a submitted document exists
        // (`last_submitted_server_fiscal_no`), and `boot_phase::tip_consistency` on the `lastChk`
        // answer (read by `tax_answer`, content first, number second) says Consistent:
        //   - a DOCUMENT as the latest check whose content does not open matches by id — and the
        //     fuzzer's tax service gives every document the same id, so any document matches;
        //   - a code request (T=112, an id we never learn) is Consistent only when its signed
        //     content IS our delivered chain tip — the request's hash is the seed it installed,
        //     so: when the peer's tip (the request) is our seed. A request whose answer was lost is
        //     settled with this very answer first, as the start's tip guard does, and then it is
        //     our tip too;
        //   - no check at all settles nothing: "cannot be asked now", not a divergence.
        let submitted = model.docs.values().any(|s| {
            matches!(
                s,
                DocState::Sent | DocState::Kvt1 | DocState::Kvt2 | DocState::Ack
            )
        });
        if !submitted {
            return ZByVerdict::Refused("SHIFT_RELEASE_NO_SUBMITTED_TIP");
        }
        let latest = crate::model::model_tip_class(model.peer_tip);
        if !model.peer_unknown && matches!(latest, ModelTipClass::Genesis) {
            return ZByVerdict::Refused("SHIFT_RELEASE_TAX_SERVICE_UNAVAILABLE");
        }
        let consistent = !model.peer_unknown
            && match latest {
                ModelTipClass::Doc(_) => true,
                ModelTipClass::NonDoc => {
                    model.peer_tip == model.seed || self.settles_a_lost_request(model)
                }
                ModelTipClass::Genesis => false,
            };
        if !consistent {
            return ZByVerdict::Refused("SHIFT_RELEASE_TIP_DIVERGED");
        }
        // P10 — the open offline session: none of its documents reached the tax service, none is
        // still to be delivered.
        let session_active = matches!(
            model.session,
            Some(
                OfflineSessionState::Opening
                    | OfflineSessionState::Open
                    | OfflineSessionState::Draining
            )
        );
        if let (true, Some(hex)) = (session_active, &self.session_hex) {
            for (lnd, _) in self.session_of.iter().filter(|(_, h)| *h == hex) {
                if self.sfn_lnds.contains(lnd) {
                    return ZByVerdict::Refused("SHIFT_RELEASE_SESSION_REACHED_TAX_SERVICE");
                }
                let st = model.docs.get(lnd).copied().unwrap_or(DocState::Prepared);
                if !self.dead(*lnd, st) {
                    return ZByVerdict::Refused("SHIFT_RELEASE_SESSION_UNDELIVERED");
                }
            }
        }
        ZByVerdict::Released
    }

    /// Predict a `ZBy`: the release's own effects (shift `OPENED`, node `ONLINE`, the session
    /// aborted), then the normal Z as the model's online Z arm predicts it.
    pub fn apply_z_by(
        &mut self,
        model: &mut RefModel,
        senior: bool,
        script: &DpsScript,
    ) -> (ZByVerdict, ExpectedOutcome) {
        let cashier = if senior {
            SENIOR_CASHIER
        } else {
            PLAIN_CASHIER
        };
        let verdict = self.predict_z_by(model, cashier);
        if verdict != ZByVerdict::Released {
            return (verdict, ExpectedOutcome::NoMutation);
        }
        model.shift_state = ShiftState::Opened;
        model.mode = NodeMode::Online;
        model.session = None;
        let expected = model.apply(&Op::OnlineZReport(script.clone()));
        (verdict, expected)
    }
}

// ─── The interpreter's slice-3 arms ───

/// Seed the cashier roles the model holds (`cashier_roles`, the cache the tax service's answer
/// fills) and return them.
pub async fn seed_roles(ctx: &FuzzCtx) -> BTreeMap<String, bool> {
    let roles = [(SENIOR_CASHIER, true), (PLAIN_CASHIER, false)];
    let rows: Vec<CashierRole> = roles
        .iter()
        .map(|(id, senior)| CashierRole {
            fiscal_number: ctx.fn_id().to_string(),
            cashier_id: (*id).to_string(),
            senior: *senior,
            dps_status: Some(1),
            matched_by: "SKI".into(),
            refreshed_at: "2026-12-09T20:00:00Z".into(),
        })
        .collect();
    cashier_roles::replace_for_register(&ctx.pool, ctx.fn_id(), &rows)
        .await
        .expect("seed the cashier roles");
    roles
        .iter()
        .map(|(id, senior)| ((*id).to_string(), *senior))
        .collect()
}

/// Seed `n` offline codes through the operator's command (`admin::seed_dps_offline_codes`).
pub async fn seed_codes(ctx: &FuzzCtx, n: i64) {
    let codes: Vec<String> = (0..n).map(|i| format!("S3-{}-{i}", ctx.fn_id())).collect();
    prro::admin::seed_dps_offline_codes(&ctx.pool, ctx.fn_id(), &codes)
        .await
        .expect("seed offline codes");
}

/// The register's active offline session id (hex-lower), if any.
pub async fn active_session_hex(ctx: &FuzzCtx) -> Option<String> {
    ctx.active_offline_session()
        .await
        .map(|id| hex_lower(id.as_bytes()))
}

/// The drawer of a shift held in manual reconciliation, carried by the model across a fault
/// re-sync (fuzzer find 2026-12-13, seed `cc 2f4a28da…0566`, adjudicated MODEL gap).
///
/// The frozen fault re-sync (`RefModel::adopt_fault_deferred`) scopes the model's cash legs by
/// `cash_on_hand_for_fn`'s open-shift predicate and then solves the opening anchor from that
/// read. The predicate excludes `REQUIRES_MANUAL_RECONCILIATION` — production reads no drawer
/// on a held shift (the X report is refused, nothing issues) — so on a held shift the re-sync
/// drops every leg and anchors the drawer at 0: a READ GATE taken for the shift's content. That
/// was a no-op while a held shift could never open again. #459 made it re-openable: the
/// senior's Z releases the SAME shift (`RMR → OPENED`, same `shift_id`) and its close derives
/// the drawer as production always does — the shift's own opening anchor
/// (`shifts.cash_balance_kop`) plus the counted cash of the documents bound to it
/// (`shift::transition::apply_shift_transition` → `cash_ledger::aggregate_shift_cash_tx`),
/// persisted as the next shift's carry. A model that lost the legs in a restart carried 0 where
/// production carries the ruled shift's accepted sales.
///
/// Neither half can move inside a fault window on a held shift: `cash_balance_kop` is written
/// only when a shift row is created and at its CLOSED edge, and nothing is issued into a held
/// shift (asserted: the shift's document count). So the model keeps its OWN anchor and legs for
/// it; the states that decide which legs count are still adopted from the ledger, and the drawer
/// is still derived per read — the model mirrors production's derivation, not its number.
///
/// The shift's Z payment forms go the same way (CI find on #541, `harness_slice3` seed
/// `cc 00f44a40…a216`, adjudicated MODEL gap). The re-sync scopes `forms_by_lnd` by the same
/// open-shift read as the legs, so on a held shift it dropped them too, and only the legs came
/// back: after the release, every Z the shift then built (the senior's, and after a refused one
/// the next) was predicted empty, while production builds a Z from the shift's issued receipts
/// whatever state the shift passed through (`convert::aggregate_z_payload_for_shift` →
/// `fiscal_documents::list_shift_issued_receipts`, by `shift_id`). The forms are the model's own
/// record of the same receipts as the legs, made at the same mints, so they are kept with them.
pub struct HeldShiftDrawer {
    shift_id: Vec<u8>,
    shift_docs: i64,
    opening_cash_kop: i64,
    cash_by_lnd: BTreeMap<i64, i64>,
    forms_by_lnd: BTreeMap<i64, Vec<crate::model::ZForm>>,
}

impl HeldShiftDrawer {
    /// Before a step: the model's drawer, when the register's shift is held in manual
    /// reconciliation.
    pub async fn before(ctx: &FuzzCtx, model: &RefModel) -> Option<Self> {
        if model.shift_state != ShiftState::RequiresManualReconciliation {
            return None;
        }
        let shift_id = current_shift_id(ctx).await?;
        Some(Self {
            shift_docs: shift_doc_count(ctx, &shift_id).await,
            shift_id,
            opening_cash_kop: model.opening_cash_kop,
            cash_by_lnd: model.cash_by_lnd.clone(),
            forms_by_lnd: model.forms_by_lnd.clone(),
        })
    }

    /// After a fault re-sync: the SAME shift still held → the model's own drawer and the shift's
    /// Z payment forms back.
    pub async fn keep(held: Option<Self>, ctx: &FuzzCtx, model: &mut RefModel) {
        let Some(held) = held else {
            return;
        };
        if model.shift_state != ShiftState::RequiresManualReconciliation
            || current_shift_id(ctx).await.as_deref() != Some(held.shift_id.as_slice())
        {
            return;
        }
        assert_eq!(
            shift_doc_count(ctx, &held.shift_id).await,
            held.shift_docs,
            "slice 3: a fault window bound a document to a shift held in manual reconciliation — \
             the model's kept drawer has no leg for it (extend `HeldShiftDrawer`)"
        );
        model.opening_cash_kop = held.opening_cash_kop;
        model.cash_by_lnd = held.cash_by_lnd;
        model.forms_by_lnd = held.forms_by_lnd;
    }
}

/// The register's `node_state.current_shift_id` (raw bytes), if any.
async fn current_shift_id(ctx: &FuzzCtx) -> Option<Vec<u8>> {
    sqlx::query_scalar::<_, Option<Vec<u8>>>(
        "SELECT current_shift_id FROM node_state WHERE fiscal_number = ?",
    )
    .bind(ctx.fn_id())
    .fetch_optional(&ctx.pool)
    .await
    .expect("read node_state.current_shift_id")
    .flatten()
}

/// How many documents of the register are bound to `shift_id`.
async fn shift_doc_count(ctx: &FuzzCtx, shift_id: &[u8]) -> i64 {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM fiscal_documents WHERE fiscal_number = ? AND shift_id = ?",
    )
    .bind(ctx.fn_id())
    .bind(shift_id)
    .fetch_one(&ctx.pool)
    .await
    .expect("count the held shift's documents")
}

/// `GoOffline` — production's entry (the operator's door, `go_offline_by` with no actor — the
/// library door's machinery and audit row), its session stamped from the case's clock.
/// `Ok(session hex)` when it went offline.
pub async fn go_offline(ctx: &FuzzCtx) -> Result<String, String> {
    prro::admin::go_offline_by(
        &ctx.pool,
        ctx.fn_id(),
        "fuzz: the tax service is unreachable",
        None,
        ctx.clock(),
        0,
        None,
    )
    .await
    .map(|o| o.offline_session_id)
    .map_err(|e| format!("{e:?}"))
}

/// The reply the fuzzer's tax service gives for one scripted leaf of a Z (the interpreter's
/// `wire_to_result` for the leaves a Z draws here).
fn z_reply(wr: WireResponse) -> Result<CheckAck, DpsError> {
    let ack = |data_sign: Vec<u8>| CheckAck {
        id: SERVER_FISCAL_NO.to_string(),
        id_sign: Vec::new(),
        data_sign,
    };
    match wr {
        WireResponse::Ack => Ok(ack(vec![0xDE; 64])),
        WireResponse::NotFound => Ok(ack(Vec::new())),
        WireResponse::Reject => Err(DpsError::Authorization {
            code: -1,
            kind: AuthorizationKind::DocumentReject,
            message: "fuzz: document reject".to_string(),
        }),
        other => unreachable!("a slice-3 Z draws only Ack / NotFound / Reject, got {other:?}"),
    }
}

/// `ZBy` — a `Z_REPORT` by `cashier` through the REAL write path (`inline::run`), on the
/// register's own tax service (`ScriptedDps::twin_for`: the interpreter's counters and peer).
///
/// The release asks the tax service ONE `lastChk` (P9) before the Z touches the wire; it is
/// answered with the peer's latest check — what `answer_last_chk_from_peer` answers at a start —
/// and so is the question that settles a lost code-request answer, should the register be marked;
/// the Z's own `lastChk`s after its send are scripted.
pub async fn z_by(
    ctx: &mut FuzzCtx,
    s3: &mut S3Model,
    senior: bool,
    script: &DpsScript,
) -> RealOutcome {
    let clock = ctx.clock_handle();
    let limits = ctx.limits();
    let gate = prro::services::time_budget::TimeBudgetGate::new(clock.as_ref(), limits.toggles)
        .with_lifted_limits(limits.lifted);
    z_by_with_gate(ctx, s3, senior, script, gate).await
}

/// [`z_by`] through a write path judged by `budget_gate` (its clock is the one the release stamps
/// the aborted session's `aborted_at` from).
pub async fn z_by_with_gate(
    ctx: &mut FuzzCtx,
    s3: &mut S3Model,
    senior: bool,
    script: &DpsScript,
    budget_gate: prro::services::time_budget::TimeBudgetGate<'_>,
) -> RealOutcome {
    if ctx.read_shift_state().await != ShiftState::RequiresManualReconciliation {
        return RealOutcome::Refused(
            "ZBy: the shift is not in manual reconciliation (the other Z ops own it)".into(),
        );
    }
    let cashier = if senior {
        SENIOR_CASHIER
    } else {
        PLAIN_CASHIER
    };
    let (dps, _peer) = ScriptedDps::twin_for(&ctx.pool, ctx.fn_id())
        .expect("ZBy: the register's tax service (the interpreter built none yet)");
    dps.answer_last_chk_before_send_from_peer();
    for (i, wr) in script.0.iter().copied().enumerate() {
        if i == 0 {
            dps.push_send(z_reply(wr));
        } else {
            dps.push_last(z_reply(wr));
        }
    }
    s3.z_seq += 1;
    let idem = format!("idem-s3-z-{}", s3.z_seq);
    let payload = "{}";
    let request_id: [u8; 16] = *RequestId::new().as_bytes();
    let payload_sha256_canonical: [u8; 32] = Sha256::digest(payload.as_bytes()).into();
    // PRRO_GATE-91b — the row's time is the case's clock's now, like every other row's.
    let now = ctx.now_ts();
    inbox::insert(
        &ctx.pool,
        &NewInboxEntry {
            request_id,
            fiscal_number: ctx.fn_id().into(),
            protocol: Protocol::Rest,
            operation_type: "Z_REPORT".into(),
            idempotency_key: idem.clone(),
            payload_json: payload.into(),
            payload_sha256_canonical,
            correlation_id: None,
            signed_by_cashier_id: Some(cashier.into()),
            driver_id: Some("drv-test".into()),
            business_ts: Some(now.clone()),
            total_sum_kop: None,
        },
    )
    .await
    .unwrap();
    let row = InboxRow {
        request_id,
        fiscal_number: ctx.fn_id().into(),
        protocol: Protocol::Rest,
        operation_type: "Z_REPORT".into(),
        idempotency_key: idem,
        status: "NEW".into(),
        payload_json: payload.into(),
        payload_sha256_canonical,
        correlation_id: None,
        received_at: now.clone(),
        signed_by_cashier_id: Some(cashier.into()),
        driver_id: Some("drv-test".into()),
        business_ts: Some(now),
        total_sum_kop: None,
    };
    // The interpreter's gate is its own test-local mutex (not the App's); ops run strictly one
    // after another, so a fresh one here is the same non-contention it gives.
    let gate = Arc::new(tokio::sync::Mutex::new(()));
    let guard = gate.lock_owned().await;
    let result = inline::run(
        &ctx.pool,
        &ctx.pool_secure,
        &dps,
        &crate::common::det_signing_ctx(),
        &CheckSignBlob(vec![0xAB, 0xCD]),
        &guard,
        &row,
        budget_gate.with_unsettled_codes(ctx.unsettled_codes()),
    )
    .await;
    drop(guard);
    match result {
        Ok(_) => RealOutcome::Doc(observe_doc(ctx, &request_id).await),
        Err(e) => RealOutcome::Refused(format!("{e:?}")),
    }
}

async fn observe_doc(ctx: &FuzzCtx, request_id: &[u8; 16]) -> ObservedDoc {
    let (lnd, state, previous_hash): (i64, prro::db::types::DbDocState, Option<Vec<u8>>) =
        sqlx::query_as(
            "SELECT lnd, state, previous_hash FROM fiscal_documents \
             WHERE fiscal_number = ? AND request_id = ?",
        )
        .bind(ctx.fn_id())
        .bind(&request_id[..])
        .fetch_one(&ctx.pool)
        .await
        .unwrap();
    let consumed = ctx.consumed_codes_count().await;
    ObservedDoc {
        lnd,
        doc_state: state.0,
        previous_hash,
        seed_after: ctx.read_seed().await,
        code_consumed: (consumed > 0).then_some(consumed),
        shift_state_after: ctx.read_shift_state().await,
    }
}

/// The register's BEGIN / END rows.
pub type BoundaryRows = BTreeSet<(Vec<u8>, String, i64)>;

/// The register's BEGIN / END rows as `(request_id, doc_type, lnd)`.
pub async fn boundary_rows(ctx: &FuzzCtx) -> BoundaryRows {
    let rows: Vec<(Vec<u8>, String, i64)> = sqlx::query_as(
        "SELECT request_id, doc_type, lnd FROM fiscal_documents \
         WHERE fiscal_number = ? \
           AND doc_type IN ('OFFLINE_SESSION_BEGIN', 'OFFLINE_SESSION_END')",
    )
    .bind(ctx.fn_id())
    .fetch_all(&ctx.pool)
    .await
    .unwrap();
    rows.into_iter().collect()
}

/// The coverage label of a Z issued over a document that waits only for its confirmation
/// ([`check_z_over_rows`]).
pub const Z_OVER_UNCONFIRMED: &str = "z: issued over an unconfirmed document";

/// The register's latest Z (its document id, lower hex), and its `Z_OVER_UNCONFIRMED_DOCUMENT` rows
/// in order: the Z's document id and the local numbers of the documents it went over.
pub type ZOverRows = (Option<String>, Vec<(String, Vec<i64>)>);

pub async fn z_over_rows(ctx: &FuzzCtx) -> ZOverRows {
    let latest_z: Option<String> = sqlx::query_scalar(
        "SELECT lower(hex(document_id)) FROM fiscal_documents \
         WHERE fiscal_number = ? AND doc_type = 'Z_REPORT' ORDER BY lnd DESC LIMIT 1",
    )
    .bind(ctx.fn_id())
    .fetch_optional(&ctx.pool)
    .await
    .unwrap();
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT json_extract(a.event_payload_json, '$.z_document_id'), \
                (SELECT json_group_array(json_extract(d.value, '$.lnd')) \
                 FROM json_each(a.event_payload_json, '$.documents') d) \
         FROM audit_log a JOIN shifts s ON lower(hex(s.shift_id)) = a.entity_id \
         WHERE a.event_type = 'Z_OVER_UNCONFIRMED_DOCUMENT' AND s.fiscal_number = ? \
         ORDER BY a.audit_id",
    )
    .bind(ctx.fn_id())
    .fetch_all(&ctx.pool)
    .await
    .unwrap();
    let rows = rows
        .into_iter()
        .map(|(z, lnds)| (z, serde_json::from_str(&lnds).expect("local numbers")))
        .collect();
    (latest_z, rows)
}

/// A step that minted a Z the gate let through over `goes_over` ([`S3Model::offline_z_goes_over`] /
/// [`S3Model::online_z_goes_over`]) wrote exactly one row, naming that Z and those documents;
/// any other step — a later guard may still refuse such a Z — wrote none.
pub async fn check_z_over_rows(ctx: &FuzzCtx, goes_over: &[i64], before: &ZOverRows, label: &str) {
    let (latest_z, rows) = z_over_rows(ctx).await;
    let mut expected = before.1.clone();
    if let Some(z) = latest_z.filter(|z| !goes_over.is_empty() && Some(z) != before.0.as_ref()) {
        expected.push((z, goes_over.to_vec()));
        crate::interp::cover(Z_OVER_UNCONFIRMED.to_string());
    }
    assert_eq!(
        rows, expected,
        "z over unconfirmed on {label}: production's rows (left) are not the model's"
    );
}

/// Is the BEGIN (`end = false`) / END of session `session_hex` issued (at a state production's
/// existence probe counts: `OFFLINE_LOCAL_ACK` / `SENT` / `KVT1` / `KVT2` / `ACK`)? Keyed on the
/// per-session identity — the fault re-sync's per-SESSION reading of the boundary flags.
pub async fn boundary_issued(ctx: &FuzzCtx, session_hex: &str, end: bool) -> bool {
    let rid = if end {
        end_request_id(ctx.fn_id(), session_hex)
    } else {
        begin_request_id(ctx.fn_id(), session_hex)
    };
    let n: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM fiscal_documents WHERE fiscal_number = ? AND request_id = ? \
           AND state IN ('OFFLINE_LOCAL_ACK', 'SENT', 'KVT1', 'KVT2', 'ACK')",
    )
    .bind(ctx.fn_id())
    .bind(&rid[..])
    .fetch_one(&ctx.pool)
    .await
    .unwrap();
    n > 0
}

/// After a fault re-sync: the model's boundary flags re-read PER SESSION ([`boundary_issued`] for
/// the session production opened last), over the frozen `RefModel::adopt_fault_deferred`'s
/// register-wide read ("any BEGIN / END of the register" — the pre-#457 per-register identity).
///
/// Production's BEGIN probe is the active session's own (`inline.rs` `session_begin_state_tx`,
/// keyed on the per-session `begin_request_id`): a previous session's issued BEGIN is never this
/// session's, so the next offline document of a register that went offline again mints a BEGIN.
/// Every fault re-sync of a slice-3 model goes through here — the acting register's (`s3_step`),
/// every bystander's in the multi-register driver (fuzzer find 2026-12-14, seed
/// `cc 95a1a950…4565`: a bystander re-grounded by the frozen read alone took the first session's
/// BEGIN for its second session's and predicted no BEGIN at the next sale), and the reality
/// lane's drain halt.
pub async fn resync_session_boundaries(ctx: &FuzzCtx, model: &mut RefModel, s3: &S3Model) {
    if let Some(hex) = s3.session_hex.as_deref() {
        model.session_has_begin = boundary_issued(ctx, hex, false).await;
        model.session_has_end = boundary_issued(ctx, hex, true).await;
    }
}

/// The identity oracle: every BEGIN / END row a step minted carries THE identity the model
/// derives for the session that was active when it was minted.
pub fn check_new_boundaries(
    fiscal_number: &str,
    session_hex: Option<&str>,
    before: &BoundaryRows,
    after: &BoundaryRows,
    label: &str,
) {
    for (rid, doc_type, _lnd) in after.difference(before) {
        let hex = session_hex.unwrap_or_else(|| {
            panic!("slice 3 on {label}: a {doc_type} was minted with no offline session known")
        });
        let expected = if doc_type == "OFFLINE_SESSION_BEGIN" {
            begin_request_id(fiscal_number, hex)
        } else {
            end_request_id(fiscal_number, hex)
        };
        assert_eq!(
            rid.as_slice(),
            &expected[..],
            "slice 3 on {label}: the new {doc_type} carries request_id {} but the model derives \
             {} for offline session {hex} (sha256(\"b10-{}-<fn>-<session hex>\")[..16]) — the \
             per-session identity drifted",
            hex_lower(rid),
            hex_lower(&expected),
            if doc_type == "OFFLINE_SESSION_BEGIN" {
                "begin"
            } else {
                "end"
            },
        );
    }
}

/// B10 boundary-chain teeth for the BEGIN an op just interposed — the interpreter's
/// `assert_b10_boundary_chain_linked`, per SESSION: (a) the BEGIN chains onto the pre-op tip,
/// (b) the op's offline business document chains off the BEGIN, (c) the seed is that document.
///
/// The frozen interpreter reads "the lowest-lnd BEGIN", which with one offline session per
/// register IS the op's BEGIN; with a second session it is the first session's, and (a) fails on
/// a correct ledger. The BEGIN an op interposes is the register's newest; that it is THIS
/// session's is the identity oracle's job (`check_new_boundaries`).
pub async fn boundary_chain_linked(ctx: &FuzzCtx, prior_tip: Option<&[u8]>) -> Result<(), String> {
    type Pair = (Option<Vec<u8>>, Option<Vec<u8>>);
    let begin: Option<Pair> = sqlx::query_as(
        "SELECT previous_hash, unsigned_xml_sha256 FROM fiscal_documents \
         WHERE fiscal_number = ? AND doc_type = 'OFFLINE_SESSION_BEGIN' \
         ORDER BY lnd DESC LIMIT 1",
    )
    .bind(ctx.fn_id())
    .fetch_optional(&ctx.pool)
    .await
    .unwrap();
    let (begin_prev, begin_unsigned) =
        begin.ok_or_else(|| "B10 teeth: no OFFLINE_SESSION_BEGIN row".to_string())?;
    let biz: Option<Pair> = sqlx::query_as(
        "SELECT previous_hash, unsigned_xml_sha256 FROM fiscal_documents \
         WHERE fiscal_number = ? \
         AND doc_type IN ('SELL','RETURN','SHIFT_OPEN','Z_REPORT','SERVICE_IN','SERVICE_OUT','CASH_ADVANCE_EPZ') \
         AND fs_mode = 'OFFLINE' \
         ORDER BY lnd DESC LIMIT 1",
    )
    .bind(ctx.fn_id())
    .fetch_optional(&ctx.pool)
    .await
    .unwrap();
    let (biz_prev, biz_unsigned) =
        biz.ok_or_else(|| "B10 teeth: no offline business doc".to_string())?;
    if begin_prev.as_deref() != prior_tip {
        return Err(format!(
            "B10 teeth (a): BEGIN.previous_hash {begin_prev:?} != pre-op tip {prior_tip:?}"
        ));
    }
    if biz_prev != begin_unsigned {
        return Err(format!(
            "B10 teeth (b): business.previous_hash {biz_prev:?} != BEGIN.unsigned \
             {begin_unsigned:?} (business must chain OFF the BEGIN)"
        ));
    }
    if ctx.read_seed().await != biz_unsigned {
        return Err("B10 teeth (c): FN seed != business.unsigned_xml_sha256".to_string());
    }
    Ok(())
}

// ─── The generator ───

fn z_script() -> impl Strategy<Value = DpsScript> {
    prop_oneof![
        Just(DpsScript::ack_path()),
        Just(DpsScript::send_ack_then_last_not_found()),
        Just(DpsScript::send_then_reject()),
    ]
}

/// One slice-3 intent: mostly the existing alphabet, with the new ops weighted up so a short
/// sequence meets them.
pub fn s3_op() -> impl Strategy<Value = S3Op> {
    prop_oneof![
        8 => crate::strategy::op().prop_map(S3Op::Core),
        2 => Just(S3Op::GoOffline),
        2 => (any::<bool>(), z_script()).prop_map(|(senior, script)| S3Op::ZBy { senior, script }),
    ]
}

fn scenario() -> impl Strategy<Value = Scenario> {
    prop_oneof![
        Just(Scenario::OnlinePlain),
        Just(Scenario::OfflinePlain),
        Just(Scenario::SecondSession),
        Just(Scenario::RestartOffline),
        Just(Scenario::RestartMidDrain),
        Just(Scenario::Ruled),
    ]
}

/// A slice-3 case: a scenario and a flat intent stream after its prefix. The print oracle's
/// baskets are put between the steps by a pure function of the drawn steps
/// (`strategy::with_baskets`: no draw of their own, so every seed decodes as before).
pub fn s3_case() -> impl Strategy<Value = (Scenario, Vec<S3Op>)> {
    (scenario(), prop::collection::vec(s3_op(), 1..=8)).prop_map(|(scenario, steps)| {
        let steps = crate::strategy::with_baskets(steps, |_, b| S3Op::Core(Op::Basket(b)));
        let steps = crate::strategy::with_time(steps, |_, op| S3Op::Core(op));
        let steps = crate::strategy::with_rounding(steps, |_| 0, |_, op| S3Op::Core(op));
        (scenario, steps)
    })
}

/// The multi-register slice-3 stream: each intent routed to one of two registers (a basket to the
/// register of the step it precedes, and so a time step).
pub fn s3_multi_sequence() -> impl Strategy<Value = Vec<(usize, S3Op)>> {
    prop::collection::vec((0..2usize, s3_op()), 1..=10).prop_map(|steps| {
        let steps =
            crate::strategy::with_baskets(steps, |(r, _), b| (*r, S3Op::Core(Op::Basket(b))));
        let steps = crate::strategy::with_time(steps, |(r, _), op| (*r, S3Op::Core(op)));
        crate::strategy::with_rounding(steps, |(r, _)| *r, |(r, _), op| (*r, S3Op::Core(op)))
    })
}
