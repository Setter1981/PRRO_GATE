//! Stage 1+2 — acquire+validate+guard.
//!
//! Per W0-1 §3.1–§3.2 + ADR-M3-A1 (lnd sequencer) + ADR-M3-A5
//! (Pattern A — pure DB stage) + ADR-M3-A7 (App::boot interaction).
//!
//! One `with_immediate` envelope per request.  All operations inside
//! the lock are pure DB — no `CryptoProvider`, no `DpsChannel`, no
//! `spawn_blocking` (W3 static scan + runtime guard enforce this).

use std::collections::BTreeMap;

use anyhow::Context;

use crate::db::models::enums::{DocType, FiscalMode, NodeMode, Severity, ShiftState};
use crate::db::models::ids::{DocumentId, RequestId, ShiftId};
use crate::db::repositories::{
    audit_log,
    excise_stamp_marks::{self, DocumentMarkKind, HeldBy, PayloadStamps},
    fiscal_documents::{self as fd, NewDocument},
    ingress_inbox, node_state, offline_sessions, shifts,
};
use crate::db::tx::with_immediate;
use crate::services::registration_check;
use crate::services::shift::transition;
use crate::services::stopped_register;
use serde_json::{json, Value};
use sqlx::SqlitePool;

use super::inline_map::{code_of, map_rejection};
use super::refused_key::{self, TryAgainKey};
use super::tax_summary::TaxResolutionSnapshot;
use super::types::{
    hex_encode_lower, CanonicalFiscalCommand, Channel, RejectionReason, UnconfirmedReceipt,
    WorkerContext, WorkerProcessResult,
};

/// Public stage-1 entry.  Opens one `with_immediate` envelope and
/// runs the lease + guard + lnd-allocate + INSERT PREPARED + audit
/// sequence atomically.  See module-level docs for ADR anchors.
///
/// Note: "lease" in this module means the inbox-row lease taken by
/// `ingress_inbox::acquire_lease`, which is keyed on `request_id`.
/// It is **not** an FN-scope lock — see ADR-M3-A10 for the M3a
/// single-writer-per-FN invariant and its current enforcement
/// mechanism (global-single-writer + `BEGIN IMMEDIATE`).
///
/// Invariants:
/// - On `Proceed`: lease=PROCESSING, lnd advanced, fiscal_documents
///   row PREPARED, audit `doc_prepared` appended.  All committed
///   together.
/// - On `Resumed`: lease=PROCESSING, NO lnd advance, NO new fiscal_
///   documents row (existing pending row reused), audit
///   `resume_detected` appended.
/// - On `Noop`: NO state mutation; tx commits an empty diff.
/// - On `Rejected`: ingress_inbox.status=REJECTED + audit row
///   appended.  NO fiscal_documents row, NO lnd advance.  ([`run_with`]
///   may free the key of a "try again later" refusal instead.)
///
/// [`run_with`] for a request that is no Z let through over unconfirmed receipts and keeps its row
/// when refused.
pub async fn run(
    pool: &SqlitePool,
    pool_secure: &SqlitePool,
    driver_id: &str,
    request_id: [u8; 16],
    command: CanonicalFiscalCommand,
) -> anyhow::Result<WorkerProcessResult> {
    run_with(
        pool,
        pool_secure,
        driver_id,
        request_id,
        command,
        TryAgainKey::Recorded,
        Vec::new(),
    )
    .await
}

