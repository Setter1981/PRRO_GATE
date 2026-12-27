//! Stage-local types for the write-path pipeline.
//!
//! `WorkerContext` is the snapshot stage 1 hands to stages 3+; all
//! mutable substrate handles (`Arc<dyn CryptoProvider>`,
//! `Arc<dyn DpsChannel>`) live in the worker dispatcher (out of W5
//! scope) and are NOT carried in the context — they are wired in at
//! stage boundaries by the dispatcher.

use crate::db::models::enums::{DocState, ShiftState};
use crate::db::models::ids::DocumentId;
use crate::db::repositories::fiscal_documents::DocumentRow;
use crate::db::repositories::ingress_inbox::InboxRow;
use crate::db::repositories::node_state::NodeStateRow;
use crate::db::repositories::shifts::ShiftRow;

/// **CS-1c (contract §3 / §5):** `CanonicalFiscalCommand` moved to the pure
/// `prro-domain` crate under the SAME name. This explicit per-symbol re-export
/// keeps the legacy path `prro::services::write_path::types::CanonicalFiscalCommand`
/// resolving **unchanged** — every consumer (11 src + 9 test) imports via this
/// facade path and constructs with struct literals, untouched by the move. The
/// struct is a pure in-memory command (`#[derive(Debug, Clone)]` only, never
/// persisted); its field doc-comments now live with the definition in
/// `prro_domain::command`.
pub use prro_domain::CanonicalFiscalCommand;

/// Snapshot handed from stage 1 to subsequent stages.  Contains
/// everything stages 3-5 need to build wire artifacts and persist
/// outcomes WITHOUT re-reading `node_state` (which can drift
/// between PREPARED and the resume pickup).
#[derive(Debug, Clone)]
pub struct WorkerContext {
    pub inbox: InboxRow,
    pub command: CanonicalFiscalCommand,
    pub node_state: NodeStateRow,
    /// `Some` when `node_state.shift_state` is either `Opened` OR
    /// `OpenedLocalPendingDrain` (W14a-2b HIGH-C4-1 widening per spec
    /// §3.6a) AND the referenced shift row mirrors that state.  `None`
    /// for shift-management ops (SHIFT_OPEN) where there is no active
    /// shift yet.  Stage 2's shift-invariant guard rejects the
    /// inconsistent middle (`shift_state` says open but
    /// `current_shift_id` IS NULL — `ShiftInvariantViolation` Critical
    /// audit).
    pub active_shift: Option<ShiftRow>,
    /// The fiscal_documents row that stages 3+ will continue
    /// processing.  For `Proceed` this is freshly INSERTed PREPARED;
    /// for `Resumed` it is the existing pending row read by
    /// `get_by_request_id_tx`.  In both cases its
    /// `backend_profile_id` / `transport_profile_id` carry the
    /// PERSISTED bindings — stages 3+ MUST use these, not the
    /// possibly-drifted `node_state.*_profile_id`.
    pub document: DocumentRow,
    /// W4-Z2a piece 6 — tax-resolution snapshot for this receipt.
    /// Loaded at stage_acquire time from `pool_secure` via
    /// `runtime::tax_snapshot::load_for_document` and persisted in
    /// main pool via `signing_config_snapshots::insert_or_get_id`.
    ///
    /// **Resume / recovery semantics** (updated for piece 15 pre-tx
    /// hoist):
    /// - `Some(snapshot)` on `WorkerProcessResult::Proceed` —
    ///   matches the just-inserted snapshot row referenced by
    ///   `tax_resolution_snapshot_id`.  Safe to consume directly.
    /// - `Some(historic_snapshot)` on
    ///   `WorkerProcessResult::Resumed` for W4-Z2a-pinned docs —
    ///   pre-tx pool-bound `signing_config_snapshots::get_by_id`
    ///   reload of the snapshot the doc was originally pinned with
    ///   (locked rule #9).  Companion `tax_resolution_snapshot_id`
    ///   stays `None` to mark "this is a Resume, not a fresh
    ///   Proceed" — downstream consumers branch on `_id` for the
    ///   "is this a freshly-INSERTed snapshot" decision.
    /// - `None` on `WorkerProcessResult::Resumed` for pre-W4-Z2a
    ///   docs (FK NULL — migration window) AND on boot recovery
    ///   re-entry paths that don't pre-load.  `derive_check_tax_
    ///   summaries` surfaces `TaxMappingNotWired` if such a doc
    ///   carries `tax_group_1`.
    ///   Compile-time `Option` wrapper prevents the MAC-recovery
    ///   footgun where a fresh-config tax_snapshot would silently
    ///   re-sign with the wrong configuration.
    pub tax_resolution_snapshot:
        Option<crate::services::write_path::tax_summary::TaxResolutionSnapshot>,
    /// W4-Z2a piece 6 — id from `signing_config_snapshots` for the
    /// snapshot above.  Used by stage_sign 3-PRE pin (piece 8) to
    /// atomically write `fiscal_documents.signing_config_snapshot_id`
    /// alongside `previous_hash` + `z_report_number`.
    ///
    /// `Some(id)` — stage_acquire happy path successfully inserted /
    /// retrieved a snapshot row; piece 8 writes this FK.
    /// `None` — boot recovery placeholder OR test fixtures that
    /// don't exercise snapshot persistence.  Piece 8 MUST branch on
    /// this and either reload-by-id-from-doc-row or skip the pin's
    /// snapshot_id write (per locked design rule #9: recovery uses
    /// persisted id, NEVER current ctx).
    pub tax_resolution_snapshot_id: Option<i64>,
}

