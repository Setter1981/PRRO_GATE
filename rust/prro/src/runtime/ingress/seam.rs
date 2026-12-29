//! RS-2 piece-3 — the write-path SEAM.
//!
//! The fixed contract between the **ingress handler** (RS-2, piece-4/5)
//! and the future **live write-path worker** (RS-3).  After RS-2 accepts
//! a receipt, converts it (piece-2), and writes the inbox, it hands the
//! persisted [`InboxRow`] to a [`WritePathEntry`] to fiscalize it
//! **inline-synchronously** and return what the handler needs to build
//! the response envelope.
//!
//! Until RS-3 lands, the production binding is [`UnimplementedWritePath`],
//! whose [`fiscalize`](WritePathEntry::fiscalize) ALWAYS returns a typed
//! [`FiscalError::NotImplemented`] — **never a silent success**.  The
//! handler maps that to a non-2xx response (no phantom 200 with an empty
//! `fiscal_id`).
//!
//! **Pure contract.** This module must NOT call `stage_acquire` /
//! `stage_sign` / any write-path stage, nor touch the DB — that wiring is
//! RS-3.  It exists so RS-2 is mergeable and the ingress→write-path
//! boundary is frozen.
//!
//! **Z-quiescence room (review MEDIUM, RS-3 sequencing).** For
//! `ShiftClose` / `ZReport`, RS-3 may perform the ledger Z-aggregation
//! (piece-2b `aggregate_zreport`) INSIDE `fiscalize`, AFTER its
//! quiescence/drain barrier — so the handler need NOT pre-aggregate the Z
//! before the seam.  Keeping the seam input the raw [`InboxRow`] (not a
//! pre-signed payload) preserves that option; the seam is the
//! single-writer entrypoint where the "finalize/drain pending shift docs
//! before the Z aggregates" obligation becomes enforceable.
//!
//! **Identity + amounts come FROM THE PERSISTED ROW (A-H1 / migrations
//! 021+022).** The real RS-3 impl MUST build its `CanonicalFiscalCommand`
//! from [`InboxRow`] ALONE — never the listener/runtime context — so the
//! inline first-pass and a crash-recovery reaper that re-drives a stuck
//! `PROCESSING` row use the SAME source.  The row carries every field
//! `stage_acquire`/`stage_sign` consume: `doc_type` (← `operation_type`),
//! `payload_json` + `payload_sha256_canonical`, `driver_id`,
//! `signed_by_cashier_id`, `business_ts`, `total_sum_kop`.
//!
//! **Null-handling contract (RS-3 MUST enforce BEFORE `stage_acquire`, so a
//! malformed row is rejected/audited, NOT driven into a `PREPARED`
//! `fiscal_documents` row that fails late at signing):**
//!   - `driver_id` — REQUIRED for every processed row.  Missing (a pre-021
//!     legacy row) → a missing driver silently identity-maps tax groups (the
//!     W4-Z2a non-identity hazard); MUST NOT be defaulted.
//!   - `business_ts` — REQUIRED for every processed row.  It is the receipt
//!     timestamp (→ DPS Kyiv-local epoch); missing (a pre-022 legacy row) →
//!     reject, do NOT re-mint a fresh `now()` (that stamps the recovery time,
//!     not the sale time).
//!   - `total_sum_kop` — REQUIRED for SELL / RETURN (the stage_sign sum
//!     cross-check); NULL is valid ONLY for no-total doc types (SHIFT_OPEN /
//!     Z).  A SELL/RETURN row with NULL `total_sum_kop` → reject.
//!   - `signed_by_cashier_id` — optional (a command legitimately has no
//!     cashier); `None` is accepted as-is.

use crate::db::models::enums::DocState;
use crate::db::models::ids::DocumentId;
use crate::db::repositories::ingress_inbox::InboxRow;
use async_trait::async_trait;
use thiserror::Error;