/// [`run`] with what only the write path's own caller (`inline::run_staged`) knows.
///
/// `try_again_key`: what a refusal "try again later" does with the request's row
/// ([`refused_key`]); with `Freed` such a `Rejected` leaves NO inbox row, only audit rows.
///
/// `over_unconfirmed`: the receipts the Z gate let this Z through over (`z_builder::z_gate`;
/// empty for anything else). Written as ONE Warning row [`Z_OVER_UNCONFIRMED_DOCUMENT_EVENT`] in
/// the transaction that mints the Z: no Z of that kind without the row, no row without the Z.
pub async fn run_with(
    pool: &SqlitePool,
    pool_secure: &SqlitePool,
    driver_id: &str,
    request_id: [u8; 16],
    command: CanonicalFiscalCommand,
    try_again_key: TryAgainKey,
    over_unconfirmed: Vec<UnconfirmedReceipt>,
) -> anyhow::Result<WorkerProcessResult> {
    // W4-Z2a piece 6b.3 — secure-pool hoist.  Load tax_snapshot
    // BEFORE opening the main with_immediate envelope to avoid
    // holding BEGIN IMMEDIATE during a cross-DB read (INV-1 spirit:
    // minimise non-essential work inside the write tx).
    //
    // Pre-tx peek for `fiscal_number` is advisory (read-only, no
    // CAS).  If the inbox has no NEW row → short-circuit Noop
    // without opening main tx.  Otherwise load snapshot from
    // pool_secure and proceed; the lease CAS inside the tx
    // re-checks NEW state — race-OK (we discard an unused snapshot
    // by simply not inserting it).
    let peeked_fn_id =
        match ingress_inbox::peek_fiscal_number_by_request_id(pool, &request_id).await? {
            Some(fn_id) => fn_id,
            None => return Ok(WorkerProcessResult::Noop),
        };
    // The same one read gives the register's tax letters (every group, deactivated ones
    // included) for the document's header snapshot (migration 056): a document's rates and
    // letters are of one moment, and nothing of the secure database is read inside the write
    // transaction. A tax group no document can carry fails here only a document that uses it.
    let (tax_snapshot, tax_letters) = crate::runtime::tax_snapshot::load_for_document(
        pool_secure,
        &peeked_fn_id,
        driver_id,
        &command.payload_json,
    )
    .await?;

    // W4-Z2a piece 15 (review round 2 M2 close) — Resume snapshot
    // reload hoist.  If a pending fiscal_documents row exists for
    // this request_id with a persisted snapshot_id, pre-load the
    // snapshot via pool-bound get_by_id (sha256 + V1 verify) HERE,
    // OUTSIDE the main with_immediate envelope.  On failure:
    // emit a pool-bound committed audit `c-acquire-snapshot-
    // reload-failed` (Critical) AND return Rejected — never enter
    // the lease tx.  Pattern mirrors boot_phase piece 13 reload
    // semantic.
    //
    // Why hoist instead of inline get_by_id_tx: the inline pattern
    // (piece 14b) rolled back the entire with_immediate envelope
    // including the resume_detected audit on reload failure,
    // losing the forensic event.  Pool-bound peek + load + audit
    // commits the forensic event independently of the lease tx.
    //
    // Race semantics: pool peek is advisory.  Between this peek
    // and the inside-tx `get_pending_by_request_id_tx`, the doc
    // may transition to terminal.  If tx-time check finds no
    // pending row, the pre-loaded snapshot is silently discarded
    // (no harm).  Tx-time check remains authoritative.
    let request_id_typed = RequestId::from_bytes(request_id);
    let resume_preload =
        crate::db::repositories::fiscal_documents::peek_pending_doc_id_and_snapshot_id_by_request_id(
            pool, &request_id_typed,
        )
        .await?;
    let preloaded_resume_snapshot: Option<(DocumentId, Option<TaxResolutionSnapshot>)> =
        match resume_preload {
            Some((doc_id, Some(snapshot_id))) => {
                match crate::db::repositories::signing_config_snapshots::get_by_id(
                    pool,
                    snapshot_id,
                )
                .await
                {
                    Ok(snapshot) => Some((doc_id, Some(snapshot))),
                    Err(e) => {
                        // Forensic Critical audit + inbox REJECTED-if-NEW
                        // committed in a SEPARATE small with_immediate
                        // (not the lease tx — that one is never opened).
                        //
                        // Piece 16 (round 3 R1 H1 close): uses GUARDED
                        // variant `mark_rejected_if_new_tx` so a race-
                        // lost case (another worker grabbed the lease
                        // between our pool peek and this reject tx)
                        // does NOT silently rewrite a `PROCESSING` /
                        // `DONE` / `REJECTED` status.  rows_affected=0
                        // → race lost → Noop.
                        //
                        // Piece 17 (round 4 C close): forensic audit
                        // `C_ACQUIRE_SNAPSHOT_RELOAD_FAILED` commits
                        // ONLY when was_new=true (we won the race).
                        // Losing workers commit no audit — thundering-
                        // herd spam guard.  Winner's audit is the
                        // single forensic record per deterministic
                        // reload-failure incident.
                        //
                        // Piece 16 L3 close: forensic payload via
                        // serde_json::json! — guarantees valid JSON
                        // even if `e.to_string()` contains quotes /
                        // control chars (DeserializeFailed / sqlx Db
                        // chains can carry such bytes).
                        let forensic_payload = serde_json::json!({
                            "request_id": hex_encode(&request_id),
                            "snapshot_id": snapshot_id,
                            "error": e.to_string(),
                        })
                        .to_string();
                        let was_new = with_immediate(pool, move |tx| {
                            let forensic_payload = forensic_payload.clone();
                            Box::pin(async move {
                                let was_new =
                                    ingress_inbox::mark_rejected_if_new_tx(tx, &request_id).await?;
                                // Piece 17 (round-4 C close): only the
                                // winning worker (was_new=true) commits
                                // the forensic event.  Under thundering
                                // herd (dispatcher waking N workers for
                                // the same stuck request_id), the
                                // losing N-1 workers would otherwise
                                // emit duplicate Critical audits for a
                                // single deterministic reload failure —
                                // alert spam without forensic signal.
                                // First-writer-wins serialisation via
                                // BEGIN IMMEDIATE makes "winner" well-
                                // defined.
                                if was_new {
                                    audit_log::append_tx(
                                        tx,
                                        "fiscal_document",
                                        &format!("{doc_id:?}"),
                                        "C_ACQUIRE_SNAPSHOT_RELOAD_FAILED",
                                        Severity::Critical,
                                        None,
                                        Some(&forensic_payload),
                                    )
                                    .await?;
                                }
                                Ok::<_, anyhow::Error>(was_new)
                            })
                        })
                        .await?;
                        if was_new {
                            return Ok(WorkerProcessResult::Rejected {
                                reason: RejectionReason::InvalidPayload {
                                    detail: "acquire_snapshot_reload_failed".into(),
                                },
                            });
                        }
                        // Race lost — another worker has the lease or
                        // the inbox row already left NEW.  No state
                        // mutation; no audit (the winning worker
                        // already committed the c-acquire-snapshot-
                        // reload-failed forensic event under piece 17
                        // C).  Same semantic as `acquire_lease` miss.
                        return Ok(WorkerProcessResult::Noop);
                    }
                }
            }
            Some((doc_id, None)) => Some((doc_id, None)),
            None => None,
        };

    // L0 opening anchor — derive BEFORE the write-tx (invariant #1: pure pool read,
    // no network/crypto).  Only needed for SHIFT_OPEN; unused for all other doc-types.
    // `opening_for_new_shift` applies the register's cash mode (migration 052): RESET
    // (the default) → 0; CARRY → the most-recently-closed shift's `cash_balance_kop`
    // (persisted as closing balance at that shift-close; 0 for the first shift) — or, when the
    // current shift is closing in the offline drain (the detaching open),
    // THAT shift's drawer (operator's decision 1 of 2026-12-20).  The mode is recorded
    // on the new shift with the opening (online and offline arms below).  The read is outside
    // the transaction; it cannot go stale before it: the request holds the register's write
    // lease (`App::acquire_fn_gate`, invariant #2), the drain that could close the shift runs
    // only in GOING_ONLINE (refused at Step 3a, which re-reads the mode inside the
    // transaction), and the detaching open re-checks the closing row inside it (Step 5′ and
    // `create_shift_beside_closing_tx`'s CAS on the projection) — a moved shift is refused.
    let (opening_cash_kop, opening_cash_mode) = if command.doc_type == DocType::ShiftOpen {
        crate::services::cash_ledger::opening_for_new_shift(pool, &peeked_fn_id).await?
    } else {
        (
            0,
            crate::db::repositories::cash_carry_settings::CashCarryMode::DEFAULT,
        )
    };

    // S1 — the excise stamp ledger (operator decisions 2026-12-16, migration 055): the stamps a
    // SALE / RETURN carries, read from its converted payload HERE, before the write transaction
    // (pure parsing, invariant #1). What cannot be read is recorded below with a CRITICAL audit
    // row; it never refuses or fails the receipt — S1 only records and observes.
    let excise_kind = DocumentMarkKind::for_doc_type(command.doc_type);
    let excise_stamps = match excise_kind {
        Some(_) => excise_stamp_marks::stamps_of_payload(&command.payload_json),
        None => PayloadStamps::default(),
    };

    let driver_id_owned = driver_id.to_string();
    let peeked_fn_id_owned = peeked_fn_id.clone();
    let tax_snapshot_for_tx = tax_snapshot.clone();
    let preloaded_resume_for_tx = preloaded_resume_snapshot.clone();

    with_immediate(pool, move |tx| {
        let driver_id = driver_id_owned.clone();
        let peeked_fn_id = peeked_fn_id_owned.clone();
        let tax_snapshot = tax_snapshot_for_tx.clone();
        let preloaded_resume = preloaded_resume_for_tx.clone();
        let excise_stamps = excise_stamps.clone();
        let over_unconfirmed = over_unconfirmed.clone();
        Box::pin(async move {
            // [Step 1] Acquire lease — CAS NEW → PROCESSING.
            let inbox = match ingress_inbox::acquire_lease(tx, &request_id).await? {
                Some(row) => row,
                None => return Ok(WorkerProcessResult::Noop),
            };
            let fn_id = inbox.fiscal_number.clone();

            // [Step 1a] W4-Z2a piece 6b.3 — defensive assertion that
            //           the pre-tx peek read the same fiscal_number as
            //           the leased inbox row.  Unreachable under
            //           inbox PK invariant (request_id is unique),
            //           but fails loud on regression (e.g., if a
            //           future change ever lets request_id be reused
            //           across FNs).  The snapshot was loaded against
            //           `peeked_fn_id` — using it for a different fn
            //           would persist the wrong tax-config pinning.
            if inbox.fiscal_number != peeked_fn_id {
                anyhow::bail!(
                    "stage_acquire invariant: peeked fn={} but leased inbox fn={} for request_id={}",
                    peeked_fn_id, inbox.fiscal_number, hex_encode(&request_id),
                );
            }

            // W4-Z2a piece 6b-self-review Important #1 — snapshot
            // insert MOVED to immediately before Step 8 INSERT PREPARED
            // (after Step 6 Resume-detect and Step 6b terminal-detect
            // both returned early).  Net effect: snapshot row is
            // persisted ONLY on the Proceed path.  Resume / Reject /
            // Terminal paths no longer commit forensic orphan rows.

            // [Step 1b] Command-vs-inbox cross-check.  The leased inbox row
            //           carries the WIRE `payload_sha256_canonical` +
            //           `operation_type` persisted by ingress; the in-process
            //           `command` MUST have been built FROM this row.  RS-3
            //           A1Z (D5): compare the command's SOURCE hash (the
            //           wire-intent hash) — NOT its `payload_sha256_canonical`,
            //           which for a Z doc is the hash of the AGGREGATED body
            //           and legitimately differs from the wire hash.  For non-Z
            //           the two coincide, so this is behavior-preserving.
            //           Reject without lnd advance and without INSERT.
            if command.source_sha256 != inbox.payload_sha256_canonical {
                return reject(
                    tx,
                    try_again_key,
                    &request_id,
                    RejectionReason::InvalidPayload {
                        detail: "command_source_hash_mismatch".to_string(),
                    },
                    "COMMAND_INBOX_MISMATCH",
                    Severity::Critical,
                    None,
                )
                .await;
            }
            if command.doc_type.as_str() != inbox.operation_type {
                return reject(
                    tx,
                    try_again_key,
                    &request_id,
                    RejectionReason::InvalidPayload {
                        detail: "command_doc_type_mismatch".to_string(),
                    },
                    "COMMAND_INBOX_MISMATCH",
                    Severity::Critical,
                    None,
                )
                .await;
            }

            // [Step 2] Snapshot node_state inside the same tx.
            let node_state = node_state::get_tx(tx, &fn_id)
                .await?
                .with_context(|| format!("node_state row missing for fn={fn_id}"))?;

            // [Step 3a] W14a-2b Commit 4 — mode guard rewrite per spec §3.3.
            // Replaces the pre-W14a-2b `mode != Online → NodeOffline` binary.
            //
            // Mapping:
            //   Online                      → Channel::Online, proceed
            //   Offline | GoingOffline      → Channel::Offline, proceed
            //   GoingOnline                 → reject (return-online drain in flight)
            //   Blocked                     → reject (operator manual recovery)
            //   StopMode                    → reject (legal hold)
            //   CryptoDegraded              → reject (crypto subsystem degraded)
            //   Deregistered                → reject for good (no such register any more)
            // A register that would proceed is refused all the same while a suspicion about its
            // registration stands (Step 3a′).
            let channel = match node_state.mode {
                NodeMode::Online => Channel::Online,
                NodeMode::Offline | NodeMode::GoingOffline => Channel::Offline,
                NodeMode::GoingOnline => {
                    // NIT-C4-2 fix: Warning (not Info) for parity with
                    // other mode-side refusals.  Operator dashboards
                    // need consistent visibility on refused ops — the
                    // "transient" nature of GoingOnline is documented
                    // in the rationale but doesn't justify a lower
                    // audit-severity gate.
                    return reject(
                        tx,
                        try_again_key,
                        &request_id,
                        RejectionReason::NodeGoingOnlineDrainInFlight,
                        "node_going_online_drain_in_flight",
                        Severity::Warning,
                        Some(mode_refusal_context(
                            &fn_id,
                            command.doc_type,
                            node_state.mode,
                            Some("Online"),
                        )),
                    )
                    .await;
                }
                NodeMode::Blocked => {
                    return reject(
                        tx,
                        try_again_key,
                        &request_id,
                        RejectionReason::NodeBlocked,
                        "node_blocked",
                        Severity::Warning,
                        Some(mode_refusal_context(
                            &fn_id,
                            command.doc_type,
                            node_state.mode,
                            None,
                        )),
                    )
                    .await;
                }
                NodeMode::StopMode => {
                    let waits_tax_service =
                        stopped_register::waits_for_the_tax_service(&mut *tx, &fn_id).await?;
                    let reason = if waits_tax_service {
                        RejectionReason::NodeWaitsTaxService
                    } else {
                        RejectionReason::NodeStopMode
                    };
                    return reject(
                        tx,
                        try_again_key,
                        &request_id,
                        reason,
                        "node_stop_mode",
                        Severity::Warning,
                        Some(mode_refusal_context(
                            &fn_id,
                            command.doc_type,
                            node_state.mode,
                            None,
                        )),
                    )
                    .await;
                }
                NodeMode::CryptoDegraded => {
                    return reject(
                        tx,
                        try_again_key,
                        &request_id,
                        RejectionReason::NodeCryptoDegraded,
                        "node_crypto_degraded",
                        Severity::Critical,
                        Some(mode_refusal_context(
                            &fn_id,
                            command.doc_type,
                            node_state.mode,
                            None,
                        )),
                    )
                    .await;
                }
                NodeMode::Deregistered => {
                    return reject(
                        tx,
                        try_again_key,
                        &request_id,
                        RejectionReason::RegisterDeregistered,
                        "register_deregistered",
                        Severity::Warning,
                        Some(mode_refusal_context(
                            &fn_id,
                            command.doc_type,
                            node_state.mode,
                            None,
                        )),
                    )
                    .await;
                }
            };

            // [Step 3a′] The tax service said the register is not registered and has not taken it
            // back: no document is minted, whatever let the register out of its stop or block —
            // the answer of a register BLOCKED by that suspicion. The mode is not moved: the next
            // reading blocks the register or ends the suspicion (`registration_check`).
            if registration_check::suspicion_stands_on(&mut *tx, &fn_id).await? {
                let mut context =
                    mode_refusal_context(&fn_id, command.doc_type, node_state.mode, None);
                context["why"] = crate::services::deregistered::REGISTRATION_NOT_CONFIRMED.into();
                return reject(
                    tx,
                    try_again_key,
                    &request_id,
                    RejectionReason::NodeBlocked,
                    "node_blocked",
                    Severity::Warning,
                    Some(context),
                )
                .await;
            }

            // [Step 3b] Profile-binding guard — schema permits NULL,
            // submissions cannot proceed without resolved bindings.
            if node_state.backend_profile_id.is_none()
                || node_state.transport_profile_id.is_none()
            {
                return reject(
                    tx,
                    try_again_key,
                    &request_id,
                    RejectionReason::MissingProfileBinding,
                    "PROFILE_BINDING_MISSING",
                    Severity::Warning,
                    None,
                )
                .await;
            }

            // [Step 4] Shift-state guard — channel-aware (W14a-2b Commit 4).
            if let Some(reason) =
                check_shift_guard(command.doc_type, node_state.shift_state, channel)
            {
                return reject(
                    tx,
                    try_again_key,
                    &request_id,
                    reason,
                    "GUARD_REJECTED",
                    Severity::Warning,
                    Some(shift_guard_refusal_context(
                        &fn_id,
                        command.doc_type,
                        node_state.shift_state,
                        channel,
                        node_state.current_shift_id.as_ref(),
                    )),
                )
                .await;
            }

            // [Step 5] Resolve active_shift via node_state.current_shift_id.
            //          Single source of truth; no scan-for-latest-open.
            //
            // HIGH-C4-1 fix (operator-flagged 2026-05-19): resolver widened
            // to `Opened | OpenedLocalPendingDrain` per spec §3.6a.  Without
            // this, regular fiscal docs in `OpenedLocalPendingDrain + Offline`
            // (now allowed by §3.4 matrix) would be inserted with
            // `fiscal_documents.shift_id = NULL` — breaking forensic
            // attribution + future W9b drain-time signer enforcement
            // (signer_guard would surface `ShiftMissingForFiscalDoc` for
            // legitimate offline docs).
            let active_shift =
                match (node_state.shift_state, &node_state.current_shift_id) {
                    (
                        ShiftState::Opened | ShiftState::OpenedLocalPendingDrain,
                        Some(shift_id),
                    ) => {
                        let expected = node_state.shift_state;
                        let row = shifts::get_tx(tx, *shift_id).await?;
                        match row {
                            Some(s) if s.state == expected => Some(s),
                            _ => {
                                // node_state.shift_state says (Opened |
                                // OpenedLocalPendingDrain) but resolved
                                // row missing OR state diverges from
                                // node_state mirror — structural breach.
                                return reject(
                                    tx,
                                    try_again_key,
                                    &request_id,
                                    RejectionReason::ShiftInvariantViolation,
                                    "SHIFT_INVARIANT_VIOLATION",
                                    Severity::Critical,
                                    None,
                                )
                                .await;
                            }
                        }
                    }
                    (
                        ShiftState::Opened | ShiftState::OpenedLocalPendingDrain,
                        None,
                    ) => {
                        // shift_state says open but current_shift_id IS NULL.
                        return reject(
                            tx,
                            try_again_key,
                            &request_id,
                            RejectionReason::ShiftInvariantViolation,
                            "SHIFT_INVARIANT_VIOLATION",
                            Severity::Critical,
                            None,
                        )
                        .await;
                    }
                    _ => None,
                };

            // [Step 5′] The DETACHING open (design "a new shift during a long outage"; the guard
            //           above admits an offline SHIFT_OPEN on a closing shift): the new shift
            //           is opened beside the current shift, which is closing in the offline drain
            //           and becomes detached (the offline arm of Step 8′). Its further conditions,
            //           each a refusal that mints nothing:
            //             * the node is OFFLINE — not GOING_OFFLINE (GOING_ONLINE, the drain
            //               running, never gets here: Step 3a refuses it — the Z is about to be
            //               confirmed);
            //             * the current shift row is of this register, CLOSING_LOCAL_PENDING_DRAIN,
            //               and is the projection's (`current_shift_id`);
            //             * its closing document is issued offline in the register's OPEN offline
            //               session, waiting for the drain or on its way and not held for a person
            //               (`closing_issued_in_open_session_tx`) — the session the new shift continues
            //               (one session spans the shifts); its BEGIN precedes that document, so
            //               the new shift's documents are bracketed by it. (The OPEN session
            //               itself is also required by Step 6b‴.)
            let detached_from: Option<ShiftId> = if command.doc_type == DocType::ShiftOpen
                && node_state.shift_state == ShiftState::ClosingLocalPendingDrain
            {
                if node_state.mode != NodeMode::Offline {
                    return reject(
                        tx,
                        try_again_key,
                        &request_id,
                        RejectionReason::ShiftClosingInFlight,
                        "GUARD_REJECTED",
                        Severity::Warning,
                        Some(shift_guard_refusal_context(
                            &fn_id,
                            command.doc_type,
                            node_state.shift_state,
                            channel,
                            node_state.current_shift_id.as_ref(),
                        )),
                    )
                    .await;
                }
                let closing_row = match node_state.current_shift_id {
                    Some(id) => shifts::get_tx(tx, id).await?,
                    None => None,
                };
                let closing_shift_id = match closing_row {
                    Some(s)
                        if s.state == ShiftState::ClosingLocalPendingDrain
                            && s.fiscal_number == fn_id =>
                    {
                        s.shift_id
                    }
                    _ => {
                        return reject(
                            tx,
                            try_again_key,
                            &request_id,
                            RejectionReason::ShiftInvariantViolation,
                            "SHIFT_INVARIANT_VIOLATION",
                            Severity::Critical,
                            None,
                        )
                        .await;
                    }
                };
                if !closing_issued_in_open_session_tx(tx, &fn_id, closing_shift_id).await? {
                    return reject(
                        tx,
                        try_again_key,
                        &request_id,
                        RejectionReason::ShiftClosingInFlight,
                        "GUARD_REJECTED",
                        Severity::Warning,
                        Some(shift_guard_refusal_context(
                            &fn_id,
                            command.doc_type,
                            node_state.shift_state,
                            channel,
                            node_state.current_shift_id.as_ref(),
                        )),
                    )
                    .await;
                }
                Some(closing_shift_id)
            } else {
                None
            };

            // [Step 5″] Design "a new shift during a long outage", slice 4 — an ORDINARY shift
            //           open (the projection `CLOSED`; `ERROR` is refused by Step 4) on a register
            //           that still holds a DETACHED shift (closed offline, not yet delivered, not
            //           the current one — `shifts::detached_for_fn_tx`) is refused, nothing
            //           minted: its opening would be read from the last CLOSED row (the detached
            //           drawers dropped) and the register would trade beside an undelivered shift
            //           without Step 5′'s checks. Only a whole-register move that bypasses the
            //           drain's finalize (e.g. a lost `node_state` rebuilt as `CLOSED`) can get here
            //           — the POS gets the answer it gets on a closing register,
            //           `SHIFT_CLOSING_IN_FLIGHT`. Without a detached shift: one read, nothing else.
            if command.doc_type == DocType::ShiftOpen
                && node_state.shift_state == ShiftState::Closed
            {
                let detached = shifts::detached_for_fn_tx(tx, &fn_id).await?;
                if !detached.is_empty() {
                    let mut context = shift_guard_refusal_context(
                        &fn_id,
                        command.doc_type,
                        node_state.shift_state,
                        channel,
                        node_state.current_shift_id.as_ref(),
                    );
                    if let Value::Object(map) = &mut context {
                        map.insert(
                            "detached_shifts".to_string(),
                            Value::Array(
                                detached
                                    .iter()
                                    .map(|s| Value::String(hex_encode(s.shift_id.as_bytes())))
                                    .collect(),
                            ),
                        );
                    }
                    return reject(
                        tx,
                        try_again_key,
                        &request_id,
                        RejectionReason::ShiftClosingInFlight,
                        "GUARD_REJECTED",
                        Severity::Warning,
                        Some(context),
                    )
                    .await;
                }
            }

            // [Step 6] Resume-detect — pending lookup only.  Terminal
            //          rows (ACK / REJECTED / CANCELLED /
            //          OFFLINE_LOCAL_ACK / REQUIRES_MANUAL_RECONCILIATION)
            //          MUST NOT drive Resumed; their flow is concluded.
            let request_id_typed = RequestId::from_bytes(request_id);
            if let Some(existing) =
                fd::get_pending_by_request_id_tx(tx, &request_id_typed).await?
            {
                // Piece 17 (round-4 F close): serde_json::json! for
                // pattern consistency with c-acquire-snapshot-reload-
                // failed.  Current fields are injection-safe by domain
                // (hex/enum/int) but the legacy format! pattern is a
                // smell.
                let resume_payload = serde_json::json!({
                    "request_id": hex_encode(&request_id),
                    "existing_state": existing.state.as_str(),
                    "lnd": existing.lnd,
                })
                .to_string();
                audit_log::append_tx(
                    tx,
                    "fiscal_document",
                    &format!("{:?}", existing.document_id),
                    "resume_detected",
                    Severity::Info,
                    None,
                    Some(&resume_payload),
                )
                .await?;
                // W4-Z2a piece 6b.2 + piece 15 + piece 17 (round-4 G/J
                // close) — Resume branch contract, post-hoist semantics:
                //   - `tax_resolution_snapshot_id` stays `None` to mark
                //     "this is Resume, not fresh Proceed".  Downstream
                //     consumers branch on `_id` for "freshly INSERTed
                //     snapshot" decisions.
                //   - `tax_resolution_snapshot` now carries
                //     `Some(historic_snapshot)` for W4-Z2a-pinned docs
                //     (pre-tx pool-bound `get_by_id` reload of the
                //     snapshot the doc was originally pinned with —
                //     locked rule #9).  `None` falls through only for
                //     pre-W4-Z2a back-compat (FK NULL).
                //   - Both tax_group_1 AND tax_group_2 are translated
                //     through `translate_tax_group` at the
                //     check_payload_from boundary; mapping miss surfaces
                //     `DriverMappingMiss { field }` fail-loud.
                //
                // Why None over Some(fresh_id): doc-comment lock isn't
                // enough — type-system None forces the branching at
                // compile time.  Per locked design rule #9: "MAC
                // recovery uses persisted snapshot_id, NEVER current
                // config".
                // W4-Z2a piece 15 (review round 2 M2 close): use
                // the pre-loaded snapshot from the outer pool-bound
                // peek (load happened BEFORE this with_immediate
                // envelope opened, OUTSIDE BEGIN IMMEDIATE — see
                // start of `run`).  No DB reads inside the
                // resume-detect branch beyond the pending lookup +
                // audit_log::append_tx above.  INV-1 letter +
                // spirit preserved.
                //
                // Race semantics: pool-peek + tx-time pending row
                // MAY observe different state in concurrent worker
                // / boot-reconciliation scenarios.  Defensive
                // assertion: the doc_id from the pre-tx peek must
                // match the doc_id from the tx-time
                // get_pending_by_request_id_tx.  Mismatch =
                // request_id colliding across docs (impossible
                // under inbox UNIQUE) — fail-loud via bail.
                let resumed_snapshot = match &preloaded_resume {
                    Some((peeked_doc_id, snapshot_opt)) => {
                        if *peeked_doc_id != existing.document_id {
                            anyhow::bail!(
                                "stage_acquire invariant: pre-tx peeked doc_id={:?} but tx-time \
                                 resume-detect found {:?} for request_id={}",
                                peeked_doc_id,
                                existing.document_id,
                                hex_encode(&request_id),
                            );
                        }
                        snapshot_opt.clone()
                    }
                    // Pre-tx peek saw no pending row but tx-time
                    // resume-detect found one — implies a doc was
                    // INSERTed between the two reads, which under
                    // single-writer-per-fn invariant should not
                    // happen.  Defensive fail-loud (mirrors the
                    // peeked_fn_id check above).
                    None => {
                        anyhow::bail!(
                            "stage_acquire invariant: pre-tx peek saw no pending doc but \
                             tx-time resume-detect found doc_id={:?} for request_id={}",
                            existing.document_id,
                            hex_encode(&request_id),
                        );
                    }
                };
                return Ok(WorkerProcessResult::Resumed(WorkerContext {
                    inbox,
                    command,
                    node_state,
                    active_shift,
                    document: existing,
                    tax_resolution_snapshot: resumed_snapshot,
                    tax_resolution_snapshot_id: None,
                }));
            }

            // [Step 6b] Terminal-doc + NEW-inbox-for-same-request_id =
            //           invariant breach.  Refuse to INSERT a duplicate
            //           PREPARED; surface as InvalidPayload (Critical
            //           audit) so the operator can investigate the
            //           lifecycle clash.
            if fd::exists_terminal_by_request_id_tx(tx, &request_id_typed).await? {
                return reject(
                    tx,
                    try_again_key,
                    &request_id,
                    RejectionReason::InvalidPayload {
                        detail: "terminal_document_for_request_id".to_string(),
                    },
                    "TERMINAL_DOCUMENT_FOR_REQUEST_ID",
                    Severity::Critical,
                    None,
                )
                .await;
            }

            // [Step 6b′] A′.1 piece 3 (P6 ruling A) — fail-closed pre-mint
            //            refusal of an ONLINE `SHIFT_OPEN` that carries no
            //            cashier identity.  Edge 1 below opens a shift, and a
            //            shift MUST record its opening cashier (§16.8
            //            1-cashier-per-shift); the `__pre_w14a1__` sentinel is
            //            forbidden (plan §0b).  Placed on the fresh-Proceed
            //            path AFTER resume/terminal short-circuit but BEFORE
            //            the tax_snapshot INSERT + lnd alloc + doc mint, so the
            //            refusal consumes no lnd and writes no row (audit_log
            //            only — the pre-acquire-refusal persistence class).
            //            A′.3 PR-O3: channel-agnostic — §16.8
            //            1-cashier-per-shift applies to the offline SHIFT_OPEN
            //            (edge 2) too, so the offline create arm below can
            //            safely `.expect` a cashier (no write-path panic).
            if command.doc_type == DocType::ShiftOpen
                && command.signed_by_cashier_id.is_none()
            {
                return reject(
                    tx,
                    try_again_key,
                    &request_id,
                    RejectionReason::ShiftOpenMissingCashier,
                    "shift_open_missing_cashier",
                    Severity::Warning,
                    None,
                )
                .await;
            }

            // [Step 6b″] Cashier roles — who may close a shift (operator ruling
            //            2026-12-06): the cashier who opened it, or a senior cashier
            //            (the role the tax service holds, cached in `cashier_roles`).
            //            PRE-MINT and before the shift edge below moves it out of
            //            `Opened`: a refused close consumes no lnd, writes no row and
            //            leaves the shift exactly as it was (audit_log only).  A close
            //            that names no cashier is signed by the register's primary
            //            operator and is not judged here (as before).
            if matches!(command.doc_type, DocType::ZReport | DocType::ShiftClose) {
                if let (Some(shift), Some(signer)) =
                    (active_shift.as_ref(), command.signed_by_cashier_id.as_ref())
                {
                    if signer.as_str() != shift.opened_by_cashier_id.as_str()
                        && !crate::db::repositories::cashier_roles::is_senior_tx(
                            tx,
                            &fn_id,
                            signer.as_str(),
                        )
                        .await?
                    {
                        return reject(
                            tx,
                            try_again_key,
                            &request_id,
                            RejectionReason::ShiftCloseByOtherCashier,
                            "shift_close_by_other_cashier",
                            Severity::Warning,
                            None,
                        )
                        .await;
                    }
                }
            }

            // [Step 6b‴] STOP-O3-1 fix (a) — fail-closed PRE-MINT gate for an
            //            OFFLINE shift-lifecycle op (SHIFT_OPEN / SHIFT_CLOSE /
            //            Z_REPORT).  The lifecycle doc consumes an offline code
            //            at local-ack (numbering (ii)) and its acquire edge
            //            (2 / 9 / 7) commits the shift transition in THIS
            //            envelope — so if the offline-ack preconditions are
            //            already visibly absent (no OPEN session / an empty
            //            code pool), minting now would only manufacture the
            //            abort-then-RMR orphan that fix (b) escalates.  Refuse
            //            HERE instead, in the pre-acquire persistence class
            //            (audit_log only: no lnd, no doc, NO shift transition)
            //            — the same class as the 6b′ cashier / D5 refusals.
            //            Reads are pure SQLite inside this envelope; the FN
            //            single-writer lease means no sibling can consume the
            //            observed code between this gate and the offline-ack
            //            (the GO_ONLINE mode-race remains — fix (b) is its
            //            backstop and (v7) its wire-guard).  Regular fiscal
            //            docs (SELL / RETURN / …) keep their existing typed
            //            offline-ack refusal path — a receipt refusal never
            //            orphans a shift.
            if channel == Channel::Offline
                && matches!(
                    command.doc_type,
                    DocType::ShiftOpen | DocType::ShiftClose | DocType::ZReport
                )
            {
                if offline_sessions::current_active_session_id_tx(tx, &fn_id)
                    .await?
                    .is_none()
                {
                    return reject(
                        tx,
                        try_again_key,
                        &request_id,
                        RejectionReason::OfflineLifecycleNoActiveSession,
                        "offline_lifecycle_no_active_session",
                        Severity::Warning,
                        None,
                    )
                    .await;
                }
                if offline_sessions::usable_codes(&mut **tx, &fn_id).await? == 0 {
                    return reject(
                        tx,
                        try_again_key,
                        &request_id,
                        RejectionReason::OfflineLifecycleCodePoolEmpty,
                        "offline_lifecycle_code_pool_empty",
                        Severity::Warning,
                        None,
                    )
                    .await;
                }
            }

            // [Step 6b″] A.3 PR-C (D5 gate, design v3 §6 step 7) — fail-closed
            //            PRE-MINT refusal when a NON-ISSUED sibling rests on
            //            this FN.  Minting + signing a successor now would
            //            stale its chain-`previous_hash` AFTER the wire call
            //            (the blocker later advances the seed → the drift-assert
            //            fires past fiscal commitment): the ER-parked interleave.
            //            Placed on the fresh-Proceed path AFTER resume/terminal
            //            short-circuit but BEFORE the tax_snapshot INSERT + lnd
            //            alloc + doc mint, so it consumes NO lnd and writes NO
            //            row (audit_log only — the pre-acquire-refusal class).
            //            At acquire the successor has no lnd yet → ANY non-issued
            //            sibling blocks (self_lnd = None; a brand-new doc is
            //            younger than all) and there is no self row yet
            //            (self_document_id = None).  Channel-agnostic + every
            //            doc type: any fresh mint chains, and the sign-layer
            //            pin-tx assert (which cannot see the channel
            //            pre-issuance) refuses unconditionally too — gating
            //            here keeps the two layers consistent (no mint slips
            //            past acquire only to strand PREPARED at sign).
            //            RETRYABLE (503): the `online_convergence` resolver
            //            re-drives the blocker; the client retries.
            //            ONLINE-LANE ONLY: an OFFLINE mint is NEVER gated
            //            (offline availability is unconditional — offline issues
            //            locally and the runtime resolver is online-scoped, so
            //            gating an offline sell would stall it with no re-driver).
            //            The blocker is the ONLINE seed-fork; the sign-layer
            //            assert is likewise scoped to online-origin docs, so the
            //            two layers stay consistent.
            if channel == Channel::Online
                && fd::exists_blocking_non_issued_sibling_tx(tx, &fn_id, None, None).await?
            {
                return reject(
                    tx,
                    try_again_key,
                    &request_id,
                    RejectionReason::WriteGateSiblingPending,
                    "WRITE_GATE_SIBLING_PENDING",
                    Severity::Warning,
                    None,
                )
                .await;
            }

            // [Step 6b‴‴] INV-21 TOCTOU close — in-lease cash-floor re-check.
            //
            // The pre-inbox L1 guard (`convert.rs`) is the FAST row-less UX
            // refusal.  Two concurrent same-FN cash RETURNs can both pass the
            // pre-inbox guard reading the same DB snapshot, then race to this
            // point.  The FN write lease (held since `acquire_lease` above)
            // serializes them: the second RETURN sees the cash balance AFTER
            // the first RETURN's doc was committed (or is in-flight under the
            // lock).  Re-checking here — under the lease, from the tx-snapshot
            // — closes the TOCTOU.
            //
            // **Scoped to Online channel**: offline ops go through the same
            // FN write-lease (single-writer), so TOCTOU is structurally closed
            // for offline too.  However, offline ops may have a B10 lazy-BEGIN
            // interposed (a separate committed doc) BEFORE the RETURN lands here.
            // The in-lease guard fires after the BEGIN is committed, so the BEGIN
            // doc is unaffected; the RETURN itself is refused pre-mint (no code
            // consumed, no RETURN doc).  Modelling this in the fuzzer's RefModel
            // would require predicting "BEGIN fires, RETURN refused" as a
            // multi-document outcome — significant complexity for a low-risk
            // offline edge.  Offline RETURNs are already protected by the
            // pre-inbox L1 guard (convert.rs) which is always in the offline
            // ingress path.  Online-only scoping preserves the TOCTOU protection
            // for the concurrent-online case where it matters most.
            //
            // This is a RETURN with a cash leg (type_code "0") only.
            // SELL is excluded (cash in is always safe for INV-21).
            //
            // **Invariant #1**: this is a pure SELECT (no network/crypto),
            // so running it inside BEGIN IMMEDIATE does NOT violate INV-1.
            // The serialized section allows DB reads; it forbids I/O.
            // INV-21 guard-3a (RETURN cash leg) + guard-3b (SERVICE_OUT) +
            // guard-3c (EPZ / CASH_ADVANCE_EPZ — видача готівки за ЕПЗ).
            // All ONLINE-only in-lease re-checks.  Offline RETURNs / EPZ are
            // protected by the pre-inbox L1 / guard-3c (convert.rs).
            // **Invariant #1**: pure SELECT — no network/crypto inside tx.
            if channel == Channel::Online
                && (command.doc_type == DocType::Return
                    || command.doc_type == DocType::ServiceOut
                    || command.doc_type == DocType::CashAdvanceEpz)
            {
                // Derive the outgoing-cash amount for this doc:
                // - RETURN: sum of cash legs (type_code "0") from converted payload.
                // - SERVICE_OUT: amount_kop from the service-io payload.
                // - EPZ: sum_kop from the EPZ payload (cash-out ledger effect).
                #[derive(serde::Deserialize)]
                struct ReturnPayment { type_code: String, sum_kop: i64 }
                #[derive(serde::Deserialize)]
                struct ReturnPayload { payments: Vec<ReturnPayment> }
                #[derive(serde::Deserialize)]
                struct ServiceIoPayload { amount_kop: i64 }
                #[derive(serde::Deserialize)]
                struct EpzPayload { sum_kop: i64 }

                let outgoing_cash_kop: i64 = if command.doc_type == DocType::Return {
                    if let Ok(rp) = serde_json::from_str::<ReturnPayload>(&command.payload_json) {
                        rp.payments
                            .iter()
                            .filter(|p| p.type_code == "0" && p.sum_kop > 0)
                            .map(|p| p.sum_kop)
                            .fold(0i64, |a, b| a.saturating_add(b))
                    } else {
                        0
                    }
                } else if command.doc_type == DocType::CashAdvanceEpz {
                    // EPZ — the cash-out sum drives the drawer down.
                    serde_json::from_str::<EpzPayload>(&command.payload_json)
                        .map(|p| p.sum_kop.max(0))
                        .unwrap_or(0)
                } else {
                    // SERVICE_OUT
                    serde_json::from_str::<ServiceIoPayload>(&command.payload_json)
                        .map(|p| p.amount_kop.max(0))
                        .unwrap_or(0)
                };

                if outgoing_cash_kop > 0 {
                    // Re-derive cash-on-hand under the write-lease tx snapshot.
                    // active_shift is Some (Opened* verified at Step 5).
                    let cash_on_hand_kop: i64 = if let Some(ref shift) = active_shift {
                        let (sell, ret, svc_in, svc_out, epz_out) =
                            crate::services::cash_ledger::aggregate_shift_cash_tx(
                                tx, &fn_id, shift.shift_id,
                            )
                            .await?;
                        crate::services::cash_ledger::derive_cash_on_hand(
                            shift.cash_balance_kop, sell, ret, svc_in, svc_out, epz_out,
                        )
                    } else {
                        0 // no open shift → 0; shift guard (Step 4) handles no-shift refusal
                    };

                    if cash_on_hand_kop < outgoing_cash_kop {
                        return reject(
                            tx,
                            try_again_key,
                            &request_id,
                            RejectionReason::CashInsufficientInLease {
                                cash_on_hand_kop,
                                return_cash_kop: outgoing_cash_kop,
                            },
                            "INV21_CASH_INSUFFICIENT_IN_LEASE",
                            Severity::Warning,
                            Some(serde_json::json!({
                                "fn": fn_id,
                                "cash_on_hand_kop": cash_on_hand_kop,
                                "outgoing_cash_kop": outgoing_cash_kop,
                                "doc_type": format!("{:?}", command.doc_type),
                            })),
                        )
                        .await;
                    }
                }
            }

            // [Step 6b⁵] S1 — the excise stamp ledger, the LOOK-UP (operator decisions
            //            2026-12-16, migration 055).  Fresh-Proceed path only (a resumed
            //            document returned above: it is not judged or marked again), after
            //            every other pre-mint refusal and BEFORE the tax snapshot + lnd
            //            allocation — the place of the next step's (S2) refusal of a resale.
            //            A SALE's stamps are looked up across every register of the same mode
            //            (`holding_mark_tx`: an index probe + primary-key lookups, pure SQL —
            //            invariant #1); `BEGIN IMMEDIATE` serialises this read with every other
            //            register's mint, so two registers cannot both find a stamp free.  A
            //            RETURN is never judged.  S1 refuses nothing: what is found is recorded
            //            after the INSERT below; a failed look-up is recorded too, never a
            //            failed receipt (`excise_look_up`).
            let excise_looked = match excise_kind {
                Some(kind) if !excise_stamps.stamps.is_empty() => {
                    Some(excise_look_up(tx, &fn_id, kind, &excise_stamps.stamps).await?)
                }
                _ => None,
            };

            // [Step 6c] W4-Z2a piece 6b-self-review Important #1 —
            //           insert tax_snapshot ONLY now that we're
            //           definitively on the Proceed path (Resume and
            //           Terminal already returned early above).
            //           Same `with_immediate` envelope → atomic with
            //           lnd alloc + INSERT PREPARED.  Snapshot bytes
            //           already computed outside tx; inside tx only
            //           `INSERT OR IGNORE` + `SELECT id` runs.
            let tax_snapshot_id =
                crate::db::repositories::signing_config_snapshots::insert_or_get_id_tx(
                    tx, &fn_id, &driver_id, &tax_snapshot,
                )
                .await?;

            // [Step 7] Allocate lnd atomically (UPDATE ... RETURNING).
            let lnd = node_state::allocate_next_lnd(tx, &fn_id).await?;

            // [Step 8] INSERT fiscal_documents (state=PREPARED).
            //          Profile bindings unwrap-safe — guarded at Step 3b.
            let backend_profile_id = node_state
                .backend_profile_id
                .clone()
                .expect("profile-binding guard ensures Some");
            let transport_profile_id = node_state
                .transport_profile_id
                .clone()
                .expect("profile-binding guard ensures Some");
            let document_id = DocumentId::new();
            // MED-C4-3 fix (operator-flagged 2026-05-19): derive fs_mode
            // from the channel resolved at Step 3a.  Pre-fix hardcoded
            // "ONLINE" produced a ledger-drift for offline-channel
            // inserts allowed by C4 (Sell|... + OpenedLocalPendingDrain
            // + Offline) — the persisted row would report ONLINE for a
            // doc that later transitions to OFFLINE_LOCAL_ACK.
            let fs_mode = match channel {
                Channel::Online => "ONLINE",
                Channel::Offline => "OFFLINE",
            };

            // [Step 8′] A′.1 piece 3 — online shift-lifecycle hooks (edges
            //           1 & 8), inside THIS `with_immediate` envelope so
            //           create + transition + doc-INSERT commit atomically:
            //           no `CREATED`/`Opening` shift ever rests without its
            //           SHIFT_OPEN doc, and any post-create failure rolls the
            //           shift back with the envelope.  A′.3 PR-O3 adds the
            //           OFFLINE arm below (edge 2, Created →
            //           OpenedLocalPendingDrain).  Placed AFTER the `document_id`
            //           mint (edge 1's `shift_id` is derived from it) and
            //           BEFORE the doc INSERT (the shifts row must exist for
            //           the `fiscal_documents.shift_id` FK).  The guard matrix
            //           (`check_shift_guard`) is UNCHANGED — the gap was the
            //           missing transition driver, not the refusal.
            let shift_binding: Option<ShiftId> = if channel == Channel::Online {
                match command.doc_type {
                    // Edge 1: fresh SHIFT_OPEN accept (guard already proved
                    // `shift_state == Closed`) → mint the shift `CREATED` and
                    // drive `Created → Opening`, binding the doc to it.  The
                    // cashier is `Some` by the Step 6b′ refusal above.
                    DocType::ShiftOpen => {
                        let opener = command
                            .signed_by_cashier_id
                            .as_ref()
                            .expect("Step 6b′ refuses ShiftOpen with no cashier")
                            .as_str();
                        let shift_id = ShiftId::deterministic_for_shift_open(document_id);
                        transition::create_shift_in_mode_tx(
                            tx,
                            &fn_id,
                            shift_id,
                            "ONLINE",
                            opener,
                            opening_cash_kop,
                            opening_cash_mode,
                        )
                        .await?;
                        expect_applied(
                            transition::apply_shift_transition(
                                tx,
                                &fn_id,
                                shift_id,
                                ShiftState::Created,
                                ShiftState::Opening,
                            )
                            .await?,
                            "edge1 Created→Opening",
                            shift_id,
                        )?;
                        Some(shift_id)
                    }
                    // Edge 8: Z_REPORT / SHIFT_CLOSE accept on an `Opened`
                    // shift (the guard admits these two only when `Opened`) →
                    // drive `Opened → Closing`.  Edge 10 (`Closing → Closed`)
                    // is piece 2 (`stage_send`).  The doc binds to the
                    // existing `current_shift_id` via `active_shift` below.
                    DocType::ZReport | DocType::ShiftClose
                        if node_state.shift_state == ShiftState::Opened =>
                    {
                        let shift_id = active_shift
                            .as_ref()
                            .expect("guard + Step 5 guarantee active_shift when Opened")
                            .shift_id;
                        expect_applied(
                            transition::apply_shift_transition(
                                tx,
                                &fn_id,
                                shift_id,
                                ShiftState::Opened,
                                ShiftState::Closing,
                            )
                            .await?,
                            "edge8 Opened→Closing",
                            shift_id,
                        )?;
                        None
                    }
                    _ => None,
                }
            } else {
                // A′.3 PR-O3 — OFFLINE shift-lifecycle arm (mirror of the
                // online block above).  Slice 1 wires edge 2; slice 2 wires
                // edge 9 (offline close on an Opened shift); edge 7 (close on
                // an OpenedLocalPendingDrain shift) lands in slice 3, behind
                // the guardrail-lift that currently refuses it at the guard.
                match command.doc_type {
                    // Edge 2: fresh offline SHIFT_OPEN accept (guard already
                    // proved `shift_state == Closed`) → mint the shift
                    // `CREATED` and drive `Created → OpenedLocalPendingDrain`
                    // (the Pattern-C offline-open destination, vs edge 1's
                    // `Opening`).  Cashier is `Some` by the Step 6b′ refusal
                    // (channel-agnostic since PR-O3).  The doc binds here, then
                    // local-acks + consumes an offline code in
                    // `stage_offline_ack` (numbering (ii)); it drains to ACK
                    // later, driving edge 5 (`OpenedLocalPendingDrain → Opened`).
                    //
                    // The detaching open (Step 5′): the new shift is
                    // minted BESIDE the current one, closing in the drain, and becomes current
                    // (`create_shift_beside_closing_tx`, which audits
                    // `SHIFT_DETACHED_PENDING_DRAIN`); the old row is not written. Then the same
                    // edge 2 on the new, current shift. One envelope, as for any open.
                    DocType::ShiftOpen => {
                        let opener = command
                            .signed_by_cashier_id
                            .as_ref()
                            .expect("Step 6b′ refuses ShiftOpen with no cashier")
                            .as_str();
                        let shift_id = ShiftId::deterministic_for_shift_open(document_id);
                        match detached_from {
                            Some(closing_shift_id) => {
                                transition::create_shift_beside_closing_tx(
                                    tx,
                                    &fn_id,
                                    shift_id,
                                    closing_shift_id,
                                    "OFFLINE",
                                    opener,
                                    opening_cash_kop,
                                    opening_cash_mode,
                                )
                                .await?
                            }
                            None => {
                                transition::create_shift_in_mode_tx(
                                    tx,
                                    &fn_id,
                                    shift_id,
                                    "OFFLINE",
                                    opener,
                                    opening_cash_kop,
                                    opening_cash_mode,
                                )
                                .await?
                            }
                        }
                        expect_applied(
                            transition::apply_shift_transition(
                                tx,
                                &fn_id,
                                shift_id,
                                ShiftState::Created,
                                ShiftState::OpenedLocalPendingDrain,
                            )
                            .await?,
                            "edge2 Created→OpenedLocalPendingDrain",
                            shift_id,
                        )?;
                        Some(shift_id)
                    }
                    // Edges 9 + 7: offline Z_REPORT / SHIFT_CLOSE accept →
                    // drive the shift to `ClosingLocalPendingDrain` (vs online
                    // edge 8's `Opened → Closing`).  Edge 9 closes an `Opened`
                    // shift; edge 7 closes an `OpenedLocalPendingDrain` one
                    // (the "full offline day": the SHIFT_OPEN itself hasn't
                    // drained yet — admitted by the slice-3 guardrail-lift).
                    // The local-Z doc binds to the existing `current_shift_id`
                    // via `active_shift` below, local-acks in
                    // `stage_offline_ack`, and drains later — edge 13
                    // (`ClosingLocalPendingDrain → Closed`) fires in the
                    // backlog drain.
                    DocType::ZReport | DocType::ShiftClose
                        if matches!(
                            node_state.shift_state,
                            ShiftState::Opened | ShiftState::OpenedLocalPendingDrain
                        ) =>
                    {
                        let from = node_state.shift_state;
                        let edge_label = if from == ShiftState::Opened {
                            "edge9 Opened→ClosingLocalPendingDrain"
                        } else {
                            "edge7 OpenedLocalPendingDrain→ClosingLocalPendingDrain"
                        };
                        let shift_id = active_shift
                            .as_ref()
                            .expect("guard + Step 5 guarantee active_shift when Opened/OLPD")
                            .shift_id;
                        expect_applied(
                            transition::apply_shift_transition(
                                tx,
                                &fn_id,
                                shift_id,
                                from,
                                ShiftState::ClosingLocalPendingDrain,
                            )
                            .await?,
                            edge_label,
                            shift_id,
                        )?;
                        None
                    }
                    _ => None,
                }
            };

            let new_doc = NewDocument {
                document_id,
                request_id: request_id_typed,
                fiscal_number: fn_id.clone(),
                shift_id: shift_binding.or_else(|| active_shift.as_ref().map(|s| s.shift_id)),
                offline_session_id: None,
                lnd,
                doc_type: command.doc_type,
                backend_profile_id,
                transport_profile_id,
                fs_mode,
                business_ts: command.business_ts.clone(),
                total_sum_kop: command.total_sum_kop,
                payload_json: command.payload_json.clone(),
                payload_sha256_canonical: command.payload_sha256_canonical,
                // RS-3 A1Z (D5): the source/wire hash, so boot recovery can
                // tell a Z dual-hash from drift. = canonical for non-Z.
                source_sha256: command.source_sha256,
                unsigned_xml_sha256: None,
                previous_hash: None,
                // W4-Z2a piece 6b.1 (external mid-review CRIT-2) — FK set
                // at INSERT in the same with_immediate envelope as the
                // snapshot row INSERT.  Closes two-envelope crash window:
                // any taxable PREPARED doc on disk already references its
                // frozen tax config.
                signing_config_snapshot_id: Some(tax_snapshot_id),
                // W14a-2b Commit 2: threaded from CanonicalFiscalCommand
                // (Commit 1 plumbed `None` baseline; field now flows
                // from ingress through stage_acquire → INSERT PREPARED).
                signed_by_cashier_id: command.signed_by_cashier_id.clone(),
            };
            // [Step 8a] The header the document is issued under (migration 056,
            //           PRRO_GATE-y1j.7): the register's settings read in THIS
            //           transaction and its tax letters from the pre-tx read above,
            //           its snapshot inserted or found, its id on the row at INSERT —
            //           every kind of document, the lazy BEGIN's and the never-left
            //           re-issue's sub-runs included.  Plain SQLite, no network, no
            //           crypto (invariant #1).  A resumed document returned above with
            //           its own id: nothing re-pins it.
            let header_snapshot_id =
                crate::db::repositories::document_header_snapshots::pin_for_new_document_tx(
                    tx,
                    &fn_id,
                    Some(&tax_letters),
                )
                .await?;
            fd::insert_prepared_with_header_tx(tx, &new_doc, header_snapshot_id).await?;

            // [Step 8″] S1 — the excise stamp ledger, the RECORD, right after the PREPARED row
            //           (same transaction): the document's marks (SALE → SOLD, admitted over
            //           the holding marks found at Step 6b⁵; RETURN → RETURNED), one
            //           observation row for a resale, one CRITICAL row for anything that could
            //           not be read or recorded.  Never a refused or failed receipt.
            if let Some(kind) = excise_kind {
                excise_record(
                    tx,
                    &fn_id,
                    document_id,
                    lnd,
                    &command.business_ts,
                    kind,
                    &excise_stamps,
                    excise_looked,
                )
                .await?;
            }

            // [Step 9] Audit success.
            // Piece 17 (round-4 F close): serde_json::json! for pattern
            // consistency.  Fields are injection-safe by domain
            // (hex/int/enum) but legacy format! pattern is a smell.
            let prepared_payload = serde_json::json!({
                "request_id": hex_encode(&request_id),
                "lnd": lnd,
                "doc_type": command.doc_type.as_str(),
            })
            .to_string();
            audit_log::append_tx(
                tx,
                "fiscal_document",
                &format!("{document_id:?}"),
                "doc_prepared",
                Severity::Info,
                None,
                Some(&prepared_payload),
            )
            .await?;

            // [Step 9′] A Z the gate let through over unconfirmed receipts names them, once, in
            //           the transaction that mints it (operator's decisions 2026-12-25 and -27).
            if !over_unconfirmed.is_empty() {
                record_z_over_unconfirmed(
                    tx,
                    active_shift.as_ref().map(|s| s.shift_id),
                    document_id,
                    &over_unconfirmed,
                )
                .await?;
            }

            // [Step 10] Build the freshly-inserted DocumentRow snapshot
            //          to hand to the next stage.  We could re-SELECT,
            //          but the values we just INSERTed are deterministic.
            let document = fd::DocumentRow {
                document_id,
                fiscal_number: fn_id.clone(),
                lnd,
                state: crate::db::models::enums::DocState::Prepared,
                doc_type: command.doc_type,
                server_fiscal_no: None,
                submission_attempted_at: None,
                backend_profile_id: new_doc.backend_profile_id.clone(),
                transport_profile_id: new_doc.transport_profile_id.clone(),
                // W6 — fresh PREPARED row: chain hash, Z, unsigned-hash,
                // and pin-marker are all genuinely None.  Stage 3-PRE
                // (W6) is the canonical pin site.
                previous_hash: None,
                z_report_number: None,
                unsigned_xml_sha256: None,
                signing_inputs_pinned_at: None,
                // W14a-2b Commit 1: carries the value from new_doc (None
                // until Commit 2 plumbs CanonicalFiscalCommand).
                signed_by_cashier_id: new_doc.signed_by_cashier_id.clone(),
                // W4-Z2a piece 6b — FK to signing_config_snapshots row
                // just inserted in this same with_immediate envelope.
                signing_config_snapshot_id: Some(tax_snapshot_id),
            };

            Ok(WorkerProcessResult::Proceed(WorkerContext {
                inbox,
                command,
                node_state,
                active_shift,
                document,
                // W4-Z2a piece 6b external review: Some on Proceed,
                // matches just-inserted snapshot row.
                tax_resolution_snapshot: Some(tax_snapshot),
                tax_resolution_snapshot_id: Some(tax_snapshot_id),
            }))
        })
    })
    .await
}