/// What a receipt a Z is issued over waits for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnconfirmedKind {
    /// Issued online and numbered by the tax service: its confirmation.
    Numbered,
    /// The resting hold the register sells offline over, issued ONLINE: the answer to its send was
    /// lost.
    HeldOnline,
    /// The same hold, issued OFFLINE: its delivery was interrupted with no answer.
    HeldOffline,
}

impl UnconfirmedKind {
    /// The Warning row's `kind`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Numbered => "NUMBERED",
            Self::HeldOnline => "HELD_ONLINE",
            Self::HeldOffline => "HELD_OFFLINE",
        }
    }
}

/// A receipt a Z is issued over although the tax service has not confirmed it yet: the Z gate's
/// exemptions (`z_builder::z_gate`). Stage 1 records them in the transaction that mints the Z.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnconfirmedReceipt {
    pub document_id: DocumentId,
    pub state: DocState,
    /// The register's local number of the receipt.
    pub lnd: i64,
    /// The number the tax service answered its send with; `None` for a held one.
    pub server_fiscal_no: Option<String>,
    pub kind: UnconfirmedKind,
}

/// Reason for a stage-2 guard rejection.  Carried by
/// `WorkerProcessResult::Rejected`.  Distinct variants so the
/// audit / metrics layer can label without parsing strings.
///
/// W14a-2b Commit 4: `#[non_exhaustive]` added together with the 9
/// new channel-aware / mode-guard variants.  Downstream consumers
/// (audit dispatch, metrics labelling) MUST use a wildcard `_` arm so
/// future variant additions don't compile-break the matrix.  The 9
/// new variants explicitly REPLACE the prior `NodeOffline` semantic
/// bucket — the binary "mode == Online or refuse" guard is replaced
/// by `Online / Offline / GoingOffline → Channel` + typed refusals
/// for the four unsupportable modes.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum RejectionReason {
    ShiftNotOpen {
        current: ShiftState,
    },
    ShiftAlreadyOpen,
    /// A′.1 piece 3 (P6 ruling A) — an ONLINE `SHIFT_OPEN` reached the
    /// fresh-Proceed path with `command.signed_by_cashier_id == None`.
    /// A shift cannot be opened without its opening cashier (§16.8
    /// 1-cashier-per-shift), and the sentinel `__pre_w14a1__` is
    /// forbidden — so this fail-closes BEFORE any mint (audit-only, no
    /// lnd, no shift row). Client-input error → 4xx (same channel as
    /// the neighbouring shift-guard refusals).  Audit shape:
    /// `SHIFT_OPEN_MISSING_CASHIER`.
    ShiftOpenMissingCashier,
    /// Cashier roles (operator ruling 2026-12-06): a shift is closed by the cashier who
    /// opened it or by a senior cashier. A Z report / shift close named for another,
    /// ordinary cashier is refused BEFORE any mint and before the shift leaves `Opened`
    /// (audit-only, no lnd). Client-input error → 4xx. Audit shape:
    /// `SHIFT_CLOSE_BY_OTHER_CASHIER`.
    ShiftCloseByOtherCashier,
    ShiftInError,
    /// Shift is in `RequiresManualReconciliation` (M3b §16.7 — drain
    /// rejected an OFFLINE_LOCAL_ACK backlog doc OR ambiguous wire
    /// timeout OR operator force seam).  Distinct from `ShiftInError`
    /// because Manual is operator-action-territory (compensation
    /// filings) rather than structural-breach territory; semantically
    /// distinct surface for audit / metrics / operator UI labelling.
    /// Per spec §5.6 (shift_state × doc_type matrix): ANY doc type
    /// against `RequiresManualReconciliation` returns this reason.
    ShiftRequiresOperatorAttention,
    /// `shift_state == Opened` but `current_shift_id IS NULL` OR the
    /// resolved shift is not itself `Opened`.  Per ADR-M3-A7 the
    /// canonical source of truth is `node_state.current_shift_id`;
    /// any inconsistency is a structural invariant breach (CRITICAL
    /// audit, no autorepair from stage 2).
    ShiftInvariantViolation,
    /// `node_state.backend_profile_id` and / or
    /// `transport_profile_id` are NULL.  Schema-permitted on a
    /// freshly-bootstrapped FN; a real submission cannot proceed
    /// without resolved bindings.
    MissingProfileBinding,
    InvalidPayload {
        detail: String,
    },

    // ─── W14a-2b Commit 4 — channel-aware + mode guard rewrite ────────
    //
    // The four mode-side variants below replace the prior `NodeOffline`
    // bucket.  Per spec §3.3: `Online` and `Offline | GoingOffline` map
    // to `Channel::Online` / `Channel::Offline` and proceed to the
    // shift guard; the four below are refused BEFORE the shift guard.
    /// Mode = `GoingOnline` — return-online drain in flight.  Operator
    /// MUST wait for `GoingOnline → Online` transition before issuing
    /// new fiscal ops.  Transient; expected during return-online cycle.
    NodeGoingOnlineDrainInFlight,
    /// Mode = `Blocked` — operator manual-recovery state.  Forensic
    /// (W14a-2a force seam may have brought us here).
    NodeBlocked,
    /// Mode = `StopMode` — legal hold / regulatory pause.  Rare.
    NodeStopMode,
    /// Mode = `StopMode` over a hold the held resolver may still settle by itself: the register
    /// waits for the tax service, not for a person (`services::stopped_register`). Transient.
    NodeWaitsTaxService,
    /// Mode = `CryptoDegraded` — crypto subsystem degraded
    /// (key expiry imminent, sidecar down).  Operator MUST intervene
    /// before next op succeeds.
    NodeCryptoDegraded,
    /// Mode = `Deregistered` — the tax service no longer holds this register. Final: no document
    /// will ever be issued on it again.
    RegisterDeregistered,

    // ─── Channel-aware shift-guard refusals ──────────────────────────
    /// Online op attempted while shift is in `OpenedLocalPendingDrain`
    /// (offline `SHIFT_OPEN` landed local ack but DPS hasn't confirmed
    /// the open yet).  Audit shape:
    /// `SHIFT_OPEN_PENDING_DRAIN_OP_REFUSED`.
    ShiftOpenPendingDrainOpRefused,
    /// Any op attempted while shift is in `ClosingLocalPendingDrain`
    /// (offline `Z_REPORT` issued; post-local-close lockout per
    /// PR #62 §W10).  Channel-irrelevant.  Audit shape:
    /// `POST_LOCAL_CLOSE_SALE_REFUSED`.
    PostLocalCloseSaleRefused,
    /// UNREACHABLE since A′.3 PR-O3 slice 3 (guardrail-lift): the
    /// `(ShiftClose, OpenedLocalPendingDrain, _)` guard arm that produced
    /// this was replaced by the channel-aware pair — Offline → edge 7
    /// (supported), Online → `ShiftOpenPendingDrainOpRefused`.  Variant
    /// retained so historical audit rows / external error-code consumers
    /// keep a stable meaning; no guard arm constructs it.
    /// (Pre-O3 meaning: spec §5.7 L2 — offline shift close not modeled.
    /// Audit shape: `OFFLINE_SHIFT_CLOSE_REFUSED`.)
    OfflineShiftCloseNotSupported,
    /// STOP-O3-1 fix (a) — an OFFLINE shift-lifecycle op (SHIFT_OPEN /
    /// SHIFT_CLOSE / Z_REPORT) arrived with NO OPEN offline session.  Fail-
    /// closed PRE-MINT (audit-only: no lnd, no doc, and — load-bearing — NO
    /// shift transition), so the lifecycle doc cannot be born into an
    /// offline-ack refusal that would orphan a pending-drain shift.
    /// Audit shape: `OFFLINE_LIFECYCLE_NO_ACTIVE_SESSION_REFUSED`.
    OfflineLifecycleNoActiveSession,
    /// STOP-O3-1 fix (a) — an OFFLINE shift-lifecycle op arrived with ZERO
    /// unconsumed offline codes (the mundane "morning without seeded codes" /
    /// the §0.5 close-of-day exhaustion).  Fail-closed PRE-MINT (audit-only,
    /// same double-absence class as above); retryable after re-provisioning
    /// (`seed-codes` / the T=112 ask-codes follow-up).
    /// Audit shape: `OFFLINE_LIFECYCLE_CODE_POOL_EMPTY_REFUSED`.
    OfflineLifecycleCodePoolEmpty,
    /// Op attempted while shift is in `ClosingLocalPendingDrain` AND
    /// the doc is a shift-management type (`SHIFT_OPEN` / `SHIFT_CLOSE`).
    /// Transient; operator should retry after drain completion.
    /// Audit shape: `SHIFT_CLOSING_IN_FLIGHT_OP_REFUSED`.
    ShiftClosingInFlight,
    /// UNREACHABLE since A′.3 PR-O3 slice 3 (guardrail-lift): the
    /// `(ZReport, OpenedLocalPendingDrain, _)` guard arm that produced this
    /// was replaced by the channel-aware pair — Offline → edge 7 (the
    /// "coupled pool/backlog/edge-7 logic" this pre-W10 guardrail reserved
    /// room for), Online → `ShiftOpenPendingDrainOpRefused`.  Variant
    /// retained so historical audit rows / external error-code consumers
    /// keep a stable meaning; no guard arm constructs it.
    /// (Pre-O3 audit shape: `OFFLINE_Z_REPORT_BACKLOG_DRAIN_PENDING_REFUSED`.)
    ZReportBlockedBacklogDrainPending,
    /// A.3 PR-C (D5 gate, design v3 §6 step 7) — a NON-ISSUED sibling rests
    /// on this FN, so minting + signing a successor now would stale its
    /// chain-`previous_hash` AFTER the wire call (the ER-parked interleave).
    /// Fail-closed pre-mint (no lnd, no fiscal_documents row; audit-only —
    /// same persistence class as `ShiftOpenMissingCashier`).  RETRYABLE
    /// (503, NOT a terminal reject): the `online_convergence` resolver
    /// re-drives the blocker, then the client retries.  Audit shape:
    /// `WRITE_GATE_SIBLING_PENDING`.
    WriteGateSiblingPending,
    /// INV-21 TOCTOU close — in-lease cash-floor re-check (HOLE 2).
    ///
    /// A RETURN for `fiscal_number` was admitted by the pre-inbox L1 guard
    /// (`convert.rs`), but by the time stage_acquire holds the FN write lease,
    /// a concurrent RETURN has already consumed the cash, leaving
    /// `cash_on_hand < return_cash`.  Fail-closed PRE-MINT (no lnd, no
    /// fiscal_documents row; audit-only — same persistence class as
    /// `WriteGateSiblingPending`).  Seed NOT advanced, doc NOT issued.
    /// Audit shape: `INV21_CASH_INSUFFICIENT_IN_LEASE`.
    CashInsufficientInLease {
        cash_on_hand_kop: i64,
        return_cash_kop: i64,
    },
}