/// What fiscalizing an inbox-accepted receipt produced — enough for the
/// handler to render the response envelope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FiscalOutcome {
    /// Gateway-internal document id, **typed** — this is the INTERNAL
    /// ingress↔RS-3 contract, so it carries the canonical [`DocumentId`]
    /// (not a string).  The piece-4 handler serialises it to a string for
    /// the external `CanonicalResponse`; keeping it typed here stops RS-3
    /// from returning a non-canonical id and stops string formatting from
    /// leaking into the write-path.
    pub document_id: DocumentId,
    /// DPS-assigned fiscal id once known (`server_fiscal_no`).  `None`
    /// for an offline-local-acked receipt that has no DPS id yet (its offline
    /// fiscal number is in [`FiscalOutcome::offline`]).
    pub fiscal_id: Option<String>,
    /// Fiscalization timestamp (ISO-8601) once known.
    pub fiscal_ts: Option<String>,
    /// Durable document state.  Either a terminal SUCCESS (`Ack` /
    /// `OfflineLocalAck` → 200) or an in-flight state (`Sending` / `Sent` /
    /// `Kvt1` / `Kvt2` / `ErrorRetryable` / …) the receipt is persisted at
    /// while being driven to DPS → the handler renders `202 IN_PROGRESS` and
    /// the client polls/replays for the terminal answer.  Or
    /// `RequiresManualReconciliation`, ONLY of a document nobody ruled on
    /// (`fiscal_documents::is_undecided`): not a failure — the handler answers
    /// `202 AWAITS_OPERATOR_RULING`, or, for a receipt issued offline
    /// (`offline` is `Some`), the accepted answer it already gave.  A terminal
    /// FAILURE state never arrives here — those are `Err(FiscalError)`.
    pub document_state: DocState,
    /// Q4 — raw Z-report XML for WebCheck, produced at RS-3's
    /// sign/build-artifact boundary.  PASSTHROUGH only: RS-2 never builds
    /// it, so it is `None` for every non-Z doc and for all docs pre-RS-3.
    pub report_xml: Option<String>,
    /// `Some` when the receipt was issued OFFLINE: how it is identified (its offline fiscal
    /// number and its own business time).  `fiscal_id` / `fiscal_ts` above stay the tax
    /// service's id and confirmation time; the answer to the client composes the two
    /// ([`receipt_identity`](super::dto::receipt_identity)).  `None` for an online receipt.
    pub offline: Option<OfflineIssue>,
}

/// How a receipt issued OFFLINE is identified — the same before and after the drain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OfflineIssue {
    /// Its offline fiscal number: the code the tax service issued in advance
    /// (`fiscal_documents.offline_dps_code`), the `<MAC ID='…'>` of the signed document and the
    /// `id_offline` it is sent with — the number the receipt is printed with.  `None` only when
    /// the row carries none (a legacy row; the write path stamps it at sign).
    pub fiscal_no: Option<String>,
    /// Its own business time (`fiscal_documents.business_ts`): there is no tax-service
    /// confirmation when it is issued.
    pub issued_at: Option<String>,
}

impl OfflineIssue {
    /// The offline identity of a ledger row; `None` for a receipt issued online.
    pub fn from_ledger(
        o: &crate::db::repositories::fiscal_documents::TerminalOutcome,
    ) -> Option<Self> {
        o.issued_offline.then(|| Self {
            fiscal_no: o.offline_code.clone(),
            issued_at: Some(o.business_ts.clone()),
        })
    }
}

/// The tax service's own refusal of a document, for the caller (a refused online
/// `SHIFT_OPEN`).  `detail` is `tax service code <code>: <text>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerRefusal {
    pub detail: String,
    /// The refusal is "this key opens a shift on another device fn <N>" — the cashier's
    /// shift is open on another register (`docs/dps_protocol/262576_(1).md:39`, `:127`).
    pub shift_open_elsewhere: bool,
    /// That other register's fiscal number, when the text names it.
    pub other_fiscal_number: Option<String>,
}

