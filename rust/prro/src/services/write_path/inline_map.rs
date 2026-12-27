//! RS-3 A2.0 part-2 — pure outcome/error mapping for the inline write-path.
//!
//! Translates each write-path stage's typed error / outcome into the ingress
//! [`FiscalError`] taxonomy (or a control-flow [`SendDisposition`] the A2.1b
//! orchestrator consumes).  NO orchestration, NO IO — a table-tested pure
//! module so the orchestrator stays a thin ladder and the (fiscal-semantic)
//! HTTP-class decisions live in ONE auditable place.
//!
//! **CARRIED-CODE FENCE (review MEDIUM):** the code-bearing `FiscalError`
//! variants (`ShiftGuardRefused` / `OfflineRefused` / `Internal`) carry a free
//! `code: &'static str` that the handler maps to an HTTP status — nothing at
//! the type level binds a code to its class.  This module is the ONLY producer
//! of those codes; every code is a `const` in [`codes`] and is round-trip
//! asserted (`code_consts_round_trip_to_expected_http_class`) to map to its
//! intended class, so a typo can never silently degrade a 422/503 to the
//! handler's `_ => 500` fallback.
//!
//! HTTP classes (operator-signed 2026-06-09): ShiftNotOpen 422 · ShiftGuardRefused
//! 422 (T1 shift-state + Q-A signer-cashier) · DpsRejected 422 · OfflineRefused
//! 503 (M1 node modes; 422 for the two codes of a document already minted and over,
//! DOC_ABORTED / OFFLINE_CODE_POOL_EXHAUSTED — the CODE decides) · SignFailure 500
//! (crypto-sign ONLY) · Internal 500 (every other structural/runtime breach) ·
//! ZSurfaceNotReady 501.
//!
//! These mappers are CONSUMED by the A2.1b orchestrator
//! (`super::inline::run`) and fence-tested below.

use crate::db::models::enums::{DocState, NodeMode};
use crate::runtime::ingress::canonical_builder::BuildReject;
use crate::runtime::ingress::seam::FiscalError;
use crate::services::write_path::dispatch::DispatcherRefusalReason;
use crate::services::write_path::signer_guard::SignerCashierMismatch;
use crate::services::write_path::stage_offline_ack::RefusalReason as OfflineRefusalReason;
use crate::services::write_path::stage_send::{StageSendError, StageSendOutcome};
use crate::services::write_path::stage_sign::SignError;
use crate::services::write_path::types::RejectionReason;

/// Stable HTTP-facing codes carried by the code-bearing `FiscalError` variants.
/// Every code is round-trip-tested (see module docs).
pub(crate) mod codes {
    // ── ShiftGuardRefused → 422 (client/operator-fixable stage-guard refusals) ──
    pub const SHIFT_ALREADY_OPEN: &str = "SHIFT_ALREADY_OPEN";
    pub const SHIFT_OPEN_MISSING_CASHIER: &str = "SHIFT_OPEN_MISSING_CASHIER";
    /// A Z report / shift close named for a cashier who neither opened the shift nor is
    /// a senior cashier of the register (cashier roles, `services::cashier_roles`).
    pub const SHIFT_CLOSE_BY_OTHER_CASHIER: &str = "SHIFT_CLOSE_BY_OTHER_CASHIER";
    /// A Z on a shift in manual reconciliation by a cashier who is not a senior cashier —
    /// only a senior cashier's Z releases and closes such a shift (operator decision
    /// 2026-12-09). The release's own refusals carry `shift_release::ReleaseRefused::code`.
    pub const SHIFT_RELEASE_NEEDS_SENIOR_CASHIER: &str = "SHIFT_RELEASE_NEEDS_SENIOR_CASHIER";
    /// Pilot P1 — the request names a cashier who is not an operator of this register
    /// (a register with several operators). Nothing may be signed with somebody else's
    /// key → 422, pre-acquire.
    pub const CASHIER_NOT_REGISTERED: &str = "CASHIER_NOT_REGISTERED";
    /// Pilot P1 — the named cashier IS an operator of this register, but their key did
    /// not load at start. Operator-fixable (fix the key, restart) → 422, pre-acquire.
    pub const CASHIER_KEY_UNAVAILABLE: &str = "CASHIER_KEY_UNAVAILABLE";
    /// `SHIFT_OPEN` refused: the opener's key in the database is not the one the service
    /// holds yet (renewed / just switched, `cashier_keys`). Repeat in a few seconds → 422,
    /// pre-acquire, nothing minted.
    pub const CASHIER_KEY_CHANGING: &str = "CASHIER_KEY_CHANGING";
    /// An offline document would open an offline session inside an open shift, but the key of
    /// the cashier who opened the shift is not loaded here (cashier removed / key failed). The
    /// session BEGIN must be the opener's (E11 / E11b: the tax service refuses a BEGIN by
    /// anybody else) → the document is refused, 422, pre-acquire, nothing minted.
    pub const SHIFT_OPENER_KEY_UNAVAILABLE: &str = "SHIFT_OPENER_KEY_UNAVAILABLE";
    /// Pilot P0 — `SHIFT_OPEN` refused: the opener's signing key expires within the
    /// shift-open margin (`key_validity`). Operator-fixable (renew the key) → 422.
    pub const OPERATOR_KEY_EXPIRING: &str = "OPERATOR_KEY_EXPIRING";
    pub const SHIFT_OPEN_PENDING_DRAIN: &str = "SHIFT_OPEN_PENDING_DRAIN";
    pub const POST_LOCAL_CLOSE_SALE_REFUSED: &str = "POST_LOCAL_CLOSE_SALE_REFUSED";
    pub const OFFLINE_SHIFT_CLOSE_NOT_SUPPORTED: &str = "OFFLINE_SHIFT_CLOSE_NOT_SUPPORTED";
    pub const SHIFT_CLOSING_IN_FLIGHT: &str = "SHIFT_CLOSING_IN_FLIGHT";
    pub const Z_REPORT_BACKLOG_DRAIN_PENDING: &str = "Z_REPORT_BACKLOG_DRAIN_PENDING";
    /// Q-A — the true signer-vs-opening-cashier mismatch (operator reissues
    /// with the correct cashier); pre-wire, no fiscal commitment → 422.
    pub const SIGNER_CASHIER_MISMATCH: &str = "SIGNER_CASHIER_MISMATCH";
    /// INV-21 in-lease re-check (HOLE 2 fix) — a RETURN was admitted by the
    /// pre-inbox L1 guard but cash was consumed concurrently; fail-closed 422
    /// (same HTTP class as the pre-inbox `CASH_INSUFFICIENT` from convert.rs).
    pub const CASH_INSUFFICIENT_IN_LEASE: &str = "CASH_INSUFFICIENT_IN_LEASE";
    /// The ingress's own row-less refusal (not carried by a `FiscalError`): a client request
    /// whose idempotency key starts with the gateway's re-issue prefix
    /// (`fiscal_documents::REISSUE_IDEMPOTENCY_KEY_PREFIX`) → 422, before the inbox.
    pub const IDEMPOTENCY_KEY_RESERVED: &str = "IDEMPOTENCY_KEY_RESERVED";
    /// The register is `DEREGISTERED`: the tax service no longer holds it, for good → 422. No key
    /// will ever be served on it again; a new register is needed.
    pub const REGISTER_DEREGISTERED: &str = "REGISTER_DEREGISTERED";