/// The audit `event_type` of a Z issued over receipts the tax service has not confirmed yet
/// ([`record_z_over_unconfirmed`]).
pub const Z_OVER_UNCONFIRMED_DOCUMENT_EVENT: &str = "Z_OVER_UNCONFIRMED_DOCUMENT";

/// The one Warning row of a Z let through over unconfirmed receipts, on the shift it closes: the Z
/// and, per receipt, its id, state, local number, the tax service's number (`null` for a held one)
/// and what it waits for (`UnconfirmedKind`) — the shift and its documents, no money and no cashier.
/// From here on the shift's sums count the held receipt this row names
/// (`fiscal_documents::counted_in_shift_sums`).
async fn record_z_over_unconfirmed(
    tx: &mut crate::db::tx::WriteTxConn<'_>,
    shift_id: Option<ShiftId>,
    z_document_id: DocumentId,
    over_unconfirmed: &[UnconfirmedReceipt],
) -> anyhow::Result<()> {
    let shift_id_hex = shift_id
        .map(|s| hex_encode_lower(s.as_bytes()))
        .context("a Z over unconfirmed receipts closes a shift")?;
    let documents: Vec<Value> = over_unconfirmed
        .iter()
        .map(|d| {
            json!({
                "document_id": hex_encode_lower(d.document_id.as_bytes()),
                "state": d.state.as_str(),
                "lnd": d.lnd,
                "server_fiscal_no": d.server_fiscal_no,
                "kind": d.kind.as_str(),
            })
        })
        .collect();
    let payload = json!({
        "shift_id": shift_id_hex,
        "z_document_id": hex_encode_lower(z_document_id.as_bytes()),
        "documents": documents,
    })
    .to_string();
    audit_log::append_tx(
        tx,
        "shift",
        &shift_id_hex,
        Z_OVER_UNCONFIRMED_DOCUMENT_EVENT,
        Severity::Warning,
        None,
        Some(&payload),
    )
    .await?;
    Ok(())
}