/// Why fiscalization could not complete.  Every variant carries enough
/// context (at minimum the `request_id`) for the handler to build a
/// typed, non-2xx error envelope WITHOUT losing the request identity.
///
/// CONTRACT (the highest-consequence RS-3 decision): `FiscalError` is the
/// DETERMINISTIC-refusal channel ONLY.  A transport / ambiguous DPS failure
/// that auto-offlines is a SUCCESS, not an error — it returns
/// `Ok(FiscalOutcome { document_state: OfflineLocalAck, fiscal_id: None, … })`
/// (200 + OFFLINE_LOCAL_ACK), NEVER `Err`.  A still-in-flight send is also a
/// success (`Ok` with a non-terminal `document_state` → 202 IN_PROGRESS), and so
/// is a document waiting for a person's ruling (`Ok` with
/// `RequiresManualReconciliation` → 202 AWAITS_OPERATOR_RULING).
/// Only a hard, TERMINAL refusal (shift-not-open, sign failure, DPS reject,
/// offline-refused) is `Err`.  `replay.rs` encodes the same asymmetry
/// (OfflineLocalAck is an ACCEPTED replay state; OfflineRefusal is Failed) —
/// keep the two in lock-step.
#[derive(Debug, Error)]
pub enum FiscalError {
    /// RS-3 is not yet wired — the entrypoint is [`UnimplementedWritePath`].
    /// The handler MUST map this to a non-2xx (e.g. 501/503), NEVER a 2xx
    /// success.  Carries `request_id` so the response can still reference
    /// the submitted command.
    #[error("write-path not yet implemented (RS-3 pending); request_id={request_id:02x?}")]
    NotImplemented { request_id: [u8; 16] },

    /// A deterministic GUARD refusal: the receipt needs an open shift and
    /// the FN has none.  → `422 NO_OPEN_SHIFT`.  No `fiscal_documents` row is
    /// minted (guard-refused receipts are audited, not ledgered); the inbox
    /// row is owned by `fiscalize` (already PROCESSING), NOT released by the
    /// handler.
    #[error("no open shift for the fiscal number; request_id={request_id:02x?}")]
    ShiftNotOpen { request_id: [u8; 16] },

    /// Signing the receipt failed at the crypto boundary — an actual
    /// sign-operation failure, NOT a CRYPTO_DEGRADED node-mode transition.
    /// A gateway-side fault → `500 SIGN_FAILED`.
    #[error("signing the receipt failed; request_id={request_id:02x?}")]
    SignFailure { request_id: [u8; 16] },

    /// DPS TERMINALLY rejected the receipt — a hard reject, NOT a transient
    /// or ambiguous send (those auto-offline as `Ok(OfflineLocalAck)` or stay
    /// in-flight as `Ok(202)`).  → `422 FISCAL_REJECTED`.  Whatever durable
    /// record the reject leaves (audit per the persistence pin, and/or a
    /// terminal ledger row) is written by `fiscalize`; the handler must NOT
    /// release the inbox row.  `server_refusal` carries the tax service's own
    /// code and text when the refusal is answered first-pass for a document whose
    /// caller must see them (a refused online `SHIFT_OPEN`); `None` keeps the
    /// plain answer (a refused SELL / RETURN, a replay).
    #[error("DPS rejected the receipt; request_id={request_id:02x?}")]
    DpsRejected {
        request_id: [u8; 16],
        server_refusal: Option<ServerRefusal>,
    },