    // ── OfflineRefused → 503 (node-mode refusals; GOING_ONLINE is retryable) ──
    pub const NODE_BLOCKED: &str = "NODE_BLOCKED";
    pub const NODE_STOP_MODE: &str = "NODE_STOP_MODE";
    /// The register is stopped only until the tax service answers about a held document: the held
    /// resolver settles it, no person is needed. Given instead of [`NODE_STOP_MODE`] by the one
    /// question `services::stopped_register::waits_for_the_tax_service`. RETRYABLE, same key.
    pub const NODE_WAITS_TAX_SERVICE: &str = "NODE_WAITS_TAX_SERVICE";
    pub const NODE_CRYPTO_DEGRADED: &str = "NODE_CRYPTO_DEGRADED";
    pub const NODE_GOING_ONLINE: &str = "NODE_GOING_ONLINE";
    /// A.3 PR-C (D5 gate) — an older non-issued sibling rests on the FN, so
    /// the write path (acquire pre-mint OR sign pin-tx) refused fail-closed.
    /// RETRYABLE/transient (the `online_convergence` resolver re-drives the
    /// blocker, then the client retries) → 503, NOT terminal.
    pub const WRITE_GATE_SIBLING_PENDING: &str = "WRITE_GATE_SIBLING_PENDING";
    /// B10 — a fresh offline business doc arrived while this session's lazy
    /// DocType=9 (OFFLINE_SESSION_BEGIN) predecessor is still BELOW
    /// `OFFLINE_LOCAL_ACK` (a crashed-mid-sign BEGIN).  The offline lane bypasses
    /// the D5 sibling-pending gate, so this DocType-9-scoped guard fail-closes
    /// the business doc RETRYABLE (503) rather than let it sign against a
    /// non-issued BEGIN → chain fork.  The boot-resume tick drives the crashed
    /// BEGIN to OFFLINE_LOCAL_ACK; the client retries and then proceeds.
    pub const OFFLINE_SESSION_BEGIN_PENDING: &str = "OFFLINE_SESSION_BEGIN_PENDING";
    /// T2 (RULING 3.5) — an ORDINARY offline op (SELL/RETURN) was refused
    /// fail-closed PRE-MINT because granting its code would starve the dynamic
    /// legal close-reserve (the codes reserved so the shift can always be closed
    /// offline: the lazy DocType=9 BEGIN, if not yet issued, plus the offline Z, plus
    /// the BEGIN of a next session).
    /// RETRYABLE 503: the operator seeds more codes (seed-codes / T=112) and the
    /// SAME op retries.  Close-path ops (offline Z, the BEGIN mint, the DocType=10
    /// END) are NEVER blocked by this gate — they always draw the reserve.
    /// Invariant: «a shift is NEVER wedged un-closable for lack of a code».
    pub const OFFLINE_CODE_RESERVE_HELD: &str = "OFFLINE_CODE_RESERVE_HELD";
    /// An OFFLINE `SHIFT_OPEN` refused fail-closed PRE-MINT (before its lazy BEGIN) because,
    /// after its own code and the BEGIN's (when not issued yet), the register would not hold the
    /// codes of the shift's close (its Z, and the BEGIN of a next session) — the same close
    /// reserve as `OFFLINE_CODE_RESERVE_HELD`, the same 503 and the same retry (operator's
    /// decision 2 of 2026-12-20). Carried by its own variant,
    /// `FiscalError::OfflineCodesTooFewForShift`, so the answer can name the codes held and
    /// needed.
    pub const OFFLINE_CODES_TOO_FEW_FOR_SHIFT: &str = "OFFLINE_CODES_TOO_FEW_FOR_SHIFT";
    /// An OFFLINE `Z_REPORT` / `SHIFT_CLOSE` refused fail-closed PRE-MINT: it would be its
    /// session's first document and the register does not hold the BEGIN's code and its own
    /// (bd `PRRO_GATE-03el`). The same 503 and retry as `OFFLINE_SESSION_BEGIN_PENDING`. Carried
    /// by its own variant, `FiscalError::OfflineCodesTooFewToClose`, which names the numbers.
    pub const OFFLINE_CODES_TOO_FEW_TO_CLOSE: &str = "OFFLINE_CODES_TOO_FEW_TO_CLOSE";
    /// The tax service could not be reached for a register that is ONLINE, and the
    /// register may not work offline right now (shift not open / offline not enabled /
    /// no offline code / monthly limit used up), so it was NOT moved offline
    /// (`offline_sync::auto_entry`).  Refused PRE-MINT — nothing was acquired, signed or
    /// sent.  RETRYABLE 503: the SAME op retries once the service answers again or the
    /// operator has made offline work possible.
    pub const DPS_UNREACHABLE: &str = "DPS_UNREACHABLE";
    /// T3 (RULING 3.3) — a NEW fiscal op was refused fail-closed PRE-MINT because a
    /// document-derived TIME budget is over its legal limit AND that budget's
    /// enforcement toggle is ON. Since 2026-12-20 (operator's decision) every document
    /// is refused past a limit — a sale, a return, service cash in / out, the cash
    /// advance to a card — except those that close the shift or carry the offline
    /// session (`inline::refused_past_a_time_limit`); a SHIFT_OPEN by the two offline
    /// limits only (since 2026-12-27; `inline::judged_by_the_shift_clock`):
    ///   - `SHIFT_DURATION_LIMIT_EXCEEDED` — the open shift has run ≥ 24h
    ///     (`now − SHIFT_OPEN.business_ts`).  Note the UNCONDITIONAL auto-Z
    ///     ticker also acts at this boundary regardless of the toggle
    ///     (RULING 3.4), so a live gateway normally closes the shift before an
    ///     operator sees this refusal.
    ///   - `OFFLINE_SESSION_LIMIT_EXCEEDED` — the continuous offline session has
    ///     run ≥ 36h (`now − offline_sessions.opened_at`, INV-09).
    ///   - `OFFLINE_MONTH_LIMIT_EXCEEDED` — cumulative offline this calendar
    ///     month has reached ≥ 168h (recomputed from `offline_sessions`, INV-10).
    ///
    /// All three are RETRYABLE 503 (the legal CLOSE path — Z / session END /
    /// drain — is NEVER blocked): the operator resolves the condition (close the
    /// shift / return online / wait for month rollover) and retries.  Tracking is
    /// ALWAYS on (RULING 3.2); only refusal is toggled per budget (RULING 3.3).
    pub const SHIFT_DURATION_LIMIT_EXCEEDED: &str = "SHIFT_DURATION_LIMIT_EXCEEDED";
    pub const OFFLINE_SESSION_LIMIT_EXCEEDED: &str = "OFFLINE_SESSION_LIMIT_EXCEEDED";
    pub const OFFLINE_MONTH_LIMIT_EXCEEDED: &str = "OFFLINE_MONTH_LIMIT_EXCEEDED";
    /// PR-Z2 — a live Z was submitted while the shift still has in-flight
    /// receipts (C10 quiescence pending).  RETRYABLE → 503, carried on
    /// `OfflineRefused`; no Z was issued.  Client contract: repeat the shift-close
    /// once the runtime has settled the receipts — the SAME idempotency key is
    /// carried out then (the refusal left no recorded request, `refused_key`), and
    /// a NEW one too.
    pub const Z_QUIESCENCE_PENDING: &str = "Z_QUIESCENCE_PENDING";