/// MED-C4-2: build per-spec §3.6 audit payload for mode-guard refusals.
/// Shape: `{fiscal_number, doc_type, current_mode, requested_channel?}`.
fn mode_refusal_context(
    fn_id: &str,
    doc_type: DocType,
    current_mode: NodeMode,
    requested_channel: Option<&'static str>,
) -> Value {
    let mut obj = json!({
        "fiscal_number": fn_id,
        "doc_type": doc_type.as_str(),
        "current_mode": format!("{current_mode:?}"),
    });
    if let (Some(req), Value::Object(map)) = (requested_channel, &mut obj) {
        map.insert("requested_channel".to_string(), Value::String(req.into()));
    }
    obj
}

/// MED-C4-2: build per-spec §3.6 audit payload for shift-guard refusals.
/// Shape: `{fiscal_number, doc_type, current_state, current_channel,
/// shift_id?}` (shift_id from `node_state.current_shift_id` if present).
fn shift_guard_refusal_context(
    fn_id: &str,
    doc_type: DocType,
    current_state: ShiftState,
    current_channel: Channel,
    shift_id: Option<&crate::db::models::ids::ShiftId>,
) -> Value {
    let channel_str = match current_channel {
        Channel::Online => "Online",
        Channel::Offline => "Offline",
    };
    let mut obj = json!({
        "fiscal_number": fn_id,
        "doc_type": doc_type.as_str(),
        "current_state": current_state.as_str(),
        "current_channel": channel_str,
    });
    if let (Some(sid), Value::Object(map)) = (shift_id, &mut obj) {
        map.insert(
            "shift_id".to_string(),
            Value::String(hex_encode(sid.as_bytes())),
        );
    }
    obj
}

