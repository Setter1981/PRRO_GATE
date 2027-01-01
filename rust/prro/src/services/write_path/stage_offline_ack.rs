//! M3b W7a — `stage_offline_ack`: Pattern C step 1 (pre-send local ack).
//!
//! Post-sign, pre-send write-path branch invoked when the node is in
//! `Offline` / `GoingOffline` mode.  In ONE `with_immediate`
//! envelope (BEGIN IMMEDIATE) the stage:
//!
//!   1. Re-reads `node_state` (fresh snapshot; any earlier
//!      WorkerContext copy may be stale w.r.t. a concurrent
//!      shift-close or node-mode flip).
//!   2. Validates node mode ∈ {Offline, GoingOffline}.
//!   3. Validates shift state == Opened.
//!   4. Reads the FN's currently-active OPEN offline session.
//!   5. **Pre-checks doc state + FN match** (operator W7 Round 1
//!      LOW/MED fix, 2026-05-15): reads the doc's `(state,
//!      fiscal_number)` and surfaces typed `Refused(DocNotFound)`
//!      / `Refused(DocStateConflict)` BEFORE any code touch.  Also
//!      doubles as the cross-FN guard (operator W7 Round 1 HIGH-2
//!      fix) — caller-supplied `fiscal_number` MUST match the
//!      doc's persisted FN.
//!   6. Acquires an unconsumed code from the FN pool via W5's
//!      `acquire_code_tx` (atomic single-statement CAS).
//!   7. Transitions `Signed → OfflineLocalAck` stamping
//!      `offline_fiscal_no = code_lnd`,
//!      `offline_fiscal_date = consumed_at`,
//!      `offline_session_id = session_id` in one UPDATE (W7 helper
//!      `transition_to_offline_local_ack_tx`).  The helper's
//!      UPDATE WHERE clause filters on `fiscal_number` too —
//!      defence-in-depth on the pre-check.
//!   8. Emits `OFFLINE_LOCAL_ACK_APPLIED` audit on success;
//!      `OFFLINE_ACK_REFUSED` audit on validation refusal.
//!
//! ## Invariant preservation
//!
//! - **I1** (no foreign IO inside write tx): no DPS / crypto /
//!   transport calls in the envelope; only SQL writes through
//!   `WriteTxConn`.  `IN_WITH_IMMEDIATE` task-local marker is
//!   active throughout the closure body — any substrate entry
//!   point's `assert_not_in_with_immediate` guard would catch a
//!   leak.
//! - **I2** (one FN, one writer): BEGIN IMMEDIATE serialises
//!   writers on the SQLite RESERVED lock.
//! - **I4** (idempotency): re-invocation after `Applied` sees the
//!   doc in `OfflineLocalAck`; Step 5 pre-check catches it BEFORE
//!   `acquire_code_tx`, returns typed `Refused(DocStateConflict)`,
//!   audit emits `OFFLINE_ACK_REFUSED`; the original `Applied`
//!   artefact stays intact AND the code pool is never touched on
//!   the retry.  Three defence-in-depth layers: (a) Step 5 pre-
//!   check, (b) helper UPDATE WHERE state='SIGNED', (c) W4 partial
//!   UNIQUE `ux_offline_codes_consumed_by_doc`.
//! - **I5** (offline bounded by codes): refusal paths leave the
//!   code pool UNTOUCHED — `acquire_code_tx` is only invoked
//!   after all validations pass.  Code-pool exhaustion surfaces
//!   as the W5 typed `CodePoolExhausted` propagating up — caller
//!   responsibility (W7 returns Err, caller decides STOP_MODE).
//! - **I8** (state-machine correctness): transition gated by the
//!   W6-locked `(Signed, OfflineLocalAck)` whitelist edge.  No
//!   raw state writes outside the helper.
//!
//! ## Scope discipline (operator W7 review pin)
//!
//! - W7a (this module) emits `OFFLINE_LOCAL_ACK`; it does NOT
//!   advance docs to `Sending` / `Cancelled`.  Those W6-added
//!   edges are W9's responsibility (return-online backlog drain).
//! - `stage_finalize` and `stage_send` are untouched.
//! - This stage takes `(pool, doc_id, fiscal_number)` directly;
//!   it does NOT extend `WorkerContext`.
//! - **W7b (mandatory follow-up)**: dispatcher wiring that calls
//!   this stage from ingress + boot_phase + app paths, plus the
//!   `write_path_dispatcher_post_sign` integration test per plan
//!   §Task 7 line 524.  W7a delivers the stage primitive in
//!   isolation; "M3b §Task 7 closed" requires both W7a (this PR)
//!   AND W7b merged.