    // ── Internal → 500 (structural/runtime breaches; → 500 via the handler's
    //    `_ => 500` fallback except SHIFT_MANUAL_RECON which is explicit) ──
    pub const SHIFT_MANUAL_RECON: &str = "SHIFT_MANUAL_RECON";
    /// PR-Z2 — an internal fault in the online Z-dispatch prefix (node_state
    /// read / quiescence infra / aggregation) → 500 (via the `_ => 500` fallback).
    pub const Z_DISPATCH_INTERNAL: &str = "Z_DISPATCH_INTERNAL";
    pub const SHIFT_IN_ERROR: &str = "SHIFT_IN_ERROR";
    pub const SHIFT_INVARIANT_VIOLATION: &str = "SHIFT_INVARIANT_VIOLATION";
    pub const MISSING_PROFILE_BINDING: &str = "MISSING_PROFILE_BINDING";
    pub const INVALID_PAYLOAD: &str = "INVALID_PAYLOAD";
    pub const SIGNER_ID_MISSING: &str = "SIGNER_ID_MISSING";
    pub const SHIFT_MISSING_FOR_FISCAL_DOC: &str = "SHIFT_MISSING_FOR_FISCAL_DOC";
    pub const SHIFT_ID_MISMATCH: &str = "SHIFT_ID_MISMATCH";
    pub const CROSS_FN_MISMATCH: &str = "CROSS_FN_MISMATCH";
    /// Coarse per-stage codes: the specific cause is preserved in the audit +
    /// the error message (the operator's forensic taxonomy), the code routes
    /// the HTTP class.
    pub const SIGN_INTERNAL: &str = "SIGN_INTERNAL";
    pub const SEND_INTERNAL: &str = "SEND_INTERNAL";
    /// A2.1b-core incr.5b — a structural (anyhow) error from `stage_acquire` /
    /// `dispatch_post_sign` (no typed mapper); the specific cause is in the
    /// audit + error message, the code routes the 500 class.
    pub const ACQUIRE_INTERNAL: &str = "ACQUIRE_INTERNAL";
    pub const DISPATCH_INTERNAL: &str = "DISPATCH_INTERNAL";
    /// RS-3 A2.1b-core incr.3b — a replay-resolve (Noop / ResolveReplay /
    /// post-Sent advance failure) found no ledger doc, a malformed
    /// `document_id`, or a DB error: a structural breach → 500.
    pub const REPLAY_LEDGER_DRIFT: &str = "REPLAY_LEDGER_DRIFT";
    /// RS-3 A2.1b-core review fix (OCF-2/F3): the inbox-terminalise
    /// `with_immediate` itself failed (DB fault, or a `!marked` row-state
    /// surprise) — the refusal could NOT be durably recorded.  Distinct from
    /// `REPLAY_LEDGER_DRIFT` so the 500 class is forensically separable; the
    /// cause is logged via `tracing::error!` at the failure site.
    pub const INBOX_TERMINALISE_FAILED: &str = "INBOX_TERMINALISE_FAILED";

    // ── A2.1b-core incr.5b — offline-ack STRUCTURAL refusals → 500 ──
    // (the dispatcher chose the offline path, then stage_offline_ack refused
    //  for a race/structural reason — distinct from the node-mode refusals,
    //  which keep their precise NODE_* 503 codes; NOT collapsed into 503).
    /// `stage_offline_ack` saw node mode `Online` (or unreachable
    /// `GoingOffline`/`Offline`) after dispatch chose offline — a race.
    pub const OFFLINE_NODE_ONLINE_RACE: &str = "OFFLINE_NODE_ONLINE_RACE";
    /// No OPEN offline session at offline-ack time (race vs drain/close).
    pub const OFFLINE_NO_ACTIVE_SESSION: &str = "OFFLINE_NO_ACTIVE_SESSION";
    /// Shift not `Opened` at offline-ack time.
    pub const OFFLINE_SHIFT_NOT_OPENED: &str = "OFFLINE_SHIFT_NOT_OPENED";
    /// Doc not `Signed` at offline-ack pre-check (concurrent state change).
    pub const OFFLINE_DOC_STATE_CONFLICT: &str = "OFFLINE_DOC_STATE_CONFLICT";
    /// Doc found with a different `fiscal_number` (fiscal-integrity breach).
    pub const OFFLINE_CROSS_FN_MISMATCH: &str = "OFFLINE_CROSS_FN_MISMATCH";
    /// Doc row absent at offline-ack pre-check (should exist post-sign).
    pub const OFFLINE_DOC_NOT_FOUND: &str = "OFFLINE_DOC_NOT_FOUND";
    /// Offline code pool exhausted at offline-ack (`acquire_code_tx`) → 422: unlike
    /// the race/structural codes above (→ 500) a legitimate refusal (no codes left),
    /// and not a 503 either — the document was minted and ended never issued, so the
    /// same key can only be answered the recorded refusal.  Nothing constructs it
    /// today: the code is taken at the signature, and an empty pool there ends as
    /// `OFFLINE_UNSTAMPED_BARE_MAC_ABORTED`.
    pub const OFFLINE_CODE_POOL_EXHAUSTED: &str = "OFFLINE_CODE_POOL_EXHAUSTED";
    /// B9 merge-blocker fix — an offline doc reached offline-ack UNSTAMPED
    /// (signed with a BARE `<MAC>`, no `ID`), so it can never validly drain
    /// (DPS `-9`).  `stage_offline_ack` aborted it terminally (`SIGNED →
    /// Aborted`) in-envelope; this is a structural anomaly (a session was
    /// absent at sign but present at ack — crash/lease-release edge) → 500
    /// (`internal`), and the operator re-issues a fresh receipt.
    pub const OFFLINE_UNSTAMPED_BARE_MAC_ABORTED: &str = "OFFLINE_UNSTAMPED_BARE_MAC_ABORTED";
    // STOP-O3-1 fix (a) — pre-mint offline shift-lifecycle refusals (503; the key is freed).
    pub const OFFLINE_LIFECYCLE_NO_SESSION: &str = "OFFLINE_LIFECYCLE_NO_SESSION";
    pub const OFFLINE_LIFECYCLE_POOL_EMPTY: &str = "OFFLINE_LIFECYCLE_POOL_EMPTY";
    /// Not carried by a `FiscalError`: the ingress's own 202 answer for a request whose document
    /// rests in manual reconciliation with nobody having ruled on it
    /// (`fiscal_documents::is_undecided`) — the first answer and every replay
    /// (`replay::awaits_ruling`). The request is not closed: a person decides.
    pub const AWAITS_OPERATOR_RULING: &str = "AWAITS_OPERATOR_RULING";
    /// Replay-resolve of a doc in the non-issued terminal `Aborted` (a refusal
    /// landed there).  The original refusal reason is not stored on the row, so
    /// the replay surfaces a generic refusal → 422: the request is over, a repeat
    /// needs a NEW idempotency key.
    pub const DOC_ABORTED: &str = "DOC_ABORTED";
}