    /// An OFFLINE `SHIFT_OPEN` refused locally, row-less, before anything is minted: the
    /// cashier's shift is open on another register of this gateway (`other_fiscal_number`).
    /// Online the tax service decides (its `-2` refusal is `DpsRejected`); offline it would
    /// refuse only at the drain.  → `422 CASHIER_SHIFT_OPEN_ELSEWHERE`, the number in the
    /// answer's own field.
    #[error(
        "cashier's shift is open on register {other_fiscal_number}; request_id={request_id:02x?}"
    )]
    CashierShiftOpenElsewhere {
        request_id: [u8; 16],
        other_fiscal_number: String,
    },

    /// The node mode refuses fiscalization (a hard, deterministic refusal,
    /// distinct from a normal auto-offline which is success).  → `503` carrying
    /// the PRECISE node-mode `code` (RS-3 A2 M1): `NODE_BLOCKED` / `NODE_STOP_MODE`
    /// (operator-action required) vs `NODE_WAITS_TAX_SERVICE` (stopped only until the tax
    /// service answers — retry later) vs `NODE_GOING_ONLINE` (transient — retry after
    /// the return-online drain) vs `NODE_CRYPTO_DEGRADED` — these are distinct
    /// operational states with distinct shim/retry logic, so the external
    /// `error_code` is precise (not a single `OFFLINE_REFUSED` bucket), while
    /// the 503 HTTP class is shared.
    #[error("node refused fiscalization ({code}); request_id={request_id:02x?}")]
    OfflineRefused {
        request_id: [u8; 16],
        code: &'static str,
    },

    /// An OFFLINE `SHIFT_OPEN` refused locally, row-less, before anything is minted (operator's
    /// decision 2 of 2026-12-20): after the open takes its own offline code — and the session
    /// BEGIN one, when the BEGIN is not issued yet — the register would not hold the codes the
    /// shift's close needs: its Z's, and the BEGIN's of a next session. The close reserve every
    /// offline document inside a shift is held to
    /// (`inline::enforce_offline_close_reserve`), with the same notion of a usable code.
    /// `free_codes` — the usable codes the register holds; `codes_needed` — what the open needs.
    /// → `503 OFFLINE_CODES_TOO_FEW_FOR_SHIFT`, retryable like `OFFLINE_CODE_RESERVE_HELD`: the
    /// refusal frees the request's key, and once codes arrive the same request is carried out.
    #[error(
        "offline shift open refused: {free_codes} offline codes held, {codes_needed} needed; \
         request_id={request_id:02x?}"
    )]
    OfflineCodesTooFewForShift {
        request_id: [u8; 16],
        free_codes: i64,
        codes_needed: i64,
    },

    /// An OFFLINE `Z_REPORT` / `SHIFT_CLOSE` refused locally, row-less, before anything is minted
    /// (bd `PRRO_GATE-03el`): it would be its offline session's first document, and the register
    /// does not hold both codes that takes — the session BEGIN's and its own
    /// (`inline::ensure_offline_session_begin`). → `503 OFFLINE_CODES_TOO_FEW_TO_CLOSE`,
    /// retryable: the refusal frees the request's key, and the same request is carried out once
    /// the link is back or codes arrive.
    #[error(
        "offline shift close refused: {free_codes} offline codes held, {codes_needed} needed; \
         request_id={request_id:02x?}"
    )]
    OfflineCodesTooFewToClose {
        request_id: [u8; 16],
        free_codes: i64,
        codes_needed: i64,
    },

    /// RS-3 A2 (A1Z gate): a live Z (`Z_REPORT` / `SHIFT_CLOSE`) was submitted
    /// while the full Z fiscalization surface is not yet implemented
    /// (`z_builder::FULL_Z_SURFACE_READY == false`, until W4-Z2 completes the
    /// TXS/IO/EPZ surface).  A2's Z dispatch calls `ensure_full_z_surface_ready()`
    /// FIRST and, on `Err`, takes the lease + audits + terminalises the inbox
    /// row (REJECTED) and returns this — fail-closed, NO `fiscal_documents` row.
    /// → `501 Z_SURFACE_NOT_READY` (capability-not-yet-implemented, distinct
    /// from the whole-seam `NOT_IMPLEMENTED`; NOT a transient 503).  CONSEQUENCE
    /// (operator-pinned): the REJECTED inbox row means the SAME `idempotency_key`
    /// will NOT auto-fiscalize after W4-Z2 — the client must submit a NEW key.
    #[error("live Z fiscalization surface not yet ready; request_id={request_id:02x?}")]
    ZSurfaceNotReady { request_id: [u8; 16] },

    /// RS-3 A2 (T1 + Q-A) — a write-path GUARD refused the op for a
    /// client/operator-fixable reason DISTINCT from "no open shift": a
    /// shift-state guard (shift already open, op refused while a
    /// pending-drain/close is in flight, sale after a local close, offline
    /// Z-close unsupported, Z blocked on backlog drain) OR the signer guard's
    /// true cashier mismatch (`SIGNER_CASHIER_MISMATCH`, Q-A — reissue with the
    /// correct cashier).  → `422` carrying the SPECIFIC stable `code` (e.g.
    /// `SHIFT_ALREADY_OPEN`) — these states are distinct for the operator + the
    /// shim/retry logic, so they are NOT collapsed into `ShiftNotOpen`.  The
    /// guard already terminalised the inbox (REJECTED + audit); this only
    /// carries the HTTP code.  (Codes are produced ONLY by `inline_map::codes`,
    /// which round-trip-tests them to this 422 class.)
    #[error("shift guard refused ({code}); request_id={request_id:02x?}")]
    ShiftGuardRefused {
        request_id: [u8; 16],
        code: &'static str,
    },

    /// RS-3 A2 (T2/T3) — a structural / runtime breach that is NOT a
    /// crypto-sign failure (which stays [`SignFailure`]): a `SignError` other
    /// than `Crypto`, a `StageSendError`, a missing profile binding, a shift
    /// invariant violation, or `ShiftRequiresOperatorAttention` (manual-recon,
    /// `code = SHIFT_MANUAL_RECON`).  → `500` carrying the specific stable
    /// `code` (forensic taxonomy preserved without inventing one variant per
    /// fault).  The client cannot fix any of these by re-POSTing; the operator
    /// semantics live in the `code` + the forensic audit.
    #[error("internal write-path breach ({code}); request_id={request_id:02x?}")]
    Internal {
        request_id: [u8; 16],
        code: &'static str,
    },
}