/// MED-C4-2: per-spec §3.6 audit-event names for W14a-2b variants.
/// `None` falls back to the legacy `event_type` argument passed by the
/// caller (`GUARD_REJECTED` for pre-existing shift refusals, etc.).
fn spec_event_for(reason: &RejectionReason) -> Option<&'static str> {
    use RejectionReason::*;
    match reason {
        NodeGoingOnlineDrainInFlight => Some("STAGE_ACQUIRE_GOING_ONLINE_REFUSED"),
        NodeBlocked => Some("STAGE_ACQUIRE_BLOCKED_REFUSED"),
        NodeStopMode => Some("STAGE_ACQUIRE_STOP_MODE_REFUSED"),
        NodeWaitsTaxService => Some("STAGE_ACQUIRE_WAITS_TAX_SERVICE_REFUSED"),
        NodeCryptoDegraded => Some("STAGE_ACQUIRE_CRYPTO_DEGRADED_REFUSED"),
        RegisterDeregistered => Some(crate::services::deregistered::REFUSED_EVENT),
        ShiftOpenMissingCashier => Some("SHIFT_OPEN_MISSING_CASHIER"),
        ShiftCloseByOtherCashier => Some("SHIFT_CLOSE_BY_OTHER_CASHIER"),
        ShiftOpenPendingDrainOpRefused => Some("SHIFT_OPEN_PENDING_DRAIN_OP_REFUSED"),
        PostLocalCloseSaleRefused => Some("POST_LOCAL_CLOSE_SALE_REFUSED"),
        OfflineShiftCloseNotSupported => Some("OFFLINE_SHIFT_CLOSE_REFUSED"),
        ShiftClosingInFlight => Some("SHIFT_CLOSING_IN_FLIGHT_OP_REFUSED"),
        ZReportBlockedBacklogDrainPending => Some("OFFLINE_Z_REPORT_BACKLOG_DRAIN_PENDING_REFUSED"),
        OfflineLifecycleNoActiveSession => Some("OFFLINE_LIFECYCLE_NO_ACTIVE_SESSION_REFUSED"),
        OfflineLifecycleCodePoolEmpty => Some("OFFLINE_LIFECYCLE_CODE_POOL_EMPTY_REFUSED"),
        CashInsufficientInLease { .. } => Some("INV21_CASH_INSUFFICIENT_IN_LEASE"),
        _ => None,
    }
}