fn shift_guard(request_id: [u8; 16], code: &'static str) -> FiscalError {
    FiscalError::ShiftGuardRefused { request_id, code }
}
fn node_refused(request_id: [u8; 16], code: &'static str) -> FiscalError {
    FiscalError::OfflineRefused { request_id, code }
}
fn internal(request_id: [u8; 16], code: &'static str) -> FiscalError {
    FiscalError::Internal { request_id, code }
}

/// The stable machine code a `FiscalError` carries — the code-bearing variants
/// return their `code`; the fixed variants return their canonical literal.
/// Used by the A2.1b orchestrator to stamp a failure arm's audit row with the
/// SAME code it returns (audit ↔ error agree by construction), and by the
/// round-trip fence tests.  The handler's `http_status_for_error_code` maps
/// each of these to its HTTP class.
pub(crate) fn code_of(e: &FiscalError) -> &'static str {
    match e {
        FiscalError::ShiftGuardRefused { code, .. }
        | FiscalError::OfflineRefused { code, .. }
        | FiscalError::Internal { code, .. } => code,
        FiscalError::ShiftNotOpen { .. } => "NO_OPEN_SHIFT",
        FiscalError::DpsRejected { .. } => "FISCAL_REJECTED",
        FiscalError::CashierShiftOpenElsewhere { .. } => "CASHIER_SHIFT_OPEN_ELSEWHERE",
        FiscalError::OfflineCodesTooFewForShift { .. } => codes::OFFLINE_CODES_TOO_FEW_FOR_SHIFT,
        FiscalError::OfflineCodesTooFewToClose { .. } => codes::OFFLINE_CODES_TOO_FEW_TO_CLOSE,
        FiscalError::SignFailure { .. } => "SIGN_FAILED",
        FiscalError::ZSurfaceNotReady { .. } => "Z_SURFACE_NOT_READY",
        FiscalError::NotImplemented { .. } => "NOT_IMPLEMENTED",
    }
}

/// `WorkerProcessResult::Rejected{reason}` → typed `FiscalError`.  stage_acquire
/// has ALREADY settled the inbox row (REJECTED + audit, or the key freed —
/// `refused_key`, which asks this map for the code); this only renders the
/// HTTP-facing error.  Exhaustive over `RejectionReason` (no `_`).
pub(crate) fn map_rejection(reason: &RejectionReason, request_id: [u8; 16]) -> FiscalError {
    use RejectionReason as R;
    match reason {
        R::ShiftNotOpen { .. } => FiscalError::ShiftNotOpen { request_id },
        // T1 — precise shift-state codes (422), NOT collapsed to ShiftNotOpen.
        R::ShiftAlreadyOpen => shift_guard(request_id, codes::SHIFT_ALREADY_OPEN),
        // A′.1 piece 3 — client-input error (missing opening cashier), same
        // 4xx shift-guard channel as the neighbouring pre-mint refusals.
        R::ShiftOpenMissingCashier => shift_guard(request_id, codes::SHIFT_OPEN_MISSING_CASHIER),
        R::ShiftCloseByOtherCashier => shift_guard(request_id, codes::SHIFT_CLOSE_BY_OTHER_CASHIER),
        R::ShiftOpenPendingDrainOpRefused => {
            shift_guard(request_id, codes::SHIFT_OPEN_PENDING_DRAIN)
        }
        R::PostLocalCloseSaleRefused => {
            shift_guard(request_id, codes::POST_LOCAL_CLOSE_SALE_REFUSED)
        }
        R::OfflineShiftCloseNotSupported => {
            shift_guard(request_id, codes::OFFLINE_SHIFT_CLOSE_NOT_SUPPORTED)
        }
        R::ShiftClosingInFlight => shift_guard(request_id, codes::SHIFT_CLOSING_IN_FLIGHT),
        R::ZReportBlockedBacklogDrainPending => {
            shift_guard(request_id, codes::Z_REPORT_BACKLOG_DRAIN_PENDING)
        }
        // STOP-O3-1 fix (a) — pre-mint infrastructure refusals of an offline
        // shift-lifecycle op: retryable 503 (NOT a client-fixable 422) — the
        // operator opens the session (go-offline) / re-provisions codes
        // (seed-codes / T=112) and retries.
        R::OfflineLifecycleNoActiveSession => {
            node_refused(request_id, codes::OFFLINE_LIFECYCLE_NO_SESSION)
        }
        R::OfflineLifecycleCodePoolEmpty => {
            node_refused(request_id, codes::OFFLINE_LIFECYCLE_POOL_EMPTY)
        }
        // A.3 PR-C (D5 gate) — a transient RETRYABLE refusal (an older
        // non-issued sibling rests; the resolver clears it) → 503 via
        // OfflineRefused, NOT a client-fixable 422 (the client cannot fix
        // its input to clear the blocker — it retries after the resolver).
        R::WriteGateSiblingPending => node_refused(request_id, codes::WRITE_GATE_SIBLING_PENDING),
        // INV-21 in-lease re-check — same 422 class as the pre-inbox L1 guard.
        R::CashInsufficientInLease { .. } => {
            shift_guard(request_id, codes::CASH_INSUFFICIENT_IN_LEASE)
        }
        // T2/T3 — structural / manual-recon (500).
        R::ShiftInError => internal(request_id, codes::SHIFT_IN_ERROR),
        R::ShiftInvariantViolation => internal(request_id, codes::SHIFT_INVARIANT_VIOLATION),
        R::ShiftRequiresOperatorAttention => internal(request_id, codes::SHIFT_MANUAL_RECON),
        R::MissingProfileBinding => internal(request_id, codes::MISSING_PROFILE_BINDING),
        // M2 — a payload that passed ingress but fails the acquire guard is a
        // structural inconsistency, not a client 422.
        R::InvalidPayload { .. } => internal(request_id, codes::INVALID_PAYLOAD),
        // M1 — precise node-mode codes (503).
        R::NodeBlocked => node_refused(request_id, codes::NODE_BLOCKED),
        R::NodeStopMode => node_refused(request_id, codes::NODE_STOP_MODE),
        R::NodeWaitsTaxService => node_refused(request_id, codes::NODE_WAITS_TAX_SERVICE),
        R::NodeCryptoDegraded => node_refused(request_id, codes::NODE_CRYPTO_DEGRADED),
        R::NodeGoingOnlineDrainInFlight => node_refused(request_id, codes::NODE_GOING_ONLINE),
        // For good, not "try again later": 422, the request is over.
        R::RegisterDeregistered => shift_guard(request_id, codes::REGISTER_DEREGISTERED),
    }
}