/// W14a-2b Commit 4 — channel derived from node mode at stage_acquire
/// time.  Threaded into `check_shift_guard` so the matrix can refuse
/// online ops on `OpenedLocalPendingDrain` while allowing offline ops
/// per spec §3.3.  Not persisted; lives in write-path scope only.
///
/// Mapping per spec §3.3:
/// - `NodeMode::Online` → `Channel::Online`
/// - `NodeMode::Offline` / `NodeMode::GoingOffline` → `Channel::Offline`
/// - `NodeMode::GoingOnline` / `NodeMode::Blocked` / `NodeMode::StopMode`
///   / `NodeMode::CryptoDegraded` / `NodeMode::Deregistered` → REJECTED at mode guard (BEFORE
///   `check_shift_guard` is invoked); no `Channel` value produced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Channel {
    Online,
    Offline,
}

/// Result of stage 1 (acquire+validate+guard) per W0-1 §3.1.
#[derive(Debug, Clone)]
pub enum WorkerProcessResult {
    /// Happy path — fresh PREPARED doc inserted, stages 3+ to follow.
    Proceed(WorkerContext),
    /// Resume path — `get_by_request_id_tx` found an existing
    /// pending doc; stage dispatcher continues from its current
    /// state per the W0-1 resume table.  No fresh lnd allocated;
    /// no re-INSERT.
    Resumed(WorkerContext),
    /// Lease miss — inbox row was already `PROCESSING` / `DONE` /
    /// `REJECTED` / `ERROR`; another worker has it or processing
    /// is complete.  **No business-state mutation**.  Per W5 design,
    /// the routine lease-miss path appends no audit row (would
    /// create churn under healthy retry loops).
    ///
    /// Piece 17 (round-4 B/C/G clarification): the
    /// `C_ACQUIRE_SNAPSHOT_RELOAD_FAILED` Critical audit is
    /// appended ONLY by the winning worker (the one whose
    /// `mark_rejected_if_new_tx` flipped NEW→REJECTED, `was_new
    /// == true`).  Race-lost workers (`was_new == false`) still
    /// return `Noop` but emit NO duplicate audit — preserves the
    /// "no audit on Noop" contract under thundering-herd
    /// scenarios where multiple workers race to reject the same
    /// stuck request_id.
    Noop,
    /// Guard rejected the request.  `ingress_inbox.status =
    /// REJECTED` is persisted; an audit row is appended; NO
    /// `fiscal_documents` row is created and NO lnd is allocated.
    Rejected { reason: RejectionReason },
}