/// Step 5′ — is the closing document (Z_REPORT / SHIFT_CLOSE) of `closing_shift_id` issued
/// offline in `fiscal_number`'s OPEN offline session? The session a shift opened beside it
/// continues. Exactly one, and:
/// * waiting for the drain (`OFFLINE_LOCAL_ACK`); or
/// * on its way, the drain interrupted (`drain_interrupt`): taken and not confirmed yet (`SENT` /
///   `KVT1` / `KVT2`), or `SENDING` as the very hold the offline fence lets the register sell
///   beside (`drain_interrupt::hold_rests_offline`, the fence's own predicate) — unless the tax
///   service has already answered about it with a verdict for a person
///   (`held_resolution::hold_needs_a_person`).
///
/// Pure SQL in the caller's envelope (invariant #1).
async fn closing_issued_in_open_session_tx(
    tx: &mut crate::db::tx::WriteTxConn<'_>,
    fiscal_number: &str,
    closing_shift_id: ShiftId,
) -> anyhow::Result<bool> {
    let closing: Vec<(Vec<u8>, String)> = sqlx::query_as(
        "SELECT fd.document_id, fd.state FROM fiscal_documents fd \
         JOIN offline_sessions os ON os.offline_session_id = fd.offline_session_id \
         WHERE fd.fiscal_number = ? AND fd.shift_id = ? \
           AND fd.doc_type IN ('Z_REPORT', 'SHIFT_CLOSE') \
           AND fd.state IN ('OFFLINE_LOCAL_ACK', 'SENDING', 'SENT', 'KVT1', 'KVT2') \
           AND os.fiscal_number = fd.fiscal_number AND os.state = 'OPEN'",
    )
    .bind(fiscal_number)
    .bind(crate::db::types::DbShiftId(closing_shift_id))
    .fetch_all(&mut **tx)
    .await?;
    let [(document_id, state)] = closing.as_slice() else {
        return Ok(false);
    };
    if state != "SENDING" {
        return Ok(true);
    }
    use crate::services::offline_sync::drain_interrupt::hold_rests_offline;
    use crate::services::reconciliation::held_resolution::hold_needs_a_person;
    match hold_rests_offline(tx, fiscal_number).await? {
        Some((reservation_id, held)) if held == *document_id => {
            Ok(!hold_needs_a_person(tx, reservation_id).await?)
        }
        _ => Ok(false),
    }
}

/// A′.1 piece 3 — fail-closed check that a fresh-Proceed shift edge landed
/// as `Applied`.  Both edges run ONLY on the fresh-Proceed path (a re-drive
/// short-circuits at resume), on a shift this envelope just created (edge 1)
/// or the FN's single active shift (edge 8) under the FN single-writer
/// lease — so `Applied` is guaranteed and any other outcome is structural
/// drift → roll the whole `with_immediate` envelope back.
fn expect_applied(
    outcome: shifts::TransitionOutcome,
    edge: &str,
    shift_id: ShiftId,
) -> anyhow::Result<()> {
    match outcome {
        shifts::TransitionOutcome::Applied => Ok(()),
        other => Err(anyhow::anyhow!(
            "stage_acquire {edge}: shift transition not Applied ({other:?}) \
             for shift {shift_id:?}"
        )),
    }
}

/// Apply a guard rejection: append the audit row, then mark the inbox row REJECTED — or, for a
/// refusal "try again later" of a client's request, delete it (`refused_key`). No
/// `fiscal_documents` row, no lnd allocation.
async fn reject(
    tx: &mut crate::db::tx::WriteTxConn<'_>,
    try_again_key: TryAgainKey,
    request_id: &[u8; 16],
    reason: RejectionReason,
    legacy_event_type: &'static str,
    severity: Severity,
    extra_context: Option<Value>,
) -> anyhow::Result<WorkerProcessResult> {
    // MED-C4-2: derive spec §3.6 event name for W14a-2b variants.
    let event_type = spec_event_for(&reason).unwrap_or(legacy_event_type);
    // MED-C4-2: build per-spec audit payload; legacy callers pass
    // `None` and keep the minimal `{"reason": ...}` shape.
    let mut payload = json!({"reason": format!("{reason:?}")});
    if let Some(Value::Object(extras)) = extra_context {
        if let Value::Object(base) = &mut payload {
            for (k, v) in extras {
                base.insert(k, v);
            }
        }
    }
    audit_log::append_tx(
        tx,
        "ingress_inbox",
        &hex_encode(request_id),
        event_type,
        severity,
        None,
        Some(&payload.to_string()),
    )
    .await?;
    // The code the ingress answers decides: "try again later" with no document of this request
    // leaves no row (`refused_key`), everything else is recorded.
    let code = code_of(&map_rejection(&reason, *request_id));
    if !refused_key::free_refused_tx(tx, try_again_key, request_id, code).await? {
        ingress_inbox::mark_rejected_tx(tx, request_id).await?;
    }
    Ok(WorkerProcessResult::Rejected { reason })
}

/// Would the shift guard ADMIT a document of `doc_type` over a shift in `shift_state`? The guard's
/// own rule ([`check_shift_guard`], the one table), for whoever must know it before the document is
/// at the guard: the BEGIN of an offline session is minted only for a document its own guard would
/// admit, and the close reserve is judged only for one (`inline`). Pure.
pub fn shift_guard_admits(doc_type: DocType, shift_state: ShiftState, channel: Channel) -> bool {
    check_shift_guard(doc_type, shift_state, channel).is_none()
}

/// Does the register itself — the node's mode, or its shift — refuse a document of `doc_type`
/// here, whatever the clock says? Step 3a's modes and Step 4's guard ([`check_shift_guard`], under
/// the channel the mode gives), for whoever must not speak before them: a time limit
/// (`inline::enforce_time_budgets`) and the Z gate (`inline::run_z_dispatch`). The third refusal of
/// that kind — a standing suspicion about the registration (Step 3a′) — is the caller's to ask
/// (`registration_check::suspicion_stands`). Exhaustive over the modes: a new one is decided here
/// too. Pure.
pub fn register_refuses(doc_type: DocType, mode: NodeMode, shift_state: ShiftState) -> bool {
    match works_as(mode) {
        Some(channel) => !shift_guard_admits(doc_type, shift_state, channel),
        None => true,
    }
}

/// The channel a register in `mode` issues documents by; `None` — it issues none (Step 3a).
pub fn works_as(mode: NodeMode) -> Option<Channel> {
    match mode {
        NodeMode::Online => Some(Channel::Online),
        NodeMode::Offline | NodeMode::GoingOffline => Some(Channel::Offline),
        NodeMode::GoingOnline
        | NodeMode::Blocked
        | NodeMode::StopMode
        | NodeMode::CryptoDegraded
        | NodeMode::Deregistered => None,
    }
}