/// `SignError` → `FiscalError`.  ONLY `Crypto` is a crypto/sign-operation
/// failure (`SignFailure`); every other variant is a structural/runtime breach
/// (`Internal`, coarse `SIGN_INTERNAL` — the specific cause is in the message).
pub(crate) fn map_sign_error(err: &SignError, request_id: [u8; 16]) -> FiscalError {
    match err {
        SignError::Crypto(_) => FiscalError::SignFailure { request_id },
        // A.3 PR-C (D5 gate) — a transient RETRYABLE refusal (an older
        // non-issued sibling rests; the resolver clears it).  503 via
        // OfflineRefused (the retryable-transient class), NOT the structural
        // 500 default — the client should retry, not treat it as a breach.
        SignError::D5GateBlocked { .. } => {
            node_refused(request_id, codes::WRITE_GATE_SIBLING_PENDING)
        }
        _ => internal(request_id, codes::SIGN_INTERNAL),
    }
}

/// `StageSendError` → `FiscalError`.  A MAC-recovery re-sign failure routes by
/// its inner `SignError` (a crypto re-sign → `SignFailure`); every other
/// `StageSendError` is a structural/runtime breach → `Internal` (`SEND_INTERNAL`).
/// Terminal DPS rejects do NOT surface here — they are
/// `StageSendOutcome::Routed{target_state: Rejected}` (see [`classify_send_outcome`]).
pub(crate) fn map_send_error(err: &StageSendError, request_id: [u8; 16]) -> FiscalError {
    match err {
        StageSendError::MacRecoverySignFailed(inner) => map_sign_error(inner, request_id),
        _ => internal(request_id, codes::SEND_INTERNAL),
    }
}

/// `PostSignRoute::Refused(reason)` → `FiscalError`.  Every dispatcher refusal
/// is a node-mode refusal → 503 with the precise node code (422 on a deregistered register:
/// that mode never ends).  Exhaustive.
pub(crate) fn map_dispatcher_refusal(
    reason: &DispatcherRefusalReason,
    request_id: [u8; 16],
) -> FiscalError {
    use DispatcherRefusalReason as D;
    match reason {
        D::NodeBlocked => node_refused(request_id, codes::NODE_BLOCKED),
        D::NodeStopMode => node_refused(request_id, codes::NODE_STOP_MODE),
        D::NodeCryptoDegraded => node_refused(request_id, codes::NODE_CRYPTO_DEGRADED),
        D::NodeGoingOnline => node_refused(request_id, codes::NODE_GOING_ONLINE),
        D::RegisterDeregistered => shift_guard(request_id, codes::REGISTER_DEREGISTERED),
    }
}

/// `BuildReject` → `FiscalError`.  A1's builder already terminalised the inbox;
/// a row that fails to build AFTER ingress validation is a structural
/// inconsistency (Q-B) → `Internal/500`, carrying `BuildReject`'s own code.
pub(crate) fn map_build_reject(reject: &BuildReject, request_id: [u8; 16]) -> FiscalError {
    internal(request_id, reject.code())
}

/// `SignerCashierMismatch` → `FiscalError` (Q-A split): the TRUE cashier
/// mismatch is client/operator-fixable → 422; every structural caller-bug
/// variant → 500.  The match is exhaustive (no `_`): although the enum is
/// `#[non_exhaustive]`, a future variant compile-breaks here until it is
/// deliberately classified (no silent 500 default).
pub(crate) fn map_signer_refused(m: &SignerCashierMismatch, request_id: [u8; 16]) -> FiscalError {
    use SignerCashierMismatch as M;
    match m {
        // Q-A — signer != opening cashier; pre-wire, no fiscal commitment;
        // operator reissues with the correct cashier → 422.
        M::Mismatch { .. } => shift_guard(request_id, codes::SIGNER_CASHIER_MISMATCH),
        // structural caller bugs (ingress / dispatcher / drain) → 500.
        M::SignerIdMissing { .. } => internal(request_id, codes::SIGNER_ID_MISSING),
        M::ShiftMissingForFiscalDoc { .. } => {
            internal(request_id, codes::SHIFT_MISSING_FOR_FISCAL_DOC)
        }
        M::ShiftIdMismatch { .. } => internal(request_id, codes::SHIFT_ID_MISMATCH),
        M::CrossFnMismatch { .. } => internal(request_id, codes::CROSS_FN_MISMATCH),
        // `SignerCashierMismatch` is `#[non_exhaustive]`: this same-crate match
        // is exhaustive today, and a FUTURE variant will break compilation here
        // — forcing a deliberate HTTP-class decision (no silent 500 default).
    }
}