// ─── Shared bridge_anyhow helper (R-W10.4-senior-review LOW 1) ───────

/// Generic `anyhow::Error` → typed-stage-error bridge.  Mirrors the
/// pattern previously triplicated as private `bridge_anyhow` fns in
/// `stage_send.rs` / `stage_sign.rs` / `mac_recovery.rs`.
///
/// Behaviour (matches the original three private impls):
///   1. Try to downcast to the concrete typed error `E` first — that
///      handles the `anyhow::Error::new(E::Variant(..))` round-trip
///      from inside `with_immediate` closures.
///   2. Fall back to downcasting to `sqlx::Error` and wrap via
///      `wrap_db` — distinguishes DB errors from generic anyhow
///      chains.
///   3. Anything else: wrap via `wrap_internal`.
///
/// Each module's local `bridge_anyhow` becomes a one-liner:
/// ```ignore
/// fn bridge_anyhow(e: anyhow::Error) -> StageSendError {
///     bridge_anyhow_to(e, StageSendError::Db, StageSendError::Internal)
/// }
/// ```
///
/// Why generic over wrap fns (not over the typed error directly):
/// each module's typed error has its own `Db(sqlx::Error)` and
/// `Internal(anyhow::Error)` variant constructors with subtly
/// different naming; passing them as fn pointers keeps each module's
/// surface unchanged while deduplicating the downcast logic.
pub(super) fn bridge_anyhow_to<E>(
    e: anyhow::Error,
    wrap_db: fn(sqlx::Error) -> E,
    wrap_internal: fn(anyhow::Error) -> E,
) -> E
where
    E: 'static + std::error::Error + Send + Sync,
{
    match e.downcast::<E>() {
        Ok(typed) => typed,
        Err(rest) => match rest.downcast::<sqlx::Error>() {
            Ok(sqlx_err) => wrap_db(sqlx_err),
            Err(other) => wrap_internal(other),
        },
    }
}

// ─── Shared lowercase hex encoder (R-W10.4-senior-review LOW 2) ──────

/// Lowercase hex encoder for byte slices.  Used for:
///   - canonical XML `<…PREV_DOC_HASH>` rendering (W6 stage 3,
///     `re_sign_after_mac_recovery`).
///   - audit-payload JSON `*_hex` fields (W10.4 MAC recovery audits).
///
/// Closed contract: lowercase via `format!("{b:02x}")`.  W10.1 review
/// pinned this case explicitly via fixture
/// `re_sign_propagates_new_previous_hash_into_canonical_xml`; any
/// regression to UPPERCASE hex would fail loudly.  De-duplicated
/// from `stage_sign::hex_encode` + `mac_recovery::hex_lower` per
/// senior review.
pub(crate) fn hex_encode_lower(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(s, "{b:02x}");
    }
    s
}