/// Stage 2 shift-state guard — W14a-2b Commit 4 channel-aware.
/// Returns `Some(reason)` if the (doc_type, shift_state, channel)
/// triple is forbidden, `None` if allowed.
///
/// **Order matters**: terminal / operator-action shift states are
/// matched FIRST (channel-irrelevant), then doc-type-specific arms.
/// Per spec §3.4 + §5.6:
///   - `(_, Error, _)` → `ShiftInError` (structural-breach surface).
///   - `(_, RequiresManualReconciliation, _)` → `ShiftRequiresOperatorAttention`.
///   - W14a-2b matrix: 9 doc types × 9 shift states × 2 channels = 162
///     cells.  Explicit arms cover all non-trivial pairs; catch-all
///     `ShiftNotOpen` handles the residual.
///
/// **Channel semantics:**
///   - `Channel::Online`: classical write-path.  Refused on
///     `OpenedLocalPendingDrain` for regular fiscal ops + Z_REPORT
///     (operator must wait for drain or reissue offline).
///   - `Channel::Offline`: Pattern C resilience surface.  Regular
///     fiscal ops succeed on `OpenedLocalPendingDrain` (pre-W10
///     Z_REPORT is blocked unconditionally pending coupled pool/
///     backlog/edge-7 logic).
///
/// **`ClosingLocalPendingDrain`** is the post-local-close lockout
/// (PR #62 §W10): every doc type is refused regardless of channel — except an OFFLINE
/// `SHIFT_OPEN`: the detaching open (design "a new shift during a long outage"), whose further
/// conditions are Step 5′'s.
fn check_shift_guard(
    doc_type: DocType,
    shift_state: ShiftState,
    channel: Channel,
) -> Option<RejectionReason> {
    use Channel::*;
    use DocType::*;
    use ShiftState::*;
    match (doc_type, shift_state, channel) {
        // ── Terminal / operator-action arms — channel-irrelevant ──
        (_, Error, _) => Some(RejectionReason::ShiftInError),
        (_, RequiresManualReconciliation, _) => {
            Some(RejectionReason::ShiftRequiresOperatorAttention)
        }

        // ── Shift-management ops ──
        (ShiftOpen, Closed, _) => None,
        // The detaching open — offline only.
        (ShiftOpen, ClosingLocalPendingDrain, Offline) => None,
        // NIT-C4-1 fix: spec §3.4 matrix specifies distinct refusal
        // reason for (ShiftOpen, ClosingLocalPendingDrain).  Shift is
        // mid-close, not "already open"; ShiftClosingInFlight is the
        // forensic-accurate label.
        (ShiftOpen, ClosingLocalPendingDrain, Online) => {
            Some(RejectionReason::ShiftClosingInFlight)
        }
        (ShiftOpen, _, _) => Some(RejectionReason::ShiftAlreadyOpen),
        (ShiftClose, Opened, _) => None,
        (ShiftClose, ClosingLocalPendingDrain, _) => Some(RejectionReason::ShiftClosingInFlight),
        (ZReport, Opened, _) => None,
        (ZReport, ClosingLocalPendingDrain, _) => Some(RejectionReason::ShiftClosingInFlight),
        // ── A′.3 PR-O3 slice 3 — GUARDRAIL-LIFT (deliberate, α ruling).
        // The pre-O3 blanket refusals `(ShiftClose, OLPD, _) →
        // OfflineShiftCloseNotSupported` (spec §5.7 L2) and `(ZReport, OLPD, _)
        // → ZReportBlockedBacklogDrainPending` (pre-W10, operator correction #3
        // 2026-05-19) are REPLACED by the channel-aware pair below — the
        // "coupled pool/backlog/edge-7 logic" those guardrails reserved room
        // for.  Offline channel: close of an OLPD shift is SUPPORTED (edge 7,
        // OLPD → CLPD — the "full offline day" close; the local-Z aggregates
        // over the shift's OLA backlog, C10-pinned).  Online channel: the
        // operator must let the drain converge first (edge 5) — refused with
        // the same typed shape as the regular-op OLPD arm above.
        (ShiftClose | ZReport, OpenedLocalPendingDrain, Offline) => None,
        (ShiftClose | ZReport, OpenedLocalPendingDrain, Online) => {
            Some(RejectionReason::ShiftOpenPendingDrainOpRefused)
        }
        // ShiftClose / ZReport against `Closed` — shift is terminal,
        // operator should issue ShiftOpen first.
        (ShiftClose | ZReport, Closed, _) => Some(RejectionReason::ShiftNotOpen {
            current: shift_state,
        }),

        // ── Mid-transition (Created / Opening / Closing) — block all.
        (_, Created | Opening | Closing, _) => Some(RejectionReason::ShiftNotOpen {
            current: shift_state,
        }),

        // ── B10 offline-session boundary docs — gateway-INTERNAL, offline
        //    channel only.  They are minted by the drain-handshake seam, never
        //    by an operator/ingress request:
        //      - BEGIN is lazily minted as the FIRST offline doc of a session,
        //        BEFORE that doc.  When the first offline doc is a SELL/RETURN the
        //        shift is already `Opened`/`OpenedLocalPendingDrain`; when it is a
        //        Pattern-C offline SHIFT_OPEN, the shift is still `Closed` (the
        //        SHIFT_OPEN has not created it yet) — so the BEGIN must be admitted
        //        in `Closed` too (review Finding B).  `Created`/`Opening`/`Closing`
        //        stay blocked by the mid-transition arm above.
        //      - END is minted at drain finalize (shift `Opened` /
        //        `OpenedLocalPendingDrain` / `ClosingLocalPendingDrain`).
        //    An online-channel attempt (none in production) or a wrong shift state
        //    refuses fail-closed with the pending-drain shape.
        (OfflineSessionBegin, Closed | Opened | OpenedLocalPendingDrain, Offline) => None,
        (
            OfflineSessionEnd,
            Opened | OpenedLocalPendingDrain | ClosingLocalPendingDrain,
            Offline,
        ) => None,
        (OfflineSessionBegin | OfflineSessionEnd, _, _) => {
            Some(RejectionReason::ShiftOpenPendingDrainOpRefused)
        }

        // ── Regular fiscal ops in Opened — channel-irrelevant happy.
        // EPZ (CashAdvanceEpz) rides the same admission arms as ServiceOut.
        (
            Sell | Return | ServiceIn | ServiceOut | CashWithdrawal | CashAdvanceEpz | XReport,
            Opened,
            _,
        ) => None,

        // ── Regular fiscal ops in Closed — channel-irrelevant refusal.
        (
            Sell | Return | ServiceIn | ServiceOut | CashWithdrawal | CashAdvanceEpz | XReport,
            Closed,
            _,
        ) => Some(RejectionReason::ShiftNotOpen {
            current: shift_state,
        }),

        // ── W14a-2b channel-aware OpenedLocalPendingDrain ──
        // Offline channel: Pattern C resilience surface — allowed.
        (
            Sell | Return | ServiceIn | ServiceOut | CashWithdrawal | CashAdvanceEpz | XReport,
            OpenedLocalPendingDrain,
            Offline,
        ) => None,
        // Online channel: operator should reissue offline or wait
        // for drain — refused with typed audit shape.
        (
            Sell | Return | ServiceIn | ServiceOut | CashWithdrawal | CashAdvanceEpz | XReport,
            OpenedLocalPendingDrain,
            Online,
        ) => Some(RejectionReason::ShiftOpenPendingDrainOpRefused),

        // ── ClosingLocalPendingDrain — post-local-close lockout ──
        // ALL regular fiscal ops refused (PR #62 §W10).  Channel-
        // irrelevant — once a Z-report has been locally acked, no
        // further sale-flavour ops accepted regardless of channel.
        (
            Sell | Return | ServiceIn | ServiceOut | CashWithdrawal | CashAdvanceEpz | XReport,
            ClosingLocalPendingDrain,
            _,
        ) => Some(RejectionReason::PostLocalCloseSaleRefused),
    }
}

/// S1 (operator decisions 2026-12-16) — the audit event of a SALE carrying a stamp an EARLIER
/// receipt holds: the sale is issued as before; the row names, for each such stamp, the earlier
/// receipt's register, local number, state and business time. The next step (S2) refuses it.
pub const EXCISE_STAMP_RESALE_OBSERVED: &str = "EXCISE_STAMP_RESALE_OBSERVED";

/// S1 — the audit event (CRITICAL) of a SALE / RETURN whose stamps could not all be read or
/// recorded in the ledger; the receipt is issued as before.
pub const EXCISE_STAMP_LEDGER_FAILED: &str = "EXCISE_STAMP_LEDGER_FAILED";

/// The savepoint the S1 ledger steps run under, inside `stage_acquire`'s transaction.
const EXCISE_SAVEPOINT_OPEN: &str = "SAVEPOINT excise_stamp_ledger";
const EXCISE_SAVEPOINT_RELEASE: &str = "RELEASE excise_stamp_ledger";
const EXCISE_SAVEPOINT_UNDO: &str = "ROLLBACK TO excise_stamp_ledger";

/// How many failures (and stamps) one `EXCISE_STAMP_LEDGER_FAILED` row lists, and how much of
/// each failure's text it quotes.
const EXCISE_MAX_LISTED: usize = 10;
const EXCISE_DETAIL_CHARS: usize = 160;

/// S1 — what the look-up found: the register's mode (the ledger's scope; `None` — it could not be
/// read, so nothing can be recorded), for a SALE every stamp an earlier receipt holds with who
/// holds it, and the look-up's failure, if it failed (the marks are still written, without
/// `admitted_over`).
#[derive(Debug)]
struct ExciseLookUp {
    scope: Option<FiscalMode>,
    held: Vec<(String, HeldBy)>,
    failed: Option<String>,
}