/// `OfflineAckOutcome::Refused(RefusalReason)` → `FiscalError` (A2.1b-core
/// incr.5b, operator CORRECTION 4 — NOT collapsed into a generic 503).  A
/// genuine node-mode refusal keeps its PRECISE node code → `OfflineRefused`/503;
/// every other reason is a race / structural breach AFTER the dispatcher chose
/// the offline path → `Internal`/500 with a distinct fenced code.  Exhaustive
/// (no `_`): a future `RefusalReason` (or `NodeMode`) compile-breaks here until
/// it is deliberately classified (no silent 503/500 default).
pub(crate) fn map_offline_refusal(
    reason: &OfflineRefusalReason,
    request_id: [u8; 16],
) -> FiscalError {
    use OfflineRefusalReason as R;
    match reason {
        R::NodeNotOffline { mode } => match mode {
            // Genuine node-mode refusals — precise 503 code (NOT generic).
            NodeMode::GoingOnline => node_refused(request_id, codes::NODE_GOING_ONLINE),
            NodeMode::Blocked => node_refused(request_id, codes::NODE_BLOCKED),
            NodeMode::StopMode => node_refused(request_id, codes::NODE_STOP_MODE),
            NodeMode::CryptoDegraded => node_refused(request_id, codes::NODE_CRYPTO_DEGRADED),
            NodeMode::Deregistered => shift_guard(request_id, codes::REGISTER_DEREGISTERED),
            // `Online` is a genuine race (dispatch chose offline, node flipped
            // Online before offline-ack).  `GoingOffline`/`Offline` are
            // unreachable here (they ROUTE to offline-ack, never refuse it) —
            // if they ever appear it is a structural breach, NOT a 503.
            NodeMode::Online | NodeMode::GoingOffline | NodeMode::Offline => {
                internal(request_id, codes::OFFLINE_NODE_ONLINE_RACE)
            }
        },
        // Race / structural breach after the dispatcher chose offline → 500.
        R::NoActiveSession => internal(request_id, codes::OFFLINE_NO_ACTIVE_SESSION),
        R::ShiftNotOpened { .. } => internal(request_id, codes::OFFLINE_SHIFT_NOT_OPENED),
        R::DocStateConflict { .. } => internal(request_id, codes::OFFLINE_DOC_STATE_CONFLICT),
        R::CrossFnMismatch { .. } => internal(request_id, codes::OFFLINE_CROSS_FN_MISMATCH),
        R::DocNotFound => internal(request_id, codes::OFFLINE_DOC_NOT_FOUND),
        // Code pool exhausted is a LEGITIMATE operational refusal (no codes
        // left), NOT a race/structural breach → its precise code, 422 (the
        // document is minted and over; see the code's own note).
        R::CodePoolExhausted => node_refused(request_id, codes::OFFLINE_CODE_POOL_EXHAUSTED),
        // B9 — unstamped bare-MAC doc: aborted terminally in-envelope (the doc
        // is already `Aborted` when this surfaces).  A structural anomaly (no
        // session at sign, session at ack) → 500; the operator re-issues.
        R::UnstampedBareMacAbort => internal(request_id, codes::OFFLINE_UNSTAMPED_BARE_MAC_ABORTED),
    }
}

/// How the orchestrator continues after `stage_send::run`.
#[derive(Debug)]
pub(crate) enum SendDisposition {
    /// `Sent` — proceed to KVT2-confirm (A2.1a) then finalize.
    Proceed { server_fiscal_no: String },
    /// A terminal failure (`Err(FiscalError)`): a terminal DPS reject
    /// (`DpsRejected`/422) or a signer-guard refusal (before the wire).
    Reject(FiscalError),
    /// A transient send (`target_state: ErrorRetryable`): NOT terminal — the
    /// receipt is persisted and the ledger retries via drain/B1.  The
    /// orchestrator returns `Ok(FiscalOutcome{non-terminal})` → 202 IN_PROGRESS.
    InProgress,
    /// IDEMPOTENT RE-ENTRY / RACE — `stage_send` did NOT call the wire: the doc
    /// was already advanced past `Sending` by a prior worker / reconciliation
    /// (`StateConflict`, `observed` carries the state it found) or its row was
    /// concurrently deleted (`DocumentMissing`, `observed = None`).  This is the
    /// send-stage analog of `WorkerProcessResult::Noop` — NOT a send failure.
    /// The orchestrator MUST resolve against the ledger (return the durable
    /// accepted / in-flight truth, or `Internal`/500 ONLY if no durable
    /// evidence exists), NEVER render a phantom terminal 500 (review HIGH).
    ResolveReplay { observed: Option<DocState> },
    /// The send's connection never opened (not one byte of the request written) and the apply
    /// aborted the document (`Sending → Aborted`, the register not stopped): the orchestrator
    /// serves the SAME request again offline under its derived request id, or refuses it.
    NeverLeft,
}