/// The inline-synchronous write-path entrypoint.  RS-2's handler calls
/// [`fiscalize`](Self::fiscalize) with the persisted inbox row; RS-3's
/// real impl drives the write-path (`stage_acquire → sign →
/// dispatch/send` or offline-local-ack) behind the single-writer lease.
///
/// CONCURRENCY (RS-3 caller obligation): the inline handler does NOT
/// serialize per-FN — `fiscalize` MAY be invoked concurrently for distinct
/// receipts of the SAME `fiscal_number` (axum runs each POST in its own
/// task; the inbox `insert` only serializes the same idempotency key).  The
/// implementation MUST establish the per-FN single-writer lease itself
/// (invariant #2; `acquire_lease` CAS NEW→PROCESSING).  It also owns the
/// stale-`PROCESSING` reaper that re-drives a row leased-then-crashed (which
/// reads its identity from the row — see [`InboxRow`] A-H1).  The
/// `operation_type` on the row is the Z-vs-non-Z discriminator: for
/// `Z_REPORT` / `SHIFT_CLOSE` the `payload_json` is WIRE intent (aggregate
/// behind the drain barrier); for all others it is signer-ready.
///
/// INBOX-LIFECYCLE OBLIGATION (the handler relies on this and CANNOT verify
/// it from its stale `Created(row)` snapshot): returning ANY non-`NotImplemented`
/// [`FiscalError`] variant MUST NOT leave the inbox row `NEW`. A refusal either
/// TERMINALISES the row (a terminal inbox status with its audit row — e.g. a DPS
/// reject, shift-not-open, a shift-guard refusal: the persistence pin forbids a
/// `fiscal_documents` row for a rejection) or RELEASES it (deletes the still-`NEW`
/// row, guarded `WHERE status = 'NEW'`, with an audit row) when it created nothing
/// and recorded nothing under the request's key, so the same request sent again is
/// a first request (PRRO_GATE-91d; the production binding does this at ONE place,
/// `inline_binding::InlineWritePath::fiscalize_attached` →
/// `inline::release_refused_request`; a "try again later" refusal — answered 503 — that
/// is decided under the lease deletes the row in its own transaction,
/// `write_path::refused_key`). The handler itself releases only for `NotImplemented`. A row left `NEW` would answer a retry of that key
/// `202 IN_PROGRESS` until the inbox reaper turned it into `INBOX_REJECTED`
/// (`replay.rs`, `inbox_reaper.rs`).
#[async_trait]
pub trait WritePathEntry: Send + Sync {
    /// Fiscalize an inbox-accepted receipt.  Returns the outcome the
    /// handler renders, or a typed error — **never a silent success on
    /// failure**.
    async fn fiscalize(&self, row: &InboxRow) -> Result<FiscalOutcome, FiscalError>;
}