async fn excise_savepoint_open(tx: &mut crate::db::tx::WriteTxConn<'_>) -> anyhow::Result<()> {
    sqlx::query(EXCISE_SAVEPOINT_OPEN)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Close the S1 savepoint over a step's result. `Ok` — released, the step's rows stay. `Err` —
/// rolled back to the savepoint (the step's rows, if any, undone; everything else of the
/// transaction kept) and released: the failure is returned as text for the CRITICAL row, and the
/// receipt goes on.
///
/// Why a savepoint, and why this is safe: a failed statement inside a SQLite transaction undoes
/// only itself and the transaction stays open, so the rest of `stage_acquire` can go on; the
/// savepoint makes the step all-or-nothing (no half of a receipt's marks). The only failures that
/// end the transaction itself (a full disk, an I/O error, out of memory) take the savepoint with
/// it — then `ROLLBACK TO` fails and that error ends the receipt exactly as the next statement of
/// the transaction would have: nothing is committed half-way.
async fn excise_savepoint_settle<T>(
    tx: &mut crate::db::tx::WriteTxConn<'_>,
    step: sqlx::Result<T>,
) -> anyhow::Result<Result<T, String>> {
    match step {
        Ok(v) => {
            sqlx::query(EXCISE_SAVEPOINT_RELEASE)
                .execute(&mut **tx)
                .await?;
            Ok(Ok(v))
        }
        Err(e) => {
            sqlx::query(EXCISE_SAVEPOINT_UNDO)
                .execute(&mut **tx)
                .await?;
            sqlx::query(EXCISE_SAVEPOINT_RELEASE)
                .execute(&mut **tx)
                .await?;
            Ok(Err(e.to_string()))
        }
    }
}

/// S1, Step 6b⁵ — read the register's scope, then (a SALE only) look the stamps up, each under the
/// savepoint. A failed step is undone and named in [`ExciseLookUp::failed`]; the receipt goes on.
async fn excise_look_up(
    tx: &mut crate::db::tx::WriteTxConn<'_>,
    fn_id: &str,
    kind: DocumentMarkKind,
    stamps: &[String],
) -> anyhow::Result<ExciseLookUp> {
    excise_savepoint_open(tx).await?;
    let scope = excise_stamp_marks::register_mode_tx(tx, fn_id).await;
    let scope = match excise_savepoint_settle(tx, scope).await? {
        Ok(scope) => scope,
        Err(detail) => {
            return Ok(ExciseLookUp {
                scope: None,
                held: Vec::new(),
                failed: Some(detail),
            })
        }
    };
    // A RETURN is never judged.
    if kind != DocumentMarkKind::Sold {
        return Ok(ExciseLookUp {
            scope: Some(scope),
            held: Vec::new(),
            failed: None,
        });
    }
    excise_savepoint_open(tx).await?;
    let held = excise_held(tx, scope, stamps).await;
    Ok(match excise_savepoint_settle(tx, held).await? {
        Ok(held) => ExciseLookUp {
            scope: Some(scope),
            held,
            failed: None,
        },
        Err(detail) => ExciseLookUp {
            scope: Some(scope),
            held: Vec::new(),
            failed: Some(detail),
        },
    })
}

async fn excise_held(
    tx: &mut crate::db::tx::WriteTxConn<'_>,
    scope: FiscalMode,
    stamps: &[String],
) -> sqlx::Result<Vec<(String, HeldBy)>> {
    let mut held = Vec::new();
    for stamp in stamps {
        if let Some(by) = excise_stamp_marks::holding_mark_tx(tx, scope, stamp).await? {
            held.push((stamp.clone(), by));
        }
    }
    Ok(held)
}

/// The marks step: write the document's marks, then count what is there — `(expected, present)`.
async fn excise_write_marks(
    tx: &mut crate::db::tx::WriteTxConn<'_>,
    scope: FiscalMode,
    fn_id: &str,
    document_id: DocumentId,
    kind: DocumentMarkKind,
    stamps: &[String],
    admitted_over: &BTreeMap<String, i64>,
) -> sqlx::Result<(i64, i64)> {
    let expected = excise_stamp_marks::insert_marks_tx(
        tx,
        scope,
        fn_id,
        document_id,
        kind,
        stamps,
        admitted_over,
    )
    .await?;
    let present = excise_stamp_marks::count_document_marks_tx(tx, document_id).await?;
    Ok((expected, present))
}

/// The failures a CRITICAL row lists: at most [`EXCISE_MAX_LISTED`], each quoted to
/// [`EXCISE_DETAIL_CHARS`] characters, then "and N more".
fn excise_listed_failures(failures: &[(&'static str, String)]) -> Vec<Value> {
    let mut listed: Vec<Value> = failures
        .iter()
        .take(EXCISE_MAX_LISTED)
        .map(|(step, detail)| {
            json!({
                "step": step,
                "detail": excise_stamp_marks::capped(detail, EXCISE_DETAIL_CHARS),
            })
        })
        .collect();
    if failures.len() > EXCISE_MAX_LISTED {
        listed.push(json!({
            "step": "more",
            "detail": format!("and {} more", failures.len() - EXCISE_MAX_LISTED),
        }));
    }
    listed
}

/// S1, Step 8″ — record what the look-up found for the document just inserted, each write under
/// the savepoint: the observation row (a resale), the marks (then counted: a mark skipped
/// silently is a failure too), and one CRITICAL row naming everything that could not be read,
/// looked up or recorded. A failed write is undone on its own and logged; nothing here refuses or
/// fails the receipt. An error returned is one the transaction itself could not survive.
#[allow(clippy::too_many_arguments)]
async fn excise_record(
    tx: &mut crate::db::tx::WriteTxConn<'_>,
    fn_id: &str,
    document_id: DocumentId,
    lnd: i64,
    business_ts: &str,
    kind: DocumentMarkKind,
    stamps: &PayloadStamps,
    looked: Option<ExciseLookUp>,
) -> anyhow::Result<()> {
    let document_hex = hex_encode(document_id.as_bytes());
    let mut failures: Vec<(&'static str, String)> = stamps
        .unreadable
        .iter()
        .map(|detail| ("read", detail.clone()))
        .collect();
    if let Some(found) = looked {
        if let Some(detail) = found.failed {
            failures.push(("look_up", detail));
        }
        if !found.held.is_empty() {
            let observed: Vec<Value> = found
                .held
                .iter()
                .map(|(stamp, by)| {
                    json!({
                        "stamp": stamp,
                        "earlier_mark_id": by.mark_id,
                        "earlier_holders": by.holders,
                        "earlier_fiscal_number": by.fiscal_number,
                        "earlier_lnd": by.lnd,
                        "earlier_state": by.state.map(|s| s.as_str()),
                        "earlier_offline": by.offline_origin,
                        "earlier_business_ts": by.business_ts,
                    })
                })
                .collect();
            let payload = json!({
                "fn": fn_id,
                "document_id": document_hex,
                "lnd": lnd,
                "business_ts": business_ts,
                "stamps": observed,
            })
            .to_string();
            excise_savepoint_open(tx).await?;
            let written = audit_log::append_tx(
                tx,
                "fiscal_number",
                fn_id,
                EXCISE_STAMP_RESALE_OBSERVED,
                Severity::Warning,
                None,
                Some(&payload),
            )
            .await;
            if let Err(detail) = excise_savepoint_settle(tx, written).await? {
                tracing::error!(
                    fiscal_number = %fn_id,
                    document_id = %document_hex,
                    error = %detail,
                    "excise resale observation row not written; the receipt goes on"
                );
                failures.push(("observe", detail));
            }
        }
        if let Some(scope) = found.scope {
            let admitted_over: BTreeMap<String, i64> = found
                .held
                .iter()
                .map(|(stamp, by)| (stamp.clone(), by.mark_id))
                .collect();
            excise_savepoint_open(tx).await?;
            let recorded = excise_write_marks(
                tx,
                scope,
                fn_id,
                document_id,
                kind,
                &stamps.stamps,
                &admitted_over,
            )
            .await;
            match excise_savepoint_settle(tx, recorded).await? {
                Ok((expected, present)) if present < expected => failures.push((
                    "record",
                    format!(
                        "{} of {expected} marks were not written",
                        expected - present
                    ),
                )),
                Ok(_) => {}
                Err(detail) => failures.push(("record", detail)),
            }
        }
    }
    if !failures.is_empty() {
        let listed = excise_listed_failures(&failures);
        let failed = Value::Array(listed.clone()).to_string();
        tracing::error!(
            fiscal_number = %fn_id,
            document_id = %document_hex,
            failures = %failed,
            "excise stamps of a receipt not recorded in the ledger; the receipt goes on"
        );
        let payload = json!({
            "fn": fn_id,
            "document_id": document_hex,
            "lnd": lnd,
            "kind": kind.as_str(),
            "stamp_count": stamps.stamps.len(),
            "stamps": stamps.stamps.iter().take(EXCISE_MAX_LISTED).collect::<Vec<_>>(),
            "failures": listed,
        })
        .to_string();
        excise_savepoint_open(tx).await?;
        let written = audit_log::append_tx(
            tx,
            "fiscal_number",
            fn_id,
            EXCISE_STAMP_LEDGER_FAILED,
            Severity::Critical,
            None,
            Some(&payload),
        )
        .await;
        if let Err(detail) = excise_savepoint_settle(tx, written).await? {
            // Nothing further to fall back to: this log line is the last record.
            tracing::error!(
                fiscal_number = %fn_id,
                document_id = %document_hex,
                error = %detail,
                "the excise ledger failure row was not written either; the receipt goes on"
            );
        }
    }
    Ok(())
}

fn hex_encode(bytes: &[u8]) -> String {
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut acc, b| {
            use std::fmt::Write;
            let _ = write!(acc, "{b:02x}");
            acc
        })
}

#[cfg(test)]
mod excise_listed_failures_tests {
    //! The CRITICAL row's list of failures: whole up to the limit, and the "and N more" line
    //! only when something was really left out.
    use super::*;

    fn failures(n: usize) -> Vec<(&'static str, String)> {
        (0..n).map(|i| ("marks", format!("failure {i}"))).collect()
    }

    #[test]
    fn exactly_the_limit_of_failures_is_listed_whole_with_no_more_line() {
        let listed = excise_listed_failures(&failures(EXCISE_MAX_LISTED));
        assert_eq!(listed.len(), EXCISE_MAX_LISTED, "{listed:?}");
        assert!(listed.iter().all(|row| row["step"] != "more"), "{listed:?}");
    }

    #[test]
    fn one_failure_over_the_limit_adds_the_more_line_counting_one() {
        let listed = excise_listed_failures(&failures(EXCISE_MAX_LISTED + 1));
        assert_eq!(listed.len(), EXCISE_MAX_LISTED + 1, "{listed:?}");
        assert_eq!(
            listed[EXCISE_MAX_LISTED],
            json!({"step": "more", "detail": "and 1 more"})
        );
    }
}

#[cfg(test)]
mod channel_aware_matrix_tests {
    //! W14a-2b Commit 7 §3 — pure-function 162-cell coverage matrix
    //! for [`check_shift_guard`].  9 DocType × 9 ShiftState × 2
    //! Channel = 162 cells; each cell has an explicit verdict
    //! locked by [`expected_outcome`].
    //!
    //! Pins spec §3.4 matrix contract: every channel-aware refusal
    //! variant + every happy-path None is verified per-cell, NOT
    //! via group fallthroughs.  Future matrix edits MUST update
    //! [`expected_outcome`] in lockstep with the production arm.
    //!
    //! Run with `cargo test -p prro --features test-support
    //! channel_aware_matrix`.
    use super::*;

    const ALL_DOC_TYPES: &[DocType] = &[
        DocType::ShiftOpen,
        DocType::ShiftClose,
        DocType::Sell,
        DocType::Return,
        DocType::ServiceIn,
        DocType::ServiceOut,
        DocType::CashWithdrawal,
        DocType::CashAdvanceEpz,
        DocType::XReport,
        DocType::ZReport,
    ];
    const ALL_SHIFT_STATES: &[ShiftState] = &[
        ShiftState::Created,
        ShiftState::Opening,
        ShiftState::OpenedLocalPendingDrain,
        ShiftState::Opened,
        ShiftState::ClosingLocalPendingDrain,
        ShiftState::Closing,
        ShiftState::Closed,
        ShiftState::RequiresManualReconciliation,
        ShiftState::Error,
    ];
    const ALL_CHANNELS: &[Channel] = &[Channel::Online, Channel::Offline];

    /// Independent re-implementation of the spec §3.4 matrix used as
    /// the test oracle.  Authoritative `check_shift_guard` MUST agree
    /// with this verdict per cell.
    fn expected_outcome(doc: DocType, state: ShiftState, ch: Channel) -> Option<RejectionReason> {
        use Channel::*;
        use DocType::*;
        use ShiftState::*;
        // Terminal / operator-action arms — channel-irrelevant.
        match state {
            Error => return Some(RejectionReason::ShiftInError),
            RequiresManualReconciliation => {
                return Some(RejectionReason::ShiftRequiresOperatorAttention)
            }
            _ => {}
        }
        // Shift-management surfaces.
        match (doc, state) {
            (ShiftOpen, Closed) => return None,
            // The detaching open: offline only.
            (ShiftOpen, ClosingLocalPendingDrain) if ch == Offline => return None,
            (ShiftOpen, ClosingLocalPendingDrain) => {
                return Some(RejectionReason::ShiftClosingInFlight)
            }
            (ShiftOpen, _) => return Some(RejectionReason::ShiftAlreadyOpen),
            (ShiftClose, Opened) => return None,
            (ShiftClose, ClosingLocalPendingDrain) => {
                return Some(RejectionReason::ShiftClosingInFlight)
            }
            (ZReport, Opened) => return None,
            (ZReport, ClosingLocalPendingDrain) => {
                return Some(RejectionReason::ShiftClosingInFlight)
            }
            // A′.3 PR-O3 slice 3: (ShiftClose|ZReport, OpenedLocalPendingDrain)
            // is now CHANNEL-AWARE — handled in the channel section below
            // (Offline → None / edge 7; Online → refused pending drain).
            (ShiftClose | ZReport, Closed) => {
                return Some(RejectionReason::ShiftNotOpen { current: state })
            }
            _ => {}
        }
        // Mid-transition channel-irrelevant.
        if matches!(state, Created | Opening | Closing) {
            return Some(RejectionReason::ShiftNotOpen { current: state });
        }
        // Regular fiscal ops.
        match (doc, state, ch) {
            (
                Sell | Return | ServiceIn | ServiceOut | CashWithdrawal | CashAdvanceEpz | XReport,
                Opened,
                _,
            ) => None,
            (
                Sell | Return | ServiceIn | ServiceOut | CashWithdrawal | CashAdvanceEpz | XReport,
                Closed,
                _,
            ) => Some(RejectionReason::ShiftNotOpen { current: state }),
            (
                Sell | Return | ServiceIn | ServiceOut | CashWithdrawal | CashAdvanceEpz | XReport,
                OpenedLocalPendingDrain,
                Offline,
            ) => None,
            (
                Sell | Return | ServiceIn | ServiceOut | CashWithdrawal | CashAdvanceEpz | XReport,
                OpenedLocalPendingDrain,
                Online,
            ) => Some(RejectionReason::ShiftOpenPendingDrainOpRefused),
            (
                Sell | Return | ServiceIn | ServiceOut | CashWithdrawal | CashAdvanceEpz | XReport,
                ClosingLocalPendingDrain,
                _,
            ) => Some(RejectionReason::PostLocalCloseSaleRefused),
            // A′.3 PR-O3 slice 3 (guardrail-lift, edge 7): offline close of an
            // OpenedLocalPendingDrain shift is SUPPORTED; online stays refused
            // pending drain (mirror of the regular-op OLPD arms above).
            (ShiftClose | ZReport, OpenedLocalPendingDrain, Offline) => None,
            (ShiftClose | ZReport, OpenedLocalPendingDrain, Online) => {
                Some(RejectionReason::ShiftOpenPendingDrainOpRefused)
            }
            _ => unreachable!("matrix oracle: unhandled cell ({doc:?}, {state:?}, {ch:?})"),
        }
    }

    #[test]
    fn check_shift_guard_matches_oracle_for_all_162_cells() {
        let mut total = 0usize;
        let mut none_count = 0usize;
        let mut some_count = 0usize;
        for &doc in ALL_DOC_TYPES {
            for &state in ALL_SHIFT_STATES {
                for &ch in ALL_CHANNELS {
                    let actual = check_shift_guard(doc, state, ch);
                    let expected = expected_outcome(doc, state, ch);
                    assert_eq!(
                        actual, expected,
                        "cell ({doc:?}, {state:?}, {ch:?}): \
                         actual {actual:?} != expected {expected:?}"
                    );
                    total += 1;
                    match actual {
                        Some(_) => some_count += 1,
                        None => none_count += 1,
                    }
                }
            }
        }
        assert_eq!(
            total, 180,
            "matrix MUST cover 10 doc_types × 9 shift_states × 2 channels = 180"
        );
        // Drift-guard: pin the absolute None vs Some split to catch
        // accidental matrix widening / narrowing.
        // Allowed (None) cells:
        // - (ShiftOpen, Closed, _) → 2
        // - (ShiftOpen, ClosingLocalPendingDrain, Offline) → 1  (the detaching open)
        // - (ShiftClose, Opened, _) → 2
        // - (ZReport, Opened, _) → 2
        // - (Sell|Return|ServiceIn|ServiceOut|CashWithdrawal|CashAdvanceEpz|XReport, Opened, _) → 7×2 = 14
        // - (Sell|Return|ServiceIn|ServiceOut|CashWithdrawal|CashAdvanceEpz|XReport, OpenedLocalPendingDrain, Offline) → 7×1 = 7
        // - (ShiftClose, OpenedLocalPendingDrain, Offline) → 1  (A′.3 PR-O3 slice 3 edge 7)
        // - (ZReport, OpenedLocalPendingDrain, Offline) → 1     (A′.3 PR-O3 slice 3 edge 7)
        // Total None = 30; Some = 180 - 30 = 150.
        assert_eq!(
            none_count, 30,
            "spec §3.4 + PR-O3 edge 7 + EPZ + the detaching open: happy-path None cells"
        );
        assert_eq!(some_count, 150, "refusal cells");
    }

    #[test]
    fn matrix_constants_have_exactly_expected_arity() {
        // Drift guard: if a new DocType / ShiftState lands, the
        // matrix above MUST be updated.  Pinning arity here breaks
        // the matrix test loud + early.
        assert_eq!(ALL_DOC_TYPES.len(), 10, "M3b W14a-1 + EPZ: 10 doc types");
        assert_eq!(ALL_SHIFT_STATES.len(), 9, "M3b W14a-1: 9 shift states");
        assert_eq!(ALL_CHANNELS.len(), 2, "W14a-2b Commit 4: Online / Offline");
    }
}