use crate::db::models::enums::{DocState, DocType, NodeMode, Severity, ShiftState};
use crate::db::models::ids::{DocumentId, OfflineSessionId};
use crate::db::repositories::audit_log;
use crate::db::repositories::fiscal_documents::{self as fd, TransitionOutcome};
use crate::db::repositories::node_state;
use crate::db::repositories::offline_sessions;
use crate::db::tx::{with_immediate, WriteTxConn};
use crate::services::write_path::types::hex_encode_lower as hex_lower;
use serde_json::json;
use sqlx::SqlitePool;

/// Outcome of `stage_offline_ack::run`.
///
/// `Refused` carries a [`RefusalReason`] enum variant — typed
/// surface for callers that need to branch on the structural
/// condition without string-matching audit payloads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OfflineAckOutcome {
    /// Happy path — code acquired, doc transitioned to
    /// OFFLINE_LOCAL_ACK, audit emitted.
    Applied {
        document_id: DocumentId,
        code_lnd: i64,
        consumed_at: String,
        offline_session_id: OfflineSessionId,
    },
    /// Validation refused the offline ack.  Doc state remains
    /// `Signed`; no code consumed.  The corresponding
    /// `OFFLINE_ACK_REFUSED` audit row IS emitted (operationally
    /// important — operators reviewing why offline emission
    /// failed see the audit trail).
    Refused(RefusalReason),
}

/// Structural reasons the stage may refuse an offline ack.
///
/// `NodeNotOffline` / `ShiftNotOpened` / `NoActiveSession` are
/// operational conditions the dispatcher may react to (e.g.,
/// route back to online path or surface to operator).
/// `DocStateConflict` / `CrossFnMismatch` / `DocNotFound` are
/// pre-check failures, carrying observed values for audit
/// forensics (operator W7 Round 2 LOW-4 fix, 2026-05-16).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefusalReason {
    /// Node mode is not `Offline` or `GoingOffline`.  Carries the
    /// observed mode for forensic clarity.
    NodeNotOffline { mode: NodeMode },
    /// Shift state is not `Opened`.  Carries the observed state.
    ShiftNotOpened { current: ShiftState },
    /// No `OPEN` offline session exists for this FN.  Either no
    /// session was ever opened, or the session is in `OPENING`
    /// (race) / `DRAINING` (W9 drain in progress) / `CLOSED` /
    /// `ABORTED` terminal states.
    NoActiveSession,
    /// Step 5 pre-check found the doc in a state other than
    /// `Signed` (FN matches the caller's FN).  Concurrent state
    /// change (e.g., admin override) or idempotent replay —
    /// caller may re-route the doc per the observed state.
    /// `observed_state` is the SQLite-text form (e.g.,
    /// `"OFFLINE_LOCAL_ACK"`, `"PREPARED"`).
    DocStateConflict { observed_state: String },
    /// Step 5 pre-check found the doc but with a different
    /// `fiscal_number` than the caller passed.  Operationally a
    /// caller bug (mis-passed FN) or, worse, an attempt at cross-
    /// FN attribution.  Distinct variant from `DocStateConflict`
    /// per operator W7 Round 2 LOW-4 — fiscal integrity violation
    /// deserves its own audit signal.
    CrossFnMismatch { observed_fiscal_number: String },
    /// Step 5 pre-check did not find the doc row.  Programming
    /// bug or DB corruption — the doc should exist because stage 3
    /// just signed it.
    DocNotFound,
    /// Step 6 `acquire_code_tx` found NO available offline code for
    /// the FN (the pool is exhausted).  A LEGITIMATE operational
    /// refusal (not a race/structural bug) — surfaced as a TYPED
    /// `Refused` instead of the former raw-anyhow Err so the caller
    /// aborts the doc + maps a precise `OFFLINE_CODE_POOL_EXHAUSTED`
    /// refusal rather than the catch-all `DISPATCH_INTERNAL`.  The
    /// code pool is left untouched (the CAS acquired nothing).
    CodePoolExhausted,
    /// B9 (merge-blocker fix) — the SIGNED offline doc was NOT stamped at
    /// sign (`offline_dps_code IS NULL`), so its SIGNED BYTES carry a BARE
    /// `<MAC>` (no `ID` attribute).  Such a doc can NEVER validly drain (DPS
    /// `-9 "not ID in MAC"`), so it MUST NOT become a drainable
    /// `OFFLINE_LOCAL_ACK`.  `stage_offline_ack` refuses it AND aborts it
    /// terminally IN-ENVELOPE (`SIGNED → Aborted`, code pool untouched) — the
    /// doc is already terminal when this refusal is returned, so neither the
    /// inline nor the boot caller needs to abort it (both tolerate a `Refused`
    /// whose doc is already `Aborted`).  This enforces the B9 invariant:
    /// `stage_offline_ack` produces `OFFLINE_LOCAL_ACK` ONLY from the readback
    /// (stamped-at-sign) path.  The pre-B9 "offline-ack acquires the code"
    /// fallback is gone — all offline issuance stamping happens at
    /// `stage_sign` (so the code is in the signed bytes as `<MAC ID>`).
    UnstampedBareMacAbort,
}