/// The pre-RS-3 production binding: every call fails closed with
/// [`FiscalError::NotImplemented`].  It can NEVER return `Ok` — a missing
/// write-path must surface as a non-2xx, not a phantom success.
pub struct UnimplementedWritePath;

#[async_trait]
impl WritePathEntry for UnimplementedWritePath {
    async fn fiscalize(&self, row: &InboxRow) -> Result<FiscalOutcome, FiscalError> {
        Err(FiscalError::NotImplemented {
            request_id: row.request_id,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::models::enums::Protocol;

    fn sample_row(request_id: [u8; 16]) -> InboxRow {
        InboxRow {
            request_id,
            fiscal_number: "4000000001".to_string(),
            protocol: Protocol::Rest,
            operation_type: "SELL".to_string(),
            idempotency_key: "k".to_string(),
            status: "NEW".to_string(),
            payload_json: "{}".to_string(),
            payload_sha256_canonical: [0u8; 32],
            correlation_id: None,
            received_at: "2026-06-06T00:00:00Z".to_string(),
            signed_by_cashier_id: Some("csh-007".to_string()),
            driver_id: Some("drv-1".to_string()),
            business_ts: Some("2026-06-06T00:00:00Z".to_string()),
            total_sum_kop: Some(2500),
        }
    }

    /// Acceptance: the pre-RS-3 path can NEVER return a successful
    /// fiscalization, and the error preserves `request_id` for the
    /// response envelope.
    #[tokio::test]
    async fn unimplemented_fails_closed_never_success() {
        let req = [7u8; 16];
        let res = UnimplementedWritePath.fiscalize(&sample_row(req)).await;
        assert!(
            res.is_err(),
            "pre-RS-3 write-path must never return Ok (no phantom success)"
        );
        match res {
            Err(FiscalError::NotImplemented { request_id }) => assert_eq!(
                request_id, req,
                "request_id must survive into the seam error for the response envelope"
            ),
            other => panic!("expected NotImplemented, got {other:?}"),
        }
    }

    /// Acceptance: the outcome can express fiscal_id, document_state, and
    /// the optional Q4 report_xml passthrough.
    #[test]
    fn outcome_expresses_fiscal_id_state_and_report_xml() {
        let o = FiscalOutcome {
            document_id: DocumentId::from_bytes([1u8; 16]),
            fiscal_id: Some("12345".to_string()),
            fiscal_ts: Some("2026-06-06T00:00:00Z".to_string()),
            document_state: DocState::Ack,
            report_xml: Some("<ZREP/>".to_string()),
            offline: None,
        };
        assert_eq!(o.fiscal_id.as_deref(), Some("12345"));
        assert_eq!(o.document_state, DocState::Ack);
        assert_eq!(o.report_xml.as_deref(), Some("<ZREP/>"));
    }
}