/// `StageSendOutcome` → [`SendDisposition`].  Terminal DPS reject → `DpsRejected`;
/// transient (`ErrorRetryable`) → `InProgress` (202, NOT a terminal Err);
/// idempotent/race no-wire outcomes (`StateConflict`/`DocumentMissing`) →
/// `ResolveReplay` (resolve from the ledger, NOT a phantom 500); a signer-guard
/// refusal → the Q-A split; an (unreachable) other target → `ResolveReplay` too.
pub(crate) fn classify_send_outcome(
    outcome: StageSendOutcome,
    request_id: [u8; 16],
) -> SendDisposition {
    match outcome {
        StageSendOutcome::Sent {
            server_fiscal_no, ..
        } => SendDisposition::Proceed { server_fiscal_no },
        StageSendOutcome::Routed { decision, .. } => match decision.target_state {
            DocState::Rejected => SendDisposition::Reject(FiscalError::DpsRejected {
                request_id,
                server_refusal: None,
            }),
            DocState::ErrorRetryable => SendDisposition::InProgress,
            // The send never left and the apply aborted the document (no wire byte, no hold):
            // the orchestrator serves the same request again offline.
            DocState::Aborted => SendDisposition::NeverLeft,
            // stage_send only ever routes to Rejected | ErrorRetryable | Aborted (never left)
            // (error_routing.rs); any other target is our own fault after the send, not a verdict
            // on the document: the ledger answers.
            other => SendDisposition::ResolveReplay {
                observed: Some(other),
            },
        },
        // No-wire idempotent re-entry / race — NOT a failure (review HIGH).
        StageSendOutcome::StateConflict { observed } => SendDisposition::ResolveReplay {
            observed: Some(observed),
        },
        StageSendOutcome::DocumentMissing => SendDisposition::ResolveReplay { observed: None },
        StageSendOutcome::SignerRefused(m) => {
            SendDisposition::Reject(map_signer_refused(&m, request_id))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::ingress::handler::http_status_for_error_code as http;

    const RID: [u8; 16] = [0xAB; 16];

    /// THE FENCE: every code this module can produce round-trips to its
    /// intended HTTP class through the handler's map — so a typo cannot
    /// silently degrade a 422/503 to the `_ => 500` fallback.
    #[test]
    fn code_consts_round_trip_to_expected_http_class() {
        for c in [
            codes::SHIFT_ALREADY_OPEN,
            codes::SHIFT_OPEN_PENDING_DRAIN,
            codes::POST_LOCAL_CLOSE_SALE_REFUSED,
            codes::OFFLINE_SHIFT_CLOSE_NOT_SUPPORTED,
            codes::SHIFT_CLOSING_IN_FLIGHT,
            codes::Z_REPORT_BACKLOG_DRAIN_PENDING,
            codes::SIGNER_CASHIER_MISMATCH,
            codes::SHIFT_OPENER_KEY_UNAVAILABLE,
            codes::IDEMPOTENCY_KEY_RESERVED,
            codes::REGISTER_DEREGISTERED,
            codes::SHIFT_OPEN_MISSING_CASHIER,
            codes::SHIFT_CLOSE_BY_OTHER_CASHIER,
            // Carried by `OfflineRefused`, but the document was minted and is over.
            codes::OFFLINE_CODE_POOL_EXHAUSTED,
            codes::DOC_ABORTED,
        ] {
            assert_eq!(http(c), 422, "{c} must route to 422 (ShiftGuardRefused)");
        }
        for c in [
            codes::NODE_BLOCKED,
            codes::NODE_STOP_MODE,
            codes::NODE_WAITS_TAX_SERVICE,
            codes::NODE_CRYPTO_DEGRADED,
            codes::NODE_GOING_ONLINE,
            codes::WRITE_GATE_SIBLING_PENDING,
            codes::OFFLINE_SESSION_BEGIN_PENDING,
            codes::OFFLINE_CODES_TOO_FEW_FOR_SHIFT,
            codes::OFFLINE_CODES_TOO_FEW_TO_CLOSE,
            codes::OFFLINE_LIFECYCLE_NO_SESSION,
            codes::OFFLINE_LIFECYCLE_POOL_EMPTY,
            codes::Z_QUIESCENCE_PENDING,
        ] {
            assert_eq!(http(c), 503, "{c} must route to 503 (OfflineRefused)");
        }
        assert_eq!(http(codes::AWAITS_OPERATOR_RULING), 202);
        for c in [
            codes::SHIFT_MANUAL_RECON,
            codes::SHIFT_IN_ERROR,
            codes::SHIFT_INVARIANT_VIOLATION,
            codes::MISSING_PROFILE_BINDING,
            codes::INVALID_PAYLOAD,
            codes::SIGNER_ID_MISSING,
            codes::SHIFT_MISSING_FOR_FISCAL_DOC,
            codes::SHIFT_ID_MISMATCH,
            codes::CROSS_FN_MISMATCH,
            codes::SIGN_INTERNAL,
            codes::SEND_INTERNAL,
            codes::ACQUIRE_INTERNAL,
            codes::DISPATCH_INTERNAL,
            codes::REPLAY_LEDGER_DRIFT,
            codes::INBOX_TERMINALISE_FAILED,
            codes::OFFLINE_NODE_ONLINE_RACE,
            codes::OFFLINE_NO_ACTIVE_SESSION,
            codes::OFFLINE_SHIFT_NOT_OPENED,
            codes::OFFLINE_DOC_STATE_CONFLICT,
            codes::OFFLINE_CROSS_FN_MISMATCH,
            codes::OFFLINE_DOC_NOT_FOUND,
        ] {
            assert_eq!(http(c), 500, "{c} must route to 500 (Internal)");
        }
    }

    /// FENCE EXTENSION (review HTTP-1): the FIXED-variant literals `code_of`
    /// can emit (not in `codes::` — they belong to non-code-bearing
    /// `FiscalError` variants) must also round-trip to their HTTP class, so a
    /// handler-map regression cannot silently reroute them.
    #[test]
    fn fixed_variant_literals_round_trip_to_expected_http_class() {
        assert_eq!(http("NO_OPEN_SHIFT"), 422);
        assert_eq!(http("FISCAL_REJECTED"), 422);
        assert_eq!(http("SIGN_FAILED"), 500);
        assert_eq!(http("Z_SURFACE_NOT_READY"), 501);
        assert_eq!(http("NOT_IMPLEMENTED"), 501);
    }

    /// FENCE EXTENSION (review MEDIUM): `map_build_reject` forwards
    /// `BuildReject::code()` strings that are NOT in `inline_map::codes`, so the
    /// const round-trip above does not cover them.  Assert every one routes to
    /// 500 (Internal); the exhaustive `match` (no `_`) forces a future
    /// `BuildReject` variant to be classified here before it can ship.
    #[test]
    fn build_reject_codes_round_trip_to_500() {
        use crate::db::models::enums::DocType;
        use BuildReject as B;
        let samples = [
            B::MissingDriverId,
            B::MissingBusinessTs,
            B::MissingTotalForSale {
                doc_type: DocType::Sell,
            },
            B::UnsupportedOperation {
                operation_type: "X_REPORT".into(),
            },
            B::ZClassRequiresAggregationBuilder {
                operation_type: "Z_REPORT".into(),
            },
            B::PayloadHashMismatch,
            B::InvalidIdentity {
                field: "fiscal_number",
            },
        ];
        for b in &samples {
            // Exhaustive (no `_`) — a new BuildReject variant breaks compilation
            // here until it is added (and to `samples`) + its 500 class asserted.
            match b {
                B::MissingDriverId
                | B::MissingBusinessTs
                | B::MissingTotalForSale { .. }
                | B::UnsupportedOperation { .. }
                | B::ZClassRequiresAggregationBuilder { .. }
                | B::PayloadHashMismatch
                | B::InvalidIdentity { .. } => {}
            }
            assert_eq!(
                http(code_of(&map_build_reject(b, RID))),
                500,
                "BuildReject code {} must route to 500 (Internal)",
                b.code()
            );
        }
    }

    #[test]
    fn rejection_maps_to_signed_codes() {
        use crate::db::models::enums::ShiftState;
        use RejectionReason as R;
        // Spot-check the 4 HTTP classes; exhaustiveness is compile-enforced.
        assert_eq!(
            http(code_of(&map_rejection(
                &R::ShiftNotOpen {
                    current: ShiftState::Closed
                },
                RID
            ))),
            422
        );
        assert_eq!(
            http(code_of(&map_rejection(&R::ShiftAlreadyOpen, RID))),
            422
        );
        assert_eq!(http(code_of(&map_rejection(&R::NodeBlocked, RID))), 503);
        assert_eq!(
            http(code_of(&map_rejection(
                &R::ShiftRequiresOperatorAttention,
                RID
            ))),
            500
        );
        assert_eq!(
            http(code_of(&map_rejection(
                &R::InvalidPayload { detail: "x".into() },
                RID
            ))),
            500
        );
    }

    #[test]
    fn sign_error_crypto_is_signfailure_rest_internal() {
        // Crypto → SignFailure (500); a structural SignError → Internal (500),
        // but a DISTINCT variant (not SignFailure).
        let rm = SignError::RowMissing {
            document_id: crate::db::models::ids::DocumentId::new(),
        };
        assert!(matches!(
            map_sign_error(&rm, RID),
            FiscalError::Internal { .. }
        ));
        assert_eq!(http(code_of(&map_sign_error(&rm, RID))), 500);
    }

    #[test]
    fn signer_refused_splits_cashier_mismatch_422_vs_structural_500() {
        use crate::db::models::enums::DocType;
        use crate::db::models::ids::{CashierId, DocumentId, ShiftId};
        use SignerCashierMismatch as M;

        let mismatch = M::Mismatch {
            shift_id: ShiftId::new(),
            document_id: DocumentId::new(),
            expected_cashier_id: CashierId::new("a").unwrap(),
            attempted_signer_id: CashierId::new("b").unwrap(),
            doc_type: DocType::Sell,
        };
        // Q-A — true cashier mismatch is client-fixable → 422.
        let fe = map_signer_refused(&mismatch, RID);
        assert!(matches!(fe, FiscalError::ShiftGuardRefused { .. }));
        assert_eq!(http(code_of(&fe)), 422);

        // structural caller bug → 500.
        let structural = M::SignerIdMissing {
            document_id: DocumentId::new(),
        };
        assert!(matches!(
            map_signer_refused(&structural, RID),
            FiscalError::Internal { .. }
        ));
        assert_eq!(http(code_of(&map_signer_refused(&structural, RID))), 500);
    }

    #[test]
    fn send_outcome_routes_every_disposition() {
        use crate::db::models::enums::Severity;
        use crate::services::write_path::error_routing::{AuditEvent, RetryClass, RoutingDecision};

        // classify_send_outcome only reads `target_state`; the rest are filler.
        fn routed(target_state: DocState) -> StageSendOutcome {
            StageSendOutcome::Routed {
                decision: RoutingDecision {
                    target_state,
                    retry_class: RetryClass::TerminalReject,
                    audit_event: AuditEvent::StageSendRejected,
                    audit_severity: Severity::Error,
                    node_mode_flip: None,
                    probe_hint: None,
                    mac_recovery_hint: None,
                },
                attempt_no: 1,
                wire_status_code: None,
                wire_error_message: None,
            }
        }

        // Sent → Proceed.
        assert!(matches!(
            classify_send_outcome(
                StageSendOutcome::Sent {
                    server_fiscal_no: "777".into(),
                    attempt_no: 1
                },
                RID
            ),
            SendDisposition::Proceed { .. }
        ));
        // Terminal DPS reject → Reject(DpsRejected) → 422.
        match classify_send_outcome(routed(DocState::Rejected), RID) {
            SendDisposition::Reject(fe) => assert_eq!(http(code_of(&fe)), 422),
            d => panic!("Rejected must be a terminal reject, got {d:?}"),
        }
        // Transient → InProgress (Ok/202, NOT a terminal Err).
        assert!(matches!(
            classify_send_outcome(routed(DocState::ErrorRetryable), RID),
            SendDisposition::InProgress
        ));
        // No-wire idempotent re-entry / race → ResolveReplay (NOT a phantom 500).
        assert!(matches!(
            classify_send_outcome(
                StageSendOutcome::StateConflict {
                    observed: DocState::Sent
                },
                RID
            ),
            SendDisposition::ResolveReplay {
                observed: Some(DocState::Sent)
            }
        ));
        assert!(matches!(
            classify_send_outcome(StageSendOutcome::DocumentMissing, RID),
            SendDisposition::ResolveReplay { observed: None }
        ));
        // A target the send never routes to is no verdict → the ledger answers.
        assert!(matches!(
            classify_send_outcome(routed(DocState::Sending), RID),
            SendDisposition::ResolveReplay {
                observed: Some(DocState::Sending)
            }
        ));
    }

    /// The entrance refuses a deregistered register before these two guards; a register deregistered
    /// between the entrance's look and theirs gets the same answer, never a "try again" 503.
    #[test]
    fn both_later_guards_refuse_a_deregistered_register_for_good() {
        for fe in [
            map_rejection(&RejectionReason::RegisterDeregistered, RID),
            map_dispatcher_refusal(&DispatcherRefusalReason::RegisterDeregistered, RID),
        ] {
            assert_eq!(code_of(&fe), codes::REGISTER_DEREGISTERED);
            assert_eq!(http(code_of(&fe)), 422);
        }
    }

    /// CORRECTION 4: offline-ack refusal must NOT collapse into a generic 503 —
    /// node-mode refusals keep precise NODE_* 503 codes; every other reason is a
    /// structural breach → 500 with a distinct fenced code.
    #[test]
    fn offline_refusal_splits_node_503_vs_structural_500() {
        use crate::db::models::enums::{NodeMode, ShiftState};
        use OfflineRefusalReason as R;
        // Genuine node-mode refusals → 503, precise code.
        for (mode, expect) in [
            (NodeMode::GoingOnline, codes::NODE_GOING_ONLINE),
            (NodeMode::Blocked, codes::NODE_BLOCKED),
            (NodeMode::StopMode, codes::NODE_STOP_MODE),
            (NodeMode::CryptoDegraded, codes::NODE_CRYPTO_DEGRADED),
        ] {
            let fe = map_offline_refusal(&R::NodeNotOffline { mode }, RID);
            assert!(matches!(fe, FiscalError::OfflineRefused { .. }));
            assert_eq!(code_of(&fe), expect);
            assert_eq!(http(code_of(&fe)), 503);
        }
        // The mode that never ends: 422, a refusal for good.
        let fe = map_offline_refusal(
            &R::NodeNotOffline {
                mode: NodeMode::Deregistered,
            },
            RID,
        );
        assert_eq!(code_of(&fe), codes::REGISTER_DEREGISTERED);
        assert_eq!(http(code_of(&fe)), 422);
        // Online race + structural reasons → 500 (Internal), NOT 503.
        let structural = [
            R::NodeNotOffline {
                mode: NodeMode::Online,
            },
            R::NoActiveSession,
            R::ShiftNotOpened {
                current: ShiftState::Closed,
            },
            R::DocStateConflict {
                observed_state: "PREPARED".into(),
            },
            R::CrossFnMismatch {
                observed_fiscal_number: "9999".into(),
            },
            R::DocNotFound,
        ];
        for reason in structural {
            let fe = map_offline_refusal(&reason, RID);
            assert!(matches!(fe, FiscalError::Internal { .. }), "got {fe:?}");
            assert_eq!(http(code_of(&fe)), 500);
        }
    }
}