/// Public entry point for the offline ack branch.
///
/// Takes `doc_id` + `fiscal_number` directly rather than a full
/// `WorkerContext` snapshot.  The dispatcher (production wiring,
/// out of W7 scope) is responsible for extracting these from its
/// `WorkerContext` and calling here.  This decoupling keeps the
/// stage self-contained for direct testing and avoids carrying
/// `WorkerContext`'s many unread fields through the envelope
/// boundary.
///
/// No `ctx` parameter — the offline branch invokes no substrates
/// (crypto / transport).
///
/// Returns `anyhow::Result<OfflineAckOutcome>` — refusals are
/// `Ok(Refused(reason))`, not `Err`.  `Err` only on genuine
/// failures (DB error, code pool exhausted, etc.) that need to
/// propagate to the caller and roll back the envelope.
pub async fn run(
    pool: &SqlitePool,
    doc_id: DocumentId,
    fiscal_number: &str,
) -> anyhow::Result<OfflineAckOutcome> {
    let fn_owned = fiscal_number.to_string();

    let fn_id_for_envelope = fn_owned.clone();
    with_immediate(pool, move |tx| {
        let fn_id = fn_id_for_envelope;
        Box::pin(async move {
            // CS-3 S7-2 — fail-closed FN fence: refuse the offline-ack issuance
            // (Signed→OfflineLocalAck CAS + chain-seed advance) while a delivery
            // reservation is in-flight — except a drain hold resting under an
            // interrupted drain (bd `PRRO_GATE-e69` step 3, the one exemption).
            if crate::services::offline_sync::drain_interrupt::offline_issuance_fenced_tx(
                tx, &fn_id,
            )
            .await?
            {
                return Err(anyhow::anyhow!(
                    "stage_offline_ack refused: FN {fn_id} has an active delivery reservation (S7-2 fence)"
                ));
            }
            // ─── Step 1: re-read node_state (fresh snapshot) ────────
            let ns = match node_state::get_tx(tx, &fn_id).await? {
                Some(ns) => ns,
                None => {
                    // node_state row missing — invariant breach (FN
                    // must be bootstrapped before any doc can reach
                    // stage_sign).  Surface as NoActiveSession refusal
                    // — closest operational semantic.
                    return audit_and_return_refused(
                        tx,
                        doc_id,
                        &fn_id,
                        RefusalReason::NoActiveSession,
                    )
                    .await;
                }
            };

            // ─── Step 2: validate node mode ─────────────────────────
            if !matches!(ns.mode, NodeMode::Offline | NodeMode::GoingOffline) {
                return audit_and_return_refused(
                    tx,
                    doc_id,
                    &fn_id,
                    RefusalReason::NodeNotOffline { mode: ns.mode },
                )
                .await;
            }

            // ─── Step 2b: read doc inputs (W14a-2b Commit 6 §3.7) ───
            //
            // Defence-in-depth (operator correction #4): read doc_type
            // + state + fiscal_number BEFORE shift-state validation so
            // we can scope the shift-state allowlist by doc_type —
            // regular fiscal docs accept {Opened | OpenedLocalPendingDrain};
            // since A′.3 PR-O3 the shift-management docs accept exactly the
            // state their acquire edge leaves the shift in (SHIFT_OPEN →
            // OpenedLocalPendingDrain, edge 2; SHIFT_CLOSE / Z_REPORT →
            // ClosingLocalPendingDrain, edges 9/7).  Without this, an
            // arbitrary upstream caller could route a doc through the
            // offline-ack path in a state its lifecycle never produces —
            // defeating the §3.4 matrix contract.
            //
            // Returned `inputs.state` is the pre-CAS observation;
            // surfaces typed `DocStateConflict` if not SIGNED.
            let inputs = match fd::fetch_offline_ack_inputs_tx(tx, doc_id).await? {
                Some(i) => i,
                None => {
                    return audit_and_return_refused(
                        tx,
                        doc_id,
                        &fn_id,
                        RefusalReason::DocNotFound,
                    )
                    .await;
                }
            };
            // Cross-FN guard (operator W7 Round 1 HIGH-2 + Round 2
            // LOW-4): caller passed FN_B but doc belongs to FN_A.
            if inputs.fiscal_number != fn_id {
                return audit_and_return_refused(
                    tx,
                    doc_id,
                    &fn_id,
                    RefusalReason::CrossFnMismatch {
                        observed_fiscal_number: inputs.fiscal_number,
                    },
                )
                .await;
            }
            // Doc-state guard: only SIGNED docs proceed to offline-ack.
            if inputs.state != DocState::Signed {
                return audit_and_return_refused(
                    tx,
                    doc_id,
                    &fn_id,
                    RefusalReason::DocStateConflict {
                        observed_state: inputs.state.as_str().to_string(),
                    },
                )
                .await;
            }

            // ─── Step 3: validate shift state (doc_type-scoped) ─────
            //
            // W14a-2b Commit 6 §3.7 widening (operator correction #4):
            // regular fiscal docs (Sell / Return / ServiceIn /
            // ServiceOut / CashWithdrawal / XReport) accept
            // `Opened | OpenedLocalPendingDrain` per spec §3.3 +
            // §5.6 — Pattern C resilience surface.  A′.3 PR-O3: the
            // shift-management docs accept exactly the state their
            // acquire edge leaves the shift in — SHIFT_OPEN →
            // `OpenedLocalPendingDrain` (edge 2), SHIFT_CLOSE / Z_REPORT
            // → `ClosingLocalPendingDrain` (edges 9/7) — enforced
            // defensively here regardless of upstream filtering.
            let shift_state_ok = match inputs.doc_type {
                DocType::Sell
                | DocType::Return
                | DocType::ServiceIn
                | DocType::ServiceOut
                | DocType::CashWithdrawal
                // EPZ — видача готівки за ЕПЗ rides the regular-fiscal offline
                // shift-state surface (Opened | OpenedLocalPendingDrain).
                | DocType::CashAdvanceEpz
                | DocType::XReport => matches!(
                    ns.shift_state,
                    ShiftState::Opened | ShiftState::OpenedLocalPendingDrain,
                ),
                // A′.3 PR-O3 edge-2 tail: an offline SHIFT_OPEN doc local-acks
                // in the state edge 2 leaves the shift in
                // (`OpenedLocalPendingDrain`), consuming an offline code like a
                // receipt (numbering (ii)).
                DocType::ShiftOpen => ns.shift_state == ShiftState::OpenedLocalPendingDrain,
                // A′.3 PR-O3 slice 2 edge-9/7 tail: an offline SHIFT_CLOSE /
                // Z_REPORT doc local-acks in the state edge 9/7 leaves the
                // shift in (`ClosingLocalPendingDrain`), consuming an offline
                // code like a receipt (numbering (ii)).
                DocType::ShiftClose | DocType::ZReport => {
                    ns.shift_state == ShiftState::ClosingLocalPendingDrain
                }
                // B10 — offline-session BEGIN is minted lazily as the FIRST
                // offline doc of a session, BEFORE that doc.  For a SELL/RETURN
                // first-doc the shift is `Opened`/`OpenedLocalPendingDrain`; for a
                // Pattern-C offline SHIFT_OPEN first-doc the shift is still
                // `Closed` (the SHIFT_OPEN has not opened it yet) — so the BEGIN
                // local-acks in `Closed` too (review Finding B).
                DocType::OfflineSessionBegin => matches!(
                    ns.shift_state,
                    ShiftState::Closed
                        | ShiftState::Opened
                        | ShiftState::OpenedLocalPendingDrain,
                ),
                // B10 — offline-session END is minted at drain finalize; the
                // shift may be any live-offline pending-drain / opened state
                // depending on whether it was a mid-day return-online (Opened
                // / OpenedLocalPendingDrain) or a full offline close
                // (ClosingLocalPendingDrain).  Accept all three.
                DocType::OfflineSessionEnd => matches!(
                    ns.shift_state,
                    ShiftState::Opened
                        | ShiftState::OpenedLocalPendingDrain
                        | ShiftState::ClosingLocalPendingDrain,
                ),
                // All DocType variants are now explicitly matched — a NEW
                // doc type fails to compile here, forcing a deliberate
                // offline-ack shift-state decision (drift-guard by
                // exhaustiveness; the pre-O3 `_ => Opened` fallback is gone).
            };
            if !shift_state_ok {
                return audit_and_return_refused(
                    tx,
                    doc_id,
                    &fn_id,
                    RefusalReason::ShiftNotOpened {
                        current: ns.shift_state,
                    },
                )
                .await;
            }

            // ─── Step 4: gate on an active OPEN session ─────────────
            //
            // B9: this is now purely a GATE (its value is no longer consumed —
            // the readback path uses the session_id stamped at SIGN).  Kept
            // because the guard is still correct: no OPEN session at ack →
            // `NoActiveSession` (a transient defer — the doc rests SIGNED and is
            // retried; the reviewer-confirmed unchanged case).  It runs BEFORE
            // the Step 6 unstamped-abort, so "no session at ack" defers, while
            // "session present at ack but unstamped" aborts.
            if offline_sessions::current_active_session_id_tx(tx, &fn_id)
                .await?
                .is_none()
            {
                return audit_and_return_refused(
                    tx,
                    doc_id,
                    &fn_id,
                    RefusalReason::NoActiveSession,
                )
                .await;
            }

            // ─── Step 6: readback-OR-abort ─────────────────────────
            //
            // B9 (merge-blocker fix, 2026-07-08).  The offline code+stamp is
            // acquired at SIGN (`stage_sign` conditional stamp-at-sign, when an
            // OPEN session existed at sign) so the opaque code is in the SIGNED
            // BYTES as `<MAC ID>`.
            //
            //   READBACK (stamped at sign, `offline_dps_code` set): the offline
            //   columns are already on the row — read them back and do ONLY the
            //   slim state CAS `SIGNED → OFFLINE_LOCAL_ACK`.  Do NOT re-acquire
            //   (INV-5, consumed-once).  This is the ONLY path that produces an
            //   `OFFLINE_LOCAL_ACK` ⇒ every drained offline doc provably carries
            //   `<MAC ID>` in its signed bytes.
            //
            //   ABORT (NOT stamped at sign, `offline_dps_code IS NULL`): the
            //   doc's SIGNED BYTES carry a BARE `<MAC>` (no `ID`) — it can NEVER
            //   validly drain (DPS `-9 "not ID in MAC"`).  The old fallback
            //   here ACQUIRED a code + stamped the DB column → a drainable
            //   `OFFLINE_LOCAL_ACK` whose signed bytes stayed bare (offline-ack
            //   does NOT re-sign) → `-9` on drain.  That re-introduced the exact
            //   bug B9 fixes.  So instead we ABORT it TERMINALLY IN-ENVELOPE
            //   (`SIGNED → Aborted`, code pool untouched — mirrors the
            //   exhaustion→Abort revision + the non-issued terminal-Abort pin
            //   at `fiscal_documents.rs:177-182`).  In-envelope (not caller-
            //   deferred) because the live inline caller does NOT abort refusals
            //   (`inline.rs:834-841` only terminalises the inbox) — aborting
            //   here guarantees the doc is terminal on BOTH the inline and boot
            //   paths (#192: no non-terminal quiescent rest).
            let stamp = match fd::read_offline_stamp_tx(tx, doc_id).await? {
                Some(stamp) => stamp,
                None => {
                    // Unstamped bare-MAC doc → abort SIGNED→Aborted in-envelope.
                    let aborted =
                        fd::transition_state(tx, doc_id, DocState::Signed, DocState::Aborted)
                            .await?;
                    // Benign no-op if the doc already moved off SIGNED (e.g. a
                    // prior boot already aborted it) — idempotent re-entry.
                    let payload = json!({
                        "document_id": hex_lower(doc_id.as_bytes()),
                        "fiscal_number": fn_id,
                        "from": "SIGNED",
                        "reason": "UnstampedBareMacAbort",
                        "rationale":
                            "offline doc signed without an OPEN session → BARE <MAC> \
                             (no ID) → can never validly drain (DPS -9); aborted so it \
                             never becomes a drainable OFFLINE_LOCAL_ACK",
                        "cas": format!("{aborted:?}"),
                    });
                    audit_log::append_tx(
                        tx,
                        "fiscal_document",
                        &hex_lower(doc_id.as_bytes()),
                        "OFFLINE_ACK_UNSTAMPED_ABORTED",
                        Severity::Warning,
                        None,
                        Some(&payload.to_string()),
                    )
                    .await?;
                    // A shift document never issued takes back the shift's move.
                    if aborted == TransitionOutcome::Applied {
                        crate::services::shift::transition::undo_after_abort(
                            tx,
                            doc_id,
                            "offline_ack",
                        )
                        .await?;
                    }
                    return Ok(OfflineAckOutcome::Refused(
                        RefusalReason::UnstampedBareMacAbort,
                    ));
                }
            };
            // Readback path — stamped at sign; slim state-only CAS.
            let outcome =
                fd::transition_signed_to_offline_local_ack_tx(tx, doc_id, &fn_id).await?;
            let (code_lnd, consumed_at, session_id_used) =
                (stamp.code_lnd, stamp.consumed_at, stamp.offline_session_id);

            match outcome {
                TransitionOutcome::Applied => {
                    // ─── Step 7b: advance the MAC chain seed (M2-01) ───────
                    //
                    // M2-01 (Fable-locked, 2026-06-12): an `OfflineLocalAck` IS
                    // a local fiscalisation — the receipt is legally issued now;
                    // drain is deferred *transmission*, not re-fiscalisation.
                    // So the chain seed must advance HERE (the ONLY seed-advance
                    // for offline-origin docs — `stage_finalize` skips it for
                    // them).  In the SAME envelope as the CAS: read the doc's
                    // signed-chain fields, assert the seed has not drifted since
                    // sign (under the per-FN write gate nothing moves it between
                    // sign and offline-ack; a mismatch is a real drift →
                    // fail-closed, symmetric with `stage_finalize` §3), then
                    // advance the seed to this doc's `unsigned_xml_sha256` so the
                    // NEXT offline receipt of the session chains off it.  Without
                    // this every offline receipt signs the same `previous_hash`
                    // → broken legal chain on the wire + an undrainable 2+ doc
                    // session.  (Review fold 2026-06-12: the chain fields come
                    // from the same envelope's input fetch
                    // `fetch_offline_ack_inputs_tx`, read pre-CAS while the doc is
                    // SIGNED.  They are write-once at stage_sign and unchanged by
                    // the Signed→OfflineLocalAck CAS, so this is byte-for-byte
                    // equivalent to the prior post-CAS sibling reads.)
                    let prev = inputs.previous_hash;
                    let unsigned = inputs.unsigned_xml_sha256;
                    anyhow::ensure!(
                        ns.last_known_unsigned_xml_sha256.as_ref().map(|h| h.as_slice())
                            == prev.as_deref(),
                        "stage_offline_ack: chain-seed drift for doc {doc_id:?} — node_state seed \
                         != doc.previous_hash (offline issuance must extend the chain from the last \
                         issued doc); refusing to advance"
                    );
                    let unsigned_arr: [u8; 32] = unsigned
                        .ok_or_else(|| {
                            anyhow::anyhow!(
                                "stage_offline_ack: SIGNED doc {doc_id:?} missing unsigned_xml_sha256"
                            )
                        })?
                        .as_slice()
                        .try_into()
                        .map_err(|_| {
                            anyhow::anyhow!(
                                "stage_offline_ack: doc {doc_id:?} unsigned_xml_sha256 is not 32 bytes"
                            )
                        })?;
                    if !node_state::update_last_known_xml_sha_tx(tx, &fn_id, &unsigned_arr).await? {
                        anyhow::bail!(
                            "stage_offline_ack: node_state row vanished mid-envelope for FN {fn_id}"
                        );
                    }

                    // ─── Step 8: emit Applied audit ─────────────────
                    // B9: `code_lnd` / `consumed_at` / `session_id_used` come
                    // from the acquire-OR-readback tuple (readback = stamped
                    // at sign; acquire = fallback), so the audit + outcome are
                    // identical regardless of which path issued the code.
                    let payload = json!({
                        "document_id": hex_lower(doc_id.as_bytes()),
                        "code_lnd": code_lnd,
                        "consumed_at": consumed_at,
                        "offline_session_id": hex_lower(session_id_used.as_bytes()),
                    });
                    audit_log::append_tx(
                        tx,
                        "fiscal_document",
                        &hex_lower(doc_id.as_bytes()),
                        "OFFLINE_LOCAL_ACK_APPLIED",
                        Severity::Info,
                        None,
                        Some(&payload.to_string()),
                    )
                    .await?;
                    Ok::<OfflineAckOutcome, anyhow::Error>(OfflineAckOutcome::Applied {
                        document_id: doc_id,
                        code_lnd,
                        consumed_at,
                        offline_session_id: session_id_used,
                    })
                }
                TransitionOutcome::Forbidden => {
                    // Whitelist gate failed — would only happen if
                    // a future PR removed `(Signed, OfflineLocalAck)`
                    // from `allowed_transition` without updating
                    // this stage.  Operator W7 Round 1 HIGH-3 fix:
                    // the helper now actually returns this in
                    // release builds (was `debug_assert!` no-op
                    // previously).  Bail to surface the regression
                    // loud.
                    anyhow::bail!(
                        "(Signed, OfflineLocalAck) whitelist gate returned Forbidden — W6 locked-edge test regression?"
                    )
                }
                TransitionOutcome::Conflict => {
                    // Defence-in-depth: pre-check (step 5) caught
                    // state/FN mismatch already, so we should not
                    // see this in single-writer BEGIN IMMEDIATE
                    // semantics.  If we do, it's a real bug —
                    // bail to roll back the envelope (code stays
                    // unconsumed; I5 preserved).
                    anyhow::bail!(
                        "stage_offline_ack: CAS Conflict after pre-check passed — \
                         logic bug or external write to fiscal_documents mid-envelope; \
                         tx rollback to preserve I5"
                    )
                }
                TransitionOutcome::NotFound => {
                    // Same as Conflict: pre-check (step 5) caught
                    // missing row already.  Defence-in-depth bail.
                    anyhow::bail!(
                        "stage_offline_ack: CAS NotFound after pre-check passed — \
                         doc row vanished mid-envelope; tx rollback to preserve I5"
                    )
                }
            }
        })
    })
    .await
}

/// Internal helper: emit `OFFLINE_ACK_REFUSED` audit + return
/// `Ok(Refused(reason))`.  Called from the validation arms; the
/// surrounding `with_immediate` envelope commits the audit row
/// even though no doc/code writes happen — refusal must be
/// auditable per operator W7 criterion 4.
async fn audit_and_return_refused(
    tx: &mut WriteTxConn<'_>,
    doc_id: DocumentId,
    fn_id: &str,
    reason: RefusalReason,
) -> anyhow::Result<OfflineAckOutcome> {
    let payload = json!({
        "document_id": hex_lower(doc_id.as_bytes()),
        "fiscal_number": fn_id,
        "reason": format!("{reason:?}"),
    });
    audit_log::append_tx(
        tx,
        "fiscal_document",
        &hex_lower(doc_id.as_bytes()),
        "OFFLINE_ACK_REFUSED",
        Severity::Warning,
        None,
        Some(&payload.to_string()),
    )
    .await?;
    Ok(OfflineAckOutcome::Refused(reason))
}
