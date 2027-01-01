//! RS-3 A2.1b-core — the inline `fiscalize` orchestrator (SELL/RETURN only).
//!
//! **LIVE** — the production binding (`InlineWritePath`, `inline_binding.rs`) routes every
//! ingress fiscalize here; auto-Z is the second caller.
//! History: landed dormant in A2.1b, flipped live at A2.4.
//!
//! **A2.4 ACTIVATION PREREQUISITE (AUD-L2-1a)**: before that binding flip,
//! resolve the online-lane chain SEED-FORK — the seed advances only at
//! `stage_finalize` (ACK), so two online SELLs resting at `SENT` fork the chain
//! (doc2 signs against the stale pre-doc1 seed).  Gate: un-#[ignore]
//! `tests/kill_point_matrix.rs::m1_02_online_seed_fork_a24_prerequisite` (a RED
//! pin today).  Barrier mirrored at `runtime::supervisor` (the binding site).
//!
//! ## Online `Sent → ACK` confirm (Q1 = option b, operator-signed)
//!
//! `stage_send::run` reaches `Sent { server_fiscal_no, attempt_no }` but
//! discards the DPS send-response `data_sign`; `kvt2_advance::advance_to_ack`
//! REQUIRES `kvt1_raw_bytes` (the lastChk `data_sign`).  So after `Sent` the
//! inline ladder asks lastChk once ([`online_confirm_on_ledger`]) to recover the
//! evidence, then drives `advance_to_ack`.  The answer is read by the one rule
//! every place shares (`reconciliation::tax_answer`).

use sqlx::SqlitePool;
use tokio::sync::OwnedMutexGuard;

use crate::db::models::enums::{DocState, DocType, NodeMode, Severity, ShiftState};
use crate::db::models::ids::{DocumentId, OfflineSessionId};
use crate::db::repositories::audit_log;
use crate::db::repositories::fiscal_documents::{self, TerminalOutcome};
use crate::db::repositories::ingress_inbox::{self, InboxRow};
use crate::db::repositories::node_state;
use crate::db::repositories::offline_sessions;
use crate::db::tx::with_immediate;
use crate::db::types::{DbDocState, DbDocType};
use crate::runtime::ingress::canonical_builder::build_canonical;
use crate::runtime::ingress::convert::aggregate_z_payload_over;
use crate::runtime::ingress::handler::convert_error_code;
use crate::runtime::ingress::replay::{is_terminally_failed, told_of, Failure, Told};
use crate::runtime::ingress::seam::{FiscalError, FiscalOutcome, OfflineIssue, ServerRefusal};
use crate::runtime::ingress::z_builder::{
    build_z_canonical, ensure_full_z_surface_ready, z_gate, ZGate,
};
use crate::services::offline_sync::kvt2_confirm::{
    commit_answer_behind_envelope, is_usable_receipt,
};
use crate::services::reconciliation::boot_phase::AnswerBehindRows;
use crate::services::reconciliation::tax_answer::{self, Reading, RequestState};
use crate::services::reconciliation::tax_answer_rows::{self, read_about_document};
use crate::services::registration_check;
use crate::services::shift::transition as shift_transition;
use crate::services::stopped_register;
use crate::services::time_budget::{self, TimeBudgetGate};
use crate::services::write_path::dispatch::{dispatch_post_sign, PostSignRoute};
use crate::services::write_path::inline_map::{
    classify_send_outcome, code_of, codes, map_build_reject, map_dispatcher_refusal,
    map_offline_refusal, map_rejection, map_send_error, map_sign_error, SendDisposition,
};
use crate::services::write_path::internal_attempts::{self, Claim, LastAttempt};
use crate::services::write_path::key_validity;
use crate::services::write_path::kvt2_advance::{advance_to_ack, ConfirmError};
use crate::services::write_path::refused_key::{self, TryAgainKey};
use crate::services::write_path::signer_guard;
use crate::services::write_path::stage_acquire;
use crate::services::write_path::stage_offline_ack::OfflineAckOutcome;
use crate::services::write_path::stage_send::{self, StageSendOutcome};
use crate::services::write_path::stage_sign::{self, SigningContext};
use crate::services::write_path::types::{
    hex_encode_lower, CanonicalFiscalCommand, Channel, UnconfirmedKind, UnconfirmedReceipt,
    WorkerProcessResult,
};
use crate::transports::dps::channel::DpsChannel;
use crate::transports::dps::dto::CheckSignBlob;

/// Ask `lastChk` about the just-sent document `doc_id`: its receipt, or `None` — not yet.
///
/// The `Sending → Sent` CAS has stamped the tax service's number, so the document IS issued and the
/// question only tries to fetch the receipt early: no answer to it refuses the request (bd
/// `PRRO_GATE-dhll`). With `None` the document stays `SENT`, its request open, and the online
/// convergence settles it as any other `SENT` document. The answer is read by the one shared rule
/// (`reconciliation::tax_answer`); one that does not name the document is recorded
/// ([`online_confirm_record`]); a database fault there is logged and changes nothing.
///
/// **I1**: the only network is `last_chk`, outside every write transaction.
async fn online_confirm_on_ledger(
    pool: &SqlitePool,
    dps: &dyn DpsChannel,
    fn_sign: &CheckSignBlob,
    fiscal_number: &str,
    doc_id: DocumentId,
    server_fiscal_no: &str,
) -> Option<Vec<u8>> {
    let asked = tax_answer::ask_whole(dps, fn_sign).await;
    let read = async {
        let about = read_about_document(pool, fiscal_number, doc_id, &asked, "sale").await?;
        online_confirm_record(
            pool,
            fiscal_number,
            doc_id,
            server_fiscal_no,
            asked.check_id(),
            about,
        )
        .await?;
        anyhow::Ok(about.reading)
    };
    // Boxed: the write path's future is near the stack's limit.
    match Box::pin(read).await {
        Ok(Reading::This) => (asked.reply.and_then(Result::ok))
            .map(|ack| ack.data_sign)
            .filter(|receipt| is_usable_receipt(receipt)),
        Ok(_) => None,
        Err(error) => {
            tracing::error!(
                fiscal_number,
                document_id = %hex_encode_lower(doc_id.as_bytes()),
                error = format!("{error:#}"),
                "the answer to a just-sent document's lastChk could not be read against the ledger \
                 or recorded; the document waits SENT"
            );
            None
        }
    }
}

/// What the answer that did not name the just-sent document was, on the document (`asked_by` =
/// `sale` whatever its type):
/// - behind — a document of ours below it, what stood before it (a code request included), one a
///   person ruled out: the rows of the SENT probe and of the drain;
/// - no document at all (for a register's first document that IS "behind") — a Warning,
///   `INLINE_CONFIRM_EMPTY_ANSWER`;
/// - the question refused, or one of ours a person has yet to rule on: its own row, written with the
///   reading;
/// - anything else — an Error, `INLINE_CONFIRM_DRIFT`, `kind` = the reading;
/// - nothing said — nothing recorded.
async fn online_confirm_record(
    pool: &SqlitePool,
    fiscal_number: &str,
    doc_id: DocumentId,
    server_fiscal_no: &str,
    check_id: &str,
    about: tax_answer_rows::Told,
) -> anyhow::Result<()> {
    // A document is always asked about here.
    let doc_lnd = about.asked_lnd.unwrap_or_default();
    let (event, severity, payload) = match about.reading {
        Reading::This
        | Reading::NoAnswer
        | Reading::SaysNothing(_)
        | Reading::Refused { .. }
        | Reading::OwnUndecided { .. } => return Ok(()),
        Reading::Predecessor
        | Reading::OwnBehind { .. }
        | Reading::OwnRuledOut { .. }
        | Reading::OwnRequest {
            state: RequestState::Superseded,
        } => {
            let rows = AnswerBehindRows {
                fiscal_number: fiscal_number.to_string(),
                document_id: doc_id,
                held_in: DocState::Sent,
                attempt_no: None,
                actual_id: check_id.to_string(),
                doc_lnd,
                returned_lnd: about.returned_lnd,
                answer: about.reading.name(),
                asked_by: "sale",
            };
            commit_answer_behind_envelope(pool, rows, None, true).await?;
            return Ok(());
        }
        Reading::Empty { .. } => {
            let payload = serde_json::json!({
                "fiscal_number": fiscal_number,
                "doc_lnd": doc_lnd,
                "server_fiscal_no": server_fiscal_no,
            });
            ("INLINE_CONFIRM_EMPTY_ANSWER", Severity::Warning, payload)
        }
        Reading::OwnLater { .. }
        | Reading::OwnRequest { .. }
        | Reading::OwnNeverOwed { .. }
        | Reading::Foreign => {
            let payload = serde_json::json!({
                "fiscal_number": fiscal_number,
                "doc_lnd": doc_lnd,
                "expected": server_fiscal_no,
                "observed": check_id,
                "kind": about.reading.name(),
            });
            ("INLINE_CONFIRM_DRIFT", Severity::Error, payload)
        }
    };
    audit_log::append(
        pool,
        "fiscal_document",
        &hex_encode_lower(doc_id.as_bytes()),
        event,
        severity,
        None,
        Some(&payload.to_string()),
    )
    .await?;
    Ok(())
}

/// Decode a `lower(hex(document_id))` (32 lowercase hex chars — the shape
/// `terminal_outcome_by_request_id` produces) back to a typed `DocumentId`.
/// `DocumentId` has no `FromStr`, so decode the 16 bytes explicitly.
fn hex32_to_document_id(s: &str) -> Option<DocumentId> {
    if s.len() != 32 {
        return None;
    }
    let mut bytes = [0u8; 16];
    for (i, b) in bytes.iter_mut().enumerate() {
        *b = u8::from_str_radix(s.get(i * 2..i * 2 + 2)?, 16).ok()?;
    }
    Some(DocumentId::from_bytes(bytes))
}

/// Pure ledger-state → `FiscalOutcome`/`FiscalError` projection (no IO).
///
/// Used by the replay-resolve arms (Noop / ResolveReplay / a post-`Sent`
/// advance failure): the durable ledger row is the truth. What is told about the document is the
/// ONE table's ([`told_of`]) — a failed one → `Err` (422: `DOC_ABORTED` for one aborted before it
/// was issued, else `DpsRejected`), any other → `FiscalOutcome`, which the handler reads by the same
/// table (200, 202 IN_PROGRESS, 202 AWAITS_OPERATOR_RULING). A malformed `document_id` →
/// `Internal` (`REPLAY_LEDGER_DRIFT`, 500).
fn terminal_to_outcome(
    o: TerminalOutcome,
    request_id: [u8; 16],
) -> Result<FiscalOutcome, FiscalError> {
    let document_id = hex32_to_document_id(&o.document_id).ok_or(FiscalError::Internal {
        request_id,
        code: codes::REPLAY_LEDGER_DRIFT,
    })?;
    let offline = OfflineIssue::from_ledger(&o);
    match told_of(&o) {
        // Non-issued terminal: an operation refused before issuance.  The original reason is
        // not stored on the row.
        Told::Failed(how @ Failure::Aborted) => Err(FiscalError::OfflineRefused {
            request_id,
            code: how.code(),
        }),
        Told::Failed(Failure::Rejected | Failure::Cancelled | Failure::RuledOut) => {
            Err(FiscalError::DpsRejected {
                request_id,
                server_refusal: None,
            })
        }
        Told::Issued | Told::IssuedOffline | Told::InProgress | Told::AwaitsRuling => {
            Ok(FiscalOutcome {
                document_id,
                fiscal_id: o.server_fiscal_no,
                fiscal_ts: o.first_kvt1_at,
                document_state: o.state,
                report_xml: None,
                offline,
            })
        }
    }
}

/// bd PRRO_GATE-bum — how the receipt `stage_offline_ack` has just made `OFFLINE_LOCAL_ACK` is
/// identified: its offline fiscal number and business time, read back from its row (both were
/// written before that commit — the number at sign, B9).  Read-only, after the commit, never
/// inside a write transaction (#1).  A failed read does not turn an issued receipt into an
/// error: the answer then carries the business time of the inbox row and no number, and a
/// replay of the same request answers with the number.
async fn offline_issue_just_applied(
    pool: &SqlitePool,
    request_id: [u8; 16],
    row: &InboxRow,
) -> OfflineIssue {
    match fiscal_documents::terminal_outcome_by_request_id(pool, &request_id).await {
        Ok(Some(o)) => OfflineIssue {
            fiscal_no: o.offline_code,
            issued_at: Some(o.business_ts),
        },
        other => {
            tracing::warn!(
                request_id = %hex_encode_lower(&request_id),
                read = ?other.map(|o| o.is_some()),
                "offline receipt issued, but its offline number could not be read back for the answer"
            );
            OfflineIssue {
                fiscal_no: None,
                issued_at: row.business_ts.clone(),
            }
        }
    }
}

/// Resolve a no-wire / replay / post-`Sent` outcome against the durable
/// ledger (read-only; NOT inside a `with_immediate`).  An absent ledger doc,
/// a malformed id, or a DB error is a structural breach → `Internal`/500
/// (decision e: NEVER blind-terminalise — the ledger is the truth).
async fn resolve_against_ledger(
    pool: &SqlitePool,
    request_id: [u8; 16],
) -> Result<FiscalOutcome, FiscalError> {
    match fiscal_documents::terminal_outcome_by_request_id(pool, &request_id).await {
        Ok(Some(o)) => terminal_to_outcome(o, request_id),
        Ok(None) | Err(_) => Err(FiscalError::Internal {
            request_id,
            code: codes::REPLAY_LEDGER_DRIFT,
        }),
    }
}

/// Is a ledger-resolve `Err` a TERMINAL VERDICT (the ledger POSITIVELY says
/// the receipt terminally failed) — vs an UNKNOWN-truth drift (no doc row /
/// DB read error / malformed id)?  A document waiting for a
/// person's ruling is neither: it resolves to an outcome, not an `Err`.
///
/// Only a terminal verdict may terminalise our inbox lease: `stage_finalize`
/// closes the request of a confirmed document only from `PROCESSING`, so a row
/// marked REJECTED on unknown truth keeps a durably `Sent` document from ever
/// reaching ACK (`InboxDoneMissing`).
/// On unknown truth the lease stays PROCESSING: replay answers from the
/// ledger (202 / Failed honestly), and B1/boot recovery owns convergence.
fn is_terminal_ledger_verdict(fe: &FiscalError) -> bool {
    matches!(fe, FiscalError::DpsRejected { .. })
}

/// An INTERNAL error `fe` met at or after the online send: the request is closed as refused only on
/// a verdict of the ledger, and an error after the document may have left is not one
/// (bd `PRRO_GATE-3sjt` item 2). `stage_send`'s first transaction writes `SENDING` and authorizes
/// the one send together, so the document's state says which side of it the error fell on:
/// - `PREPARED` / `SIGNED` / `ENCRYPTED` — nothing was sent: closed with `fe`, the document aborted
///   with it ([`terminalise_inbox`]);
/// - terminal and not issued ([`is_terminally_failed`]) — closed with `fe`;
/// - anything else — the request stays open and is answered as the document stands
///   ([`terminal_to_outcome`]);
/// - the document cannot be read — `fe`, the request stays open.
///
/// No wire call; the read is outside any write transaction.
async fn close_unless_the_document_may_have_left(
    pool: &SqlitePool,
    row: &InboxRow,
    event_type: &'static str,
    fe: FiscalError,
) -> Result<FiscalOutcome, FiscalError> {
    let request_id = row.request_id;
    let code = code_of(&fe);
    let document = match fiscal_documents::terminal_outcome_by_request_id(pool, &request_id).await {
        Ok(Some(o)) => o,
        unread => {
            tracing::error!(
                request_id = %hex_encode_lower(&request_id),
                event_type,
                code,
                read = ?unread.map(|o| o.is_some()),
                "internal error at the send and the document could not be read; request left open"
            );
            return Err(fe);
        }
    };
    let never_sent = matches!(
        document.state,
        DocState::Prepared | DocState::Signed | DocState::Encrypted
    );
    if never_sent || is_terminally_failed(&document) {
        terminalise_inbox(pool, row, event_type, code).await?;
        return Err(fe);
    }
    // The one durable trace of the error: nothing else is written for it.  Best effort — the
    // database may be what failed.
    let payload = serde_json::json!({
        "request_id": hex_encode_lower(&request_id),
        "fiscal_number": row.fiscal_number,
        "operation_type": row.operation_type,
        "code": code,
        "at": event_type,
        "document_state": document.state.as_str(),
    })
    .to_string();
    let recorded = audit_log::append(
        pool,
        "ingress_inbox",
        &hex_encode_lower(&request_id),
        "INLINE_ERROR_REQUEST_LEFT_OPEN",
        Severity::Warning,
        None,
        Some(&payload),
    )
    .await;
    tracing::error!(
        request_id = %hex_encode_lower(&request_id),
        event_type,
        code,
        document_state = document.state.as_str(),
        recorded = recorded.is_ok(),
        "internal error after the document may have left; request left open, the document answers"
    );
    terminal_to_outcome(document, request_id)
}

/// Outcome of the pre-acquire terminalise (the Z/SHIFT_OPEN / BuildReject
/// arms, which run BEFORE `stage_acquire` while the inbox is still `NEW`).
enum PreAcquireTerminalise {
    /// The inbox was `NEW`: leased + REJECTED + audited ATOMICALLY (one tx).
    /// Caller returns the fail-closed `FiscalError`.
    Terminalised,
    /// The inbox was NOT `NEW` (already PROCESSING/DONE/REJECTED — a race or
    /// replay): nothing was mutated.  Caller MUST resolve against the ledger.
    NotNew,
}

/// Terminalise the inbox for a real-failure arm whose row is already
/// `PROCESSING` (stage_acquire leased it): CAS `PROCESSING → REJECTED` +
/// audit, in ONE `with_immediate` (no foreign IO → invariant #1).  REJECTED
/// is the terminal status for a refusal (the persistence pin forbids a
/// `fiscal_documents` ledger row for one; replay reads REJECTED as failure).
/// A `!marked` (row not PROCESSING) or DB fault is itself a structural breach
/// → `Internal`/500 (NEVER swallowed — the reaper re-drives a stuck row).
/// SW-4 (A.3 PR-B step 8): route an inline-confirm `ChainSeedMismatch` to the
/// shared FN → Manual-reconciliation escalation seam
/// ([`escalate_fn_to_manual_recon`]), the SAME seam the online-convergence tick
/// and boot-KVT2 arms use.  Returns the `FiscalError` the confirm arm surfaces:
/// `SHIFT_MANUAL_RECON` (500) once the FN has a durable operator surface (RMR
/// shift OR the no-shift audit), or `REPLAY_LEDGER_DRIFT` (500) if the escalate
/// envelope hits a structural desync (the drift detector is preserved).  Does
/// NOT terminalise the inbox — the doc is issued-unconfirmed (`Sent`/`Kvt2`),
/// not rejected; the escalation is the surface.  Extracted so the routing is
/// unit-pinnable via synthetic injection (the `ConfirmError::ChainSeedMismatch`
/// producer is DORMANT post-PR-A — the finalize producer was removed — so this
/// arm cannot be reached through the full inline path until PR-C re-wires it).
pub(crate) async fn escalate_inline_chain_seed_mismatch(
    pool: &SqlitePool,
    fiscal_number: &str,
    doc_id: DocumentId,
    request_id: [u8; 16],
) -> FiscalError {
    let drift = FiscalError::Internal {
        request_id,
        code: codes::REPLAY_LEDGER_DRIFT,
    };
    let ns = match node_state::get(pool, fiscal_number).await {
        Ok(Some(ns)) => ns,
        _ => return drift,
    };
    match crate::services::offline_sync::backlog_drain::escalate_fn_to_manual_recon(
        pool,
        fiscal_number,
        &ns,
        doc_id,
        "chain_seed_mismatch",
        0,
        "INLINE_ADVANCE_CHAIN_SEED_MISMATCH_ESCALATE_MANUAL",
        "INLINE_ADVANCE_CHAIN_SEED_MISMATCH_NO_SHIFT",
    )
    .await
    {
        // Escalated (→ RMR) or NoEscalatableShift (no-shift audit is the surface):
        // both leave a durable operator surface → the manual-recon 500.
        Ok(_) => FiscalError::Internal {
            request_id,
            code: codes::SHIFT_MANUAL_RECON,
        },
        // Structural desync inside the escalate envelope (NULL/Forbidden CAS that
        // is NOT the idempotent already-RMR no-op) → preserve the drift detector.
        Err(_) => drift,
    }
}

/// The shift-class doc types whose DPS reject escalates the FN shift to RMR
/// (PR-Z2 step 3, edges 4/12), as opposed to a SELL/RETURN per-doc terminal —
/// except a DEFINITE refusal of an online one, which takes the shift back instead
/// ([`undo_refused_shift_document`], 2026-12-13): a never-opened shift is quarantined, a
/// not-closed one is `OPENED` again.
fn is_shift_class(doc_type: DocType) -> bool {
    matches!(
        doc_type,
        DocType::ShiftOpen | DocType::ShiftClose | DocType::ZReport
    )
}

/// PR-Z2 step 3 (S5-A minimal-viable) — a `SHIFT_OPEN` / `Z_REPORT` /
/// `SHIFT_CLOSE` whose send DPS-REJECTED escalates the FN shift to
/// `RequiresManualReconciliation` (edge 4 `Opening→RMR` / edge 12
/// `Closing→RMR`) via the shared idempotent `escalate_fn_to_manual_recon` seam
/// and its §8.1 forensic audit.  The doc rests `Rejected` (D2, pre-SENT); this
/// drives ONLY the shift edge.  Mirrors `escalate_inline_chain_seed_mismatch`,
/// idempotent (already-RMR → clean no-op).  See the reject-arm doc-comment for
/// the DocumentReject / edge-11 residual.
async fn escalate_shift_class_reject(
    pool: &SqlitePool,
    fiscal_number: &str,
    doc_id: DocumentId,
    request_id: [u8; 16],
) -> FiscalError {
    let drift = FiscalError::Internal {
        request_id,
        code: codes::REPLAY_LEDGER_DRIFT,
    };
    let ns = match node_state::get(pool, fiscal_number).await {
        Ok(Some(ns)) => ns,
        // No node_state → no shift to escalate; the manual-recon surface is the
        // honest answer (an operator anomaly either way).
        _ => {
            return FiscalError::Internal {
                request_id,
                code: codes::SHIFT_MANUAL_RECON,
            }
        }
    };
    match crate::services::offline_sync::backlog_drain::escalate_fn_to_manual_recon(
        pool,
        fiscal_number,
        &ns,
        doc_id,
        "z_shift_dps_reject",
        0,
        "INLINE_Z_SHIFT_REJECT_ESCALATE_MANUAL",
        "INLINE_Z_SHIFT_REJECT_NO_SHIFT",
    )
    .await
    {
        // Escalated (→ RMR) or NoEscalatableShift (the no-shift audit is the
        // surface): both leave a durable operator surface → the manual-recon 500.
        Ok(_) => FiscalError::Internal {
            request_id,
            code: codes::SHIFT_MANUAL_RECON,
        },
        // Structural desync inside the escalate envelope (NOT the idempotent
        // already-RMR no-op) → preserve the drift detector.
        Err(_) => drift,
    }
}

/// The tax service's refusal of a `SHIFT_OPEN` whose cashier key has a shift open on another
/// register: "this key opens a shift on another device fn <N>", the other register's fiscal
/// number after `fn` (`docs/dps_protocol/262576_(1).md:39` — the refusal names that register —
/// and `:127`, the error text).
const SHIFT_OPEN_ELSEWHERE: &str = "this key opens a shift on another device fn";

/// `None`: not that refusal.  `Some(number)`: that refusal, with the other register's fiscal
/// number when digits follow `fn`.
fn shift_open_elsewhere(text: &str) -> Option<Option<String>> {
    let at = text.find(SHIFT_OPEN_ELSEWHERE)?;
    let digits: String = text[at + SHIFT_OPEN_ELSEWHERE.len()..]
        .trim_start()
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    Some((!digits.is_empty()).then_some(digits))
}

/// P1 2026-12-13 (operator decisions) — a DEFINITE tax-service refusal of an online shift
/// document (it just went `Sending → Rejected`: pre-SENT, lnd consumed, seed not advanced —
/// D2): the shift was not opened / not closed there, so it goes back at once —
/// [`shift_transition::undo_refused_shift_document`], the ONE definition the start uses too —
/// and the register opens again, or the cashier sells on and retries the Z.  ONE
/// `with_immediate`, with its audit row (no network, no crypto inside).  `Ok(false)` — the
/// condition does not hold — and the caller keeps the manual-reconciliation escalation.
async fn undo_refused_shift_document(
    pool: &SqlitePool,
    fiscal_number: &str,
    doc_id: DocumentId,
    server_refusal: Option<ServerRefusal>,
) -> anyhow::Result<bool> {
    let fn_owned = fiscal_number.to_string();
    with_immediate(pool, move |tx| {
        Box::pin(async move {
            let Some(undone) = shift_transition::undo_refused_shift_document(tx, &fn_owned).await?
            else {
                return Ok(false);
            };
            anyhow::ensure!(
                undone.document_id == doc_id,
                "the refused document of the shift is another one: {}",
                hex_encode_lower(undone.document_id.as_bytes())
            );
            let shift_hex = hex_encode_lower(undone.shift_id.as_bytes());
            let detail = server_refusal.as_ref().map(|r| r.detail.as_str());
            let (event, payload) = if undone.doc_type == DocType::ShiftOpen {
                (
                    "INLINE_SHIFT_OPEN_REFUSED_SHIFT_QUARANTINED",
                    serde_json::json!({
                        "fiscal_number": fn_owned,
                        "shift_id": shift_hex,
                        "document_id": hex_encode_lower(doc_id.as_bytes()),
                        "lnd": undone.lnd,
                        "observed_shift_state_pre": undone.from.as_str(),
                        "node_shift_state_post": undone.to.as_str(),
                        "server_refusal": detail,
                        "cashier_shift_open_elsewhere":
                            server_refusal.as_ref().is_some_and(|r| r.shift_open_elsewhere),
                        "other_fiscal_number":
                            server_refusal.as_ref().and_then(|r| r.other_fiscal_number.as_deref()),
                    }),
                )
            } else {
                (
                    "INLINE_Z_REFUSED_SHIFT_REOPENED",
                    serde_json::json!({
                        "fiscal_number": fn_owned,
                        "shift_id": shift_hex,
                        "document_id": hex_encode_lower(doc_id.as_bytes()),
                        "doc_type": undone.doc_type.as_str(),
                        "lnd": undone.lnd,
                        "z_report_number": undone.z_report_number,
                        "z_number_given_back": undone.z_number_given_back,
                        "observed_shift_state_pre": undone.from.as_str(),
                        "shift_state_post": undone.to.as_str(),
                        "server_refusal": detail,
                    }),
                )
            };
            audit_log::append_tx(
                tx,
                "shift",
                &shift_hex,
                event,
                Severity::Warning,
                None,
                Some(&payload.to_string()),
            )
            .await?;
            Ok::<bool, anyhow::Error>(true)
        })
    })
    .await
}

async fn terminalise_inbox(
    pool: &SqlitePool,
    row: &InboxRow,
    event_type: &'static str,
    code: &'static str,
) -> Result<(), FiscalError> {
    let request_id = row.request_id;
    let payload = serde_json::json!({
        "request_id": hex_encode_lower(&request_id),
        "fiscal_number": row.fiscal_number,
        "operation_type": row.operation_type,
        "code": code,
    })
    .to_string();
    let aborted_shift_class = with_immediate(pool, move |tx| {
        Box::pin(async move {
            let id_hex = hex_encode_lower(&request_id);
            let marked = ingress_inbox::mark_rejected_if_processing_tx(tx, &request_id).await?;
            if !marked {
                return Err(anyhow::anyhow!(
                    "terminalise_inbox: inbox row {id_hex} was not PROCESSING — cannot \
                     terminalise a non-leased / already-terminal row"
                ));
            }
            // Ledger-only pin (post-sign refusal orphan fix): a refused-before-
            // issuance op must NOT leave a non-terminal doc orphaned.  In the SAME
            // envelope as the inbox CAS (a crash between would re-orphan), abort any
            // dangling {PREPARED, SIGNED} doc for this request_id → the non-issued
            // terminal `Aborted`.  Online in-flight states (SENDING/SENT/…) and
            // already-terminal rows are EXCLUDED by the WHERE, so the send-path
            // arms (INLINE_SEND_*) no-op here; this fires for the post-sign refusal
            // arms (dispatch-internal / dispatch-refused / offline-refused) and a
            // pre-sign sign-failure (PREPARED) alike — one place fixes the class.
            let dangling: Option<(Vec<u8>, DocState, DocType)> =
                sqlx::query_as::<_, (Vec<u8>, DbDocState, DbDocType)>(
                    "SELECT document_id, state, doc_type FROM fiscal_documents \
                     WHERE request_id = ? AND state IN ('PREPARED','SIGNED') LIMIT 1",
                )
                .bind(&request_id[..])
                .fetch_optional(&mut **tx)
                .await?
                .map(|(id, state, doc_type)| (id, state.0, doc_type.0));
            // A′.3 PR-O3 STOP-O3-1 fix (b): report the aborted doc back to the
            // caller when it is SHIFT-CLASS — the offline lifecycle edges
            // (2/9/7) commit the shift transition in stage_acquire's envelope,
            // so aborting the lifecycle doc orphans a pending-drain shift that
            // then needs the RMR escalation (spec §16.7 family 1).
            let mut aborted_shift_class: Option<DocumentId> = None;
            if let Some((doc_bytes, from_state, doc_type)) = dangling {
                let doc_id = <[u8; 16]>::try_from(doc_bytes.as_slice())
                    .map(DocumentId::from_bytes)
                    .map_err(|_| {
                        anyhow::anyhow!("terminalise_inbox: malformed document_id for {id_hex}")
                    })?;
                match fiscal_documents::transition_state(tx, doc_id, from_state, DocState::Aborted)
                    .await?
                {
                    fiscal_documents::TransitionOutcome::Applied => {}
                    other => {
                        return Err(anyhow::anyhow!(
                            "terminalise_inbox: {from_state:?}→Aborted CAS not Applied \
                             ({other:?}) for the doc of {id_hex}"
                        ))
                    }
                }
                // Distinct audit for the doc-abort (NOT the generic inbox event).
                audit_log::append_tx(
                    tx,
                    "fiscal_document",
                    &hex_encode_lower(doc_id.as_bytes()),
                    "INLINE_REFUSED_DOC_ABORTED",
                    Severity::Warning,
                    None,
                    Some(&payload),
                )
                .await?;
                if is_shift_class(doc_type) {
                    aborted_shift_class = Some(doc_id);
                }
            }
            audit_log::append_tx(
                tx,
                "ingress_inbox",
                &id_hex,
                event_type,
                Severity::Warning,
                None,
                Some(&payload),
            )
            .await?;
            Ok::<Option<DocumentId>, anyhow::Error>(aborted_shift_class)
        })
    })
    .await
    .map_err(|err| {
        // The refusal could not be durably recorded (DB fault, or a !marked
        // row-state surprise).  Log the cause — the audit row rolled back
        // with the tx, so this trace is the only forensic record.
        tracing::error!(
            request_id = %hex_encode_lower(&request_id),
            event_type,
            error = %format!("{err:#}"),
            "terminalise_inbox failed — inbox row NOT terminalised"
        );
        FiscalError::Internal {
            request_id,
            code: codes::INBOX_TERMINALISE_FAILED,
        }
    })?;
    // STOP-O3-1 fix (b), runtime half — OUTSIDE the abort envelope (the
    // escalation seam owns its own CAS+mirror envelope, RS-3 C1); the
    // crash/error gap between the committed abort and this escalation is
    // closed by the boot half (sweep SW-2, the #196 re-run pattern).
    if let Some(doc_id) = aborted_shift_class {
        escalate_orphaned_pending_drain_shift(pool, &row.fiscal_number, doc_id, request_id).await;
    }
    Ok(())
}

/// STOP-O3-1 fix (b) — after a SHIFT-CLASS doc was aborted by
/// [`terminalise_inbox`], escalate the pending-drain shift it orphaned
/// (`OpenedLocalPendingDrain` / `ClosingLocalPendingDrain`, whose only exit —
/// edge 5/13 — needs the now-dead anchor doc) to
/// `RequiresManualReconciliation` via the shared idempotent seam (edges 6/14).
/// Any other shift state is left untouched (online lifecycle rejects own their
/// paths; a Closed/Opened shift is not orphaned by this abort).
///
/// BEST-EFFORT by design: the abort is already durably committed, and the
/// caller is an error-arm — a failure here must not mask the client's typed
/// refusal.  On an escalation error we emit the Critical audit and rely on the
/// boot half (sweep SW-2) to re-run the same compensation idempotently.
async fn escalate_orphaned_pending_drain_shift(
    pool: &SqlitePool,
    fiscal_number: &str,
    doc_id: DocumentId,
    request_id: [u8; 16],
) {
    let ns = match node_state::get(pool, fiscal_number).await {
        Ok(Some(ns)) => ns,
        Ok(None) => return,
        Err(e) => {
            tracing::error!(
                request_id = %hex_encode_lower(&request_id),
                error = %format!("{e:#}"),
                "fix (b): node_state read failed — boot SW-2 will re-run the escalation"
            );
            return;
        }
    };
    use crate::db::models::enums::ShiftState;
    if !matches!(
        ns.shift_state,
        ShiftState::OpenedLocalPendingDrain | ShiftState::ClosingLocalPendingDrain
    ) {
        return;
    }
    match crate::services::offline_sync::backlog_drain::escalate_fn_to_manual_recon(
        pool,
        fiscal_number,
        &ns,
        doc_id,
        "offline_lifecycle_doc_aborted",
        0,
        "INLINE_OFFLINE_LIFECYCLE_ABORT_ESCALATE_MANUAL",
        "INLINE_OFFLINE_LIFECYCLE_ABORT_NO_SHIFT",
    )
    .await
    {
        Ok(_outcome) => {}
        // Best-effort: the wedge stays observable (scan tripwire, fix (c)) and
        // the boot half re-runs the compensation; do NOT mask the client error.
        Err(e) => tracing::error!(
            request_id = %hex_encode_lower(&request_id),
            error = %format!("{e:?}"),
            "fix (b): orphaned pending-drain shift escalation failed — boot SW-2 re-runs it"
        ),
    }
}

/// The pre-step of a `Z_REPORT` (operator decision 2026-12-09): on a register whose shift is
/// in `REQUIRES_MANUAL_RECONCILIATION`, a SENIOR cashier's Z first releases the shift
/// ([`shift_release::release_after_ruling`] — every precondition, the tax service's tip
/// check, the release in one transaction); `None` then lets the normal Z close it. Any other
/// shift state → `None`, untouched. Not a senior cashier (the cached role, `cashier_roles`;
/// an unknown role is an ordinary cashier) → refused `SHIFT_RELEASE_NEEDS_SENIOR_CASHIER`; a
/// failed precondition → refused with its own code. Every refusal is pre-acquire: nothing
/// minted, the inbox row `REJECTED` with one audit row — or, when the tax service could not be
/// asked ("try again later") and the request is a client's, no row at all ([`refused_key`]).
///
/// Runs under the caller's per-register lease (invariant #2) and outside any write
/// transaction — the release's tax-service call is made before its own transaction
/// (invariant #1).
///
/// [`shift_release::release_after_ruling`]: crate::services::reconciliation::shift_release::release_after_ruling
async fn release_for_senior_z(
    pool: &SqlitePool,
    dps: &dyn DpsChannel,
    fn_sign: &CheckSignBlob,
    row: &InboxRow,
    budget_gate: TimeBudgetGate<'_>,
) -> Option<Result<FiscalOutcome, FiscalError>> {
    use crate::services::reconciliation::shift_release::{self, ReleaseError};

    // A read fault here falls through: the normal Z path reads node_state itself and the
    // shift guard refuses a shift in manual reconciliation (fail-closed either way).
    let shift_state: Option<String> =
        sqlx::query_scalar("SELECT shift_state FROM node_state WHERE fiscal_number = ?")
            .bind(&row.fiscal_number)
            .fetch_optional(pool)
            .await
            .ok()
            .flatten();
    if shift_state.as_deref() != Some(ShiftState::RequiresManualReconciliation.as_str()) {
        return None;
    }
    let internal = || async {
        let fe = FiscalError::Internal {
            request_id: row.request_id,
            code: codes::Z_DISPATCH_INTERNAL,
        };
        match terminalise_inbox_pre_acquire(pool, row, "SHIFT_RELEASE_INTERNAL", code_of(&fe)).await
        {
            Ok(PreAcquireTerminalise::Terminalised) => Err(fe),
            Ok(PreAcquireTerminalise::NotNew) => resolve_against_ledger(pool, row.request_id).await,
            Err(e) => Err(e),
        }
    };
    let cashier = row.signed_by_cashier_id.as_deref().unwrap_or("");
    let senior = if cashier.is_empty() {
        Ok(false)
    } else {
        crate::db::repositories::cashier_roles::is_senior(pool, &row.fiscal_number, cashier).await
    };
    match senior {
        Ok(true) => {}
        Ok(false) => {
            return Some(
                refuse_pre_acquire(
                    pool,
                    row,
                    "SHIFT_RELEASE_REFUSED_NOT_SENIOR",
                    codes::SHIFT_RELEASE_NEEDS_SENIOR_CASHIER,
                )
                .await,
            )
        }
        Err(_) => return Some(internal().await),
    }
    match shift_release::release_after_ruling(
        pool,
        &row.fiscal_number,
        cashier,
        dps,
        fn_sign,
        budget_gate.clock,
    )
    .await
    {
        Ok(released) => {
            tracing::info!(
                target: "prro::services::write_path",
                fiscal_number = %row.fiscal_number,
                cashier = %cashier,
                "{}",
                shift_release::render_ruled_out(&row.fiscal_number, &released)
            );
            None
        }
        Err(ReleaseError::Refused(refusal)) => {
            tracing::info!(
                target: "prro::services::write_path",
                fiscal_number = %row.fiscal_number,
                code = refusal.code(),
                "the senior cashier's Z did not release the shift: {}",
                refusal.message()
            );
            // One of these is "try again later": the tax service could not be asked.
            Some(
                refuse_pre_acquire_with(
                    pool,
                    row,
                    "SHIFT_RELEASE_REFUSED_AT_Z",
                    refusal.code(),
                    budget_gate.try_again_key,
                )
                .await,
            )
        }
        Err(ReleaseError::Internal(e)) => {
            tracing::error!(
                target: "prro::services::write_path",
                fiscal_number = %row.fiscal_number,
                error = %e,
                "the shift release failed"
            );
            Some(internal().await)
        }
    }
}

/// Refuse a request BEFORE [`run`], for a caller that already knows it cannot be served
/// (`inline_binding`: the named cashier cannot sign on this register). Same contract as
/// the pre-acquire refusals inside `run`: under the caller's per-FN lease, the inbox row
/// goes `NEW → REJECTED` atomically with one audit row and nothing is minted; if the row is
/// no longer `NEW` (a replay) the answer comes from the ledger instead.
pub(crate) async fn refuse_pre_acquire(
    pool: &SqlitePool,
    row: &InboxRow,
    event_type: &'static str,
    code: &'static str,
) -> Result<FiscalOutcome, FiscalError> {
    refuse_pre_acquire_with(pool, row, event_type, code, TryAgainKey::Recorded).await
}

/// Refuse `row` for good when its register is `DEREGISTERED` (`services::deregistered`): `422
/// REGISTER_DEREGISTERED`, the inbox row `REJECTED` with one audit row, nothing minted. `None` —
/// the register is not deregistered. Asked by the binding before the register's channel and key
/// are looked up (a finished register may have neither) and by [`run`] for every other caller;
/// `stage_acquire`'s mode guard stays the backstop.
pub(crate) async fn refuse_on_a_deregistered_register(
    pool: &SqlitePool,
    row: &InboxRow,
) -> Option<Result<FiscalOutcome, FiscalError>> {
    use crate::services::deregistered;
    match deregistered::is_deregistered(pool, &row.fiscal_number).await {
        Ok(false) => None,
        Ok(true) => Some(
            refuse_pre_acquire(
                pool,
                row,
                deregistered::REFUSED_EVENT,
                codes::REGISTER_DEREGISTERED,
            )
            .await,
        ),
        // Not read: the acquire's mode guard reads it again and decides.
        Err(error) => {
            tracing::warn!(
                fiscal_number = %row.fiscal_number,
                %error,
                "the register's mode could not be read before the request"
            );
            None
        }
    }
}

/// [`refuse_pre_acquire`] whose code may be a "try again later" one: `try_again_key` says what
/// becomes of the row then ([`refused_key`]).
async fn refuse_pre_acquire_with(
    pool: &SqlitePool,
    row: &InboxRow,
    event_type: &'static str,
    code: &'static str,
    try_again_key: TryAgainKey,
) -> Result<FiscalOutcome, FiscalError> {
    let fe = FiscalError::ShiftGuardRefused {
        request_id: row.request_id,
        code,
    };
    match terminalise_inbox_pre_acquire_with(
        pool,
        row,
        event_type,
        code_of(&fe),
        None,
        try_again_key,
    )
    .await?
    {
        PreAcquireTerminalise::Terminalised => Err(fe),
        PreAcquireTerminalise::NotNew => resolve_against_ledger(pool, row.request_id).await,
    }
}

/// A refusal that created nothing frees the request's key (PRRO_GATE-91d): the same request sent
/// again is a first request — refused again while the cause stands, carried out once it is gone
/// (after the Z, when the tax service answers, when codes arrive). The rule the listener fronts
/// follow for `GATEWAY_UPDATING` / `GATEWAY_STARTING`.
///
/// Called by the production binding (`inline_binding::InlineWritePath`) at ONE place — where the
/// write path returns to the request, inside the task that outlives a client who left — for every
/// `Err` it returns. So every refusal that leaves the inbox row `NEW` is covered without a call
/// per refusal site: the session BEGIN pending, the close reserve, the tax service unreachable,
/// the time limits, the internal faults before the mint, the binding's own before [`run`] — and
/// any added later.
///
/// Safe by construction: the lease (`NEW → PROCESSING`) is taken in the transaction that mints
/// the document, so a row still `NEW` proves this request minted nothing; the delete is guarded
/// `WHERE status = 'NEW'` and never drops a `PROCESSING` / `DONE` / `REJECTED` row (a refusal
/// that terminalised its row keeps it, and its repeat is answered from it as before; a "try again
/// later" one decided after the lease has already deleted it, [`refused_key`]). ONE short
/// transaction: the guarded delete and, only if it deleted, its Info audit row
/// `INGRESS_NEW_ROW_RELEASED` keyed by the request id, with the refusal's code and the document
/// type — no network, no crypto (invariant #1). A failed release (a busy database) is recorded as
/// the handler records one (`INGRESS_NEW_ROW_RELEASE_FAILED`, else a trace); the row then stays
/// `NEW` and the inbox reaper ends it, as before.
pub async fn release_refused_request(pool: &SqlitePool, row: &InboxRow, refusal: &FiscalError) {
    let request_id = row.request_id;
    let id_hex = hex_encode_lower(&request_id);
    let code = code_of(refusal);
    let payload = serde_json::json!({
        "request_id": id_hex,
        "fiscal_number": row.fiscal_number,
        "operation_type": row.operation_type,
        "code": code,
    })
    .to_string();
    let entity = id_hex.clone();
    let released = with_immediate(pool, move |tx| {
        Box::pin(async move {
            if ingress_inbox::delete_new_tx(tx, &request_id).await? {
                audit_log::append_tx(
                    tx,
                    "ingress_inbox",
                    &entity,
                    "INGRESS_NEW_ROW_RELEASED",
                    Severity::Info,
                    None,
                    Some(&payload),
                )
                .await?;
            }
            Ok::<(), anyhow::Error>(())
        })
    })
    .await;
    if let Err(err) = released {
        let detail = serde_json::json!({
            "request_id": id_hex,
            "code": code,
            "error": format!("{err:#}"),
        })
        .to_string();
        if let Err(audit_err) = audit_log::append(
            pool,
            "ingress_inbox",
            &id_hex,
            "INGRESS_NEW_ROW_RELEASE_FAILED",
            Severity::Warning,
            None,
            Some(&detail),
        )
        .await
        {
            tracing::error!(
                request_id = %id_hex,
                code,
                error = %format!("{err:#}"),
                audit_error = %audit_err,
                "a refused request's inbox row was not released and the failure could not be \
                 audited — the row stays NEW until the inbox reaper ends it"
            );
        }
    }
}

/// The cashier who opened the register's open shift — `OPENED` or
/// `OPENED_LOCAL_PENDING_DRAIN`, the shift a document would be bound to (as `stage_acquire`
/// resolves it) — or `None` when no shift is open. A pool read outside every write
/// transaction, under the caller's per-register lease (nothing moves the shift meanwhile).
async fn open_shift_opener(pool: &SqlitePool, fiscal_number: &str) -> sqlx::Result<Option<String>> {
    sqlx::query_scalar(
        "SELECT s.opened_by_cashier_id FROM node_state ns \
         JOIN shifts s ON s.shift_id = ns.current_shift_id \
         WHERE ns.fiscal_number = ? AND ns.shift_state IN (?, ?)",
    )
    .bind(fiscal_number)
    .bind(ShiftState::Opened.as_str())
    .bind(ShiftState::OpenedLocalPendingDrain.as_str())
    .fetch_optional(pool)
    .await
}

/// A client's request with its cashier named (operator's decision, bd `PRRO_GATE-52qe`): one that
/// names nobody is the work of whoever opened the shift, and one that opens a shift — of
/// `primary`, the register's default cashier. The ONE place a missing cashier is filled in; what
/// it returns is the only row the request goes on with, so the key, the checks, the document and
/// an offline re-issue all carry one cashier; the stored inbox row (still `NEW`) is given him too.
/// `None` — the row stands as it came: a cashier is named (whoever he is: a wrong one is refused
/// later, never replaced), nobody's shift is open (`NO_OPEN_SHIFT` stays the answer), or the
/// document is not the opener's alone (the Z / `SHIFT_CLOSE`: signed with the primary's key and
/// recorded with no cashier, as before).
///
/// The cashier is no part of the payload or its hash, so a repeat of the request — by the old
/// version's row too — meets the same document. The caller holds the register's write lease; an
/// opener that cannot be read, or a row that cannot be written, lets nothing through.
pub(crate) async fn with_its_cashier(
    pool: &SqlitePool,
    row: &InboxRow,
    primary: &str,
) -> Result<Option<InboxRow>, FiscalError> {
    if row.signed_by_cashier_id.is_some() {
        return Ok(None);
    }
    let failed = |e: sqlx::Error| {
        tracing::error!(
            target: "prro::services::write_path",
            fiscal_number = %row.fiscal_number,
            error = %e,
            "the cashier of a request that names nobody could not be filled in"
        );
        FiscalError::Internal {
            request_id: row.request_id,
            code: codes::ACQUIRE_INTERNAL,
        }
    };
    let cashier = match DocType::from_sql_str(&row.operation_type) {
        Some(DocType::ShiftOpen) => Some(primary.to_string()),
        Some(doc_type) if signer_guard::signed_only_by_the_opener(doc_type) => {
            open_shift_opener(pool, &row.fiscal_number)
                .await
                .map_err(failed)?
        }
        _ => None,
    };
    let Some(cashier) = cashier else {
        return Ok(None);
    };
    ingress_inbox::name_the_cashier_of_new(pool, &row.request_id, &cashier)
        .await
        .map_err(failed)?;
    Ok(Some(InboxRow {
        signed_by_cashier_id: Some(cashier),
        ..row.clone()
    }))
}

/// The key an offline session BEGIN is signed with. Live E11 / E11b (the tax service's test
/// server): inside a shift everything up to its close, the BEGIN included, must be signed by the
/// cashier who opened the shift — a BEGIN by anybody else is refused, while a Z or END by another
/// senior cashier is accepted. So a BEGIN that opens a session inside an open shift is signed
/// with the OPENER's key, whoever's document opens the session (a senior's offline Z included).
/// `Ok(None)` — the opener's key is not loaded on this register (cashier removed / key failed):
/// no BEGIN may be minted. Unchanged — `request_ctx`, the request's own key: no open shift (the
/// BEGIN before an offline SHIFT_OPEN, whose cashier becomes the opener), or no register keys
/// at hand (callers of [`run`] other than the production binding).
async fn begin_signer<'k>(
    pool: &SqlitePool,
    register_keys: Option<&'k crate::runtime::bindings::OperatorBindings>,
    fiscal_number: &str,
    request_ctx: &'k SigningContext,
) -> sqlx::Result<Option<&'k SigningContext>> {
    let Some(keys) = register_keys else {
        return Ok(Some(request_ctx));
    };
    Ok(match open_shift_opener(pool, fiscal_number).await? {
        Some(opener) => keys.signer_for(Some(&opener)).ok(),
        None => Some(request_ctx),
    })
}

/// Terminalise the inbox for a pre-acquire fail-closed arm (Z / SHIFT_OPEN /
/// BuildReject), where the row is still `NEW`.  ONE `with_immediate`: on
/// `acquire_lease` (NEW→PROCESSING) returning `Some`, run
/// `mark_rejected_if_processing_tx` then the audit append IN THE SAME tx
/// (atomic — a crash between the lease and the reject cannot leave an eternal
/// PROCESSING, invariant #4); on `None` (the row was NOT NEW — race/replay) no
/// mutation happens and we signal [`PreAcquireTerminalise::NotNew`] so the
/// caller resolves against the ledger.
async fn terminalise_inbox_pre_acquire(
    pool: &SqlitePool,
    row: &InboxRow,
    event_type: &'static str,
    code: &'static str,
) -> Result<PreAcquireTerminalise, FiscalError> {
    // Always recorded: a "try again later" code goes through the `_with` door, which can free the
    // key (`refused_key`).
    debug_assert!(!refused_key::is_try_again(code), "{code}");
    terminalise_inbox_pre_acquire_with(pool, row, event_type, code, None, TryAgainKey::Recorded)
        .await
}

/// [`terminalise_inbox_pre_acquire`] whose audit payload also carries `extra`'s fields, and which
/// — for a "try again later" code with `try_again_key` `Freed` — deletes the row instead of
/// recording it `REJECTED`, in the same transaction ([`refused_key`]).
async fn terminalise_inbox_pre_acquire_with(
    pool: &SqlitePool,
    row: &InboxRow,
    event_type: &'static str,
    code: &'static str,
    extra: Option<serde_json::Map<String, serde_json::Value>>,
    try_again_key: TryAgainKey,
) -> Result<PreAcquireTerminalise, FiscalError> {
    let request_id = row.request_id;
    let mut payload = serde_json::json!({
        "request_id": hex_encode_lower(&request_id),
        "fiscal_number": row.fiscal_number,
        "operation_type": row.operation_type,
        "code": code,
    });
    if let (Some(extra), Some(fields)) = (extra, payload.as_object_mut()) {
        fields.extend(extra);
    }
    let payload = payload.to_string();
    with_immediate(pool, move |tx| {
        Box::pin(async move {
            let id_hex = hex_encode_lower(&request_id);
            match ingress_inbox::acquire_lease(tx, &request_id).await? {
                Some(_leased) => {
                    audit_log::append_tx(
                        tx,
                        "ingress_inbox",
                        &id_hex,
                        event_type,
                        Severity::Warning,
                        None,
                        Some(&payload),
                    )
                    .await?;
                    let settled =
                        refused_key::free_refused_tx(tx, try_again_key, &request_id, code).await?
                            || ingress_inbox::mark_rejected_if_processing_tx(tx, &request_id)
                                .await?;
                    if !settled {
                        return Err(anyhow::anyhow!(
                            "terminalise_inbox_pre_acquire: just-leased inbox row {id_hex} \
                             was not PROCESSING (single-writer invariant breach)"
                        ));
                    }
                    Ok::<PreAcquireTerminalise, anyhow::Error>(PreAcquireTerminalise::Terminalised)
                }
                // Row was not NEW — a race/replay; do NOT terminalise.
                None => Ok(PreAcquireTerminalise::NotNew),
            }
        })
    })
    .await
    .map_err(|err| {
        // KNOWN letter-gap (review F1): on a DB fault here the row stays NEW
        // and we still return a FiscalError — the obligation is unsatisfiable
        // at fault time (a failing DB cannot record the terminalisation
        // either).  The production binding then tries to release the row
        // (`release_refused_request`); if that fails too, the key resolves to
        // 202 on replay until the inbox reaper ends the NEW row with no
        // fiscal_documents.  This trace is the only forensic record.
        tracing::error!(
            request_id = %hex_encode_lower(&request_id),
            event_type,
            error = %format!("{err:#}"),
            "terminalise_inbox_pre_acquire failed — inbox row left NEW"
        );
        FiscalError::Internal {
            request_id,
            code: codes::INBOX_TERMINALISE_FAILED,
        }
    })
}

/// Inline `fiscalize` orchestrator (A2.1b-core, SELL/RETURN only) — chains
/// `build_canonical → stage_acquire → stage_sign → dispatch → (Online) send →
/// online_confirm_on_ledger → advance_to_ack → finalize` into a `FiscalOutcome`.
///
/// **LIVE** — the production ingress binding (`inline_binding.rs:124`) and auto-Z
/// (`auto_z.rs:268`) call this holding `App::acquire_fn_gate(&row.fiscal_number)`
/// (invariant #2 at the runtime level; the DB lease CAS in `stage_acquire` is the
/// durable backstop). `run` opens NO `with_immediate` itself; every envelope is owned
/// by a reused stage, and the only IO (crypto sign, DPS send, inline lastChk)
/// sits strictly BETWEEN envelopes (invariant #1).
///
/// Non-happy arms are wired incrementally (see the TDD increments in the impl
/// spec); each lands with its own pinning test.
#[allow(clippy::too_many_arguments)] // individual deps keep `run` unit-testable
                                     // without `&App` (the binding bundles them).
pub async fn run(
    pool: &SqlitePool,
    pool_secure: &SqlitePool,
    dps: &dyn DpsChannel,
    sign_ctx: &SigningContext,
    fn_sign: &CheckSignBlob,
    _fn_gate: &OwnedMutexGuard<()>,
    row: &InboxRow,
    budget_gate: TimeBudgetGate<'_>,
) -> Result<FiscalOutcome, FiscalError> {
    let request_id = row.request_id;

    // A deregistered register issues nothing, whatever is asked: before every other gate.
    if let Some(refused) = refuse_on_a_deregistered_register(pool, row).await {
        return refused;
    }

    // PR-Z2 (online-half): SELL/RETURN **and** SHIFT_OPEN route live through the
    // happy-path stages below (SHIFT_OPEN reuses the same acquire→sign→send→
    // confirm→advance chain — the stages are doc-type-aware: acquire fires
    // edge 1 Created→Opening, send confirms edge 3 Opening→Opened).  Z-class
    // (Z_REPORT/SHIFT_CLOSE) stays fail-closed BEFORE build/acquire until the
    // Z-dispatch arm lands (next PR-Z2 step) — the inbox is still NEW, so the
    // pre-acquire terminalise leases+REJECTs atomically (no fiscal_documents
    // minted); on a race (row not NEW) it resolves against the ledger.
    match row.operation_type.as_str() {
        "Z_REPORT" | "SHIFT_CLOSE" => {
            // PR-Z2 (online-half): route the live Z dispatcher IFF the release
            // flag is set.  While `FULL_Z_SURFACE_READY` is false the arm stays
            // fail-closed (501 ZSurfaceNotReady); `run_z_dispatch` is wired +
            // tested directly and goes live when the step-4 flip flips the const
            // (in lock-step with the coupling-pin + the tripwire).  The old
            // `debug_assert(surface.is_err())` is superseded — the routing IS the
            // deliberate handling now.
            if ensure_full_z_surface_ready().is_ok() {
                // Operator decision 2026-12-09: a senior cashier's Z on a shift left in
                // manual reconciliation after the operator's ruling first releases the shift
                // (`shift_release`); then the normal Z below closes it.
                if row.operation_type == "Z_REPORT" {
                    if let Some(refused) =
                        release_for_senior_z(pool, dps, fn_sign, row, budget_gate).await
                    {
                        return refused;
                    }
                }
                // Boxed like `run_staged` below (the stack note there).
                return Box::pin(run_z_dispatch(
                    pool,
                    pool_secure,
                    dps,
                    sign_ctx,
                    fn_sign,
                    row,
                    budget_gate,
                ))
                .await;
            }
            // Build the error FIRST so the audit code comes from code_of —
            // audit ↔ returned error agree by construction (review HTTP-1;
            // the literal lives in one place, fence-tested → 501).
            let fe = FiscalError::ZSurfaceNotReady { request_id };
            return match terminalise_inbox_pre_acquire(
                pool,
                row,
                "INLINE_Z_SURFACE_NOT_READY",
                code_of(&fe),
            )
            .await?
            {
                PreAcquireTerminalise::Terminalised => Err(fe),
                PreAcquireTerminalise::NotNew => resolve_against_ledger(pool, request_id).await,
            };
        }
        // SHIFT_OPEN falls through to the live happy-path stages below.
        _ => {}
    }

    // Pilot P0 — a shift may only be opened with a key that outlives it (WebCheck's rule,
    // `key_validity`). Pre-acquire: the refusal mints nothing, consumes no local number and
    // leaves one audit row, exactly like the other pre-acquire refusals here. Checked
    // before the canonical build so an expiring key is reported as such, not masked by a
    // payload fault. Applies online and offline alike — the offline shift needs the key
    // for just as long.
    if let Err(valid_to) = key_validity::check_at_shift_open(
        &row.operation_type,
        sign_ctx.session.cert_valid_to(),
        budget_gate.clock.now_utc(),
    ) {
        tracing::info!(
            target: "prro::services::write_path",
            fiscal_number = %row.fiscal_number,
            key_valid_to = %valid_to.to_rfc3339(),
            margin_minutes = key_validity::MIN_KEY_VALIDITY_AT_SHIFT_OPEN_MINUTES,
            "SHIFT_OPEN refused: the signing key expires within the shift-open margin"
        );
        let fe = FiscalError::ShiftGuardRefused {
            request_id,
            code: codes::OPERATOR_KEY_EXPIRING,
        };
        return match terminalise_inbox_pre_acquire(
            pool,
            row,
            "SHIFT_OPEN_REFUSED_KEY_EXPIRING",
            code_of(&fe),
        )
        .await?
        {
            PreAcquireTerminalise::Terminalised => Err(fe),
            PreAcquireTerminalise::NotNew => resolve_against_ledger(pool, request_id).await,
        };
    }

    // Operator decision 2026-12-13 — every document inside a shift but its close is signed only
    // by the cashier who opened the shift (the tax service's test server: a sale by another
    // cashier, E9, and a senior cashier's SERVICE_IN, E39, in a shift another cashier opened →
    // `-2 "there can be only one signatory within a shift"`; only the close may be another
    // signer's, E9b). Refused HERE, pre-acquire and the same online and offline: before the
    // automatic offline entry, the session BEGIN, any mint, signature or send — nothing minted,
    // no local number or offline code consumed, the inbox row REJECTED with one audit row; 422
    // with the signer mismatch's own code. Offline this is the only check before the document
    // is committed locally (otherwise the drain refuses it → manual reconciliation of the
    // session). Which documents: `signer_guard`'s own list (the cash advance to a card too). A
    // client's request that named nobody carries the opener by now ([`with_its_cashier`]); one
    // that still names nobody over an open shift is refused like another cashier's. No open
    // shift → not judged here. The send stage's `signer_guard` stays as the backstop.
    if DocType::from_sql_str(&row.operation_type)
        .is_some_and(signer_guard::signed_only_by_the_opener)
    {
        match open_shift_opener(pool, &row.fiscal_number).await {
            Ok(Some(opener)) if row.signed_by_cashier_id.as_deref() != Some(opener.as_str()) => {
                return refuse_pre_acquire(
                    pool,
                    row,
                    "SIGNER_CASHIER_MISMATCH",
                    codes::SIGNER_CASHIER_MISMATCH,
                )
                .await;
            }
            Ok(_) => {}
            Err(e) => {
                // Fail-closed: an opener that cannot be read lets nothing through.
                tracing::error!(
                    target: "prro::services::write_path",
                    fiscal_number = %row.fiscal_number,
                    error = %e,
                    "the open shift's opener could not be read"
                );
                let fe = FiscalError::Internal {
                    request_id,
                    code: codes::ACQUIRE_INTERNAL,
                };
                return match terminalise_inbox_pre_acquire(
                    pool,
                    row,
                    "INLINE_SIGNER_CHECK_ERROR",
                    code_of(&fe),
                )
                .await?
                {
                    PreAcquireTerminalise::Terminalised => Err(fe),
                    PreAcquireTerminalise::NotNew => resolve_against_ledger(pool, request_id).await,
                };
            }
        }
    }

    let command = match build_canonical(row) {
        Ok(c) => c,
        Err(reject) => {
            // Pre-acquire (inbox still NEW): atomic lease+REJECT; on a race
            // (row not NEW) resolve against the ledger.
            let fe = map_build_reject(&reject, request_id);
            return match terminalise_inbox_pre_acquire(
                pool,
                row,
                "INLINE_BUILD_REJECT",
                code_of(&fe),
            )
            .await?
            {
                PreAcquireTerminalise::Terminalised => Err(fe),
                PreAcquireTerminalise::NotNew => resolve_against_ledger(pool, request_id).await,
            };
        }
    };

    // B10 (W10a) — the lazy DocType=9 BEGIN is ensured inside `run_staged` (the
    // common first-offline-doc seam), so it fires for SHIFT_OPEN / SELL / RETURN
    // AND the Z path (`run_z_dispatch` → `run_staged`) — regardless of which doc
    // type is the session's first offline doc.  (Review Finding B + HOLE A.)
    //
    // Stack: `Box::pin` keeps the pipeline's future (and `run_z_dispatch`'s above), the two
    // largest this function awaits, on the heap, so `run`'s own future stays small (13.9 KB
    // unboxed in a debug build). Every caller embeds `run`'s future, and a debug build gives
    // each embedding its own stack slots (no slot reuse at opt-level 0): unboxed, they were
    // ~0.4 MB of the fuzzer's op-dispatcher frame alone, and its 2 MiB test thread overflowed.
    // The same call, the same await, the same order — only where the future lives changes.
    Box::pin(run_staged(
        pool,
        pool_secure,
        dps,
        sign_ctx,
        fn_sign,
        row,
        command,
        budget_gate,
        Vec::new(),
    ))
    .await
}

/// Does a suspicion about the registration forbid the request's register, in the mode it is in now,
/// to mint a document (`registration_check::forbids_minting`)? Cannot be read — the request is
/// refused, nothing minted.
async fn minting_forbidden(pool: &SqlitePool, row: &InboxRow) -> Result<bool, FiscalError> {
    let asked = async {
        match node_state::get(pool, &row.fiscal_number).await? {
            Some(node) => {
                registration_check::forbids_minting(pool, &row.fiscal_number, node.mode).await
            }
            // No state row: the acquire refuses it by its own reason.
            None => Ok(false),
        }
    };
    asked.await.map_err(|e: sqlx::Error| {
        tracing::error!(error = %e, "the register's registration readings could not be read");
        FiscalError::Internal {
            request_id: row.request_id,
            code: codes::ACQUIRE_INTERNAL,
        }
    })
}

/// The shared staged pipeline (acquire → sign → dispatch → send → confirm →
/// advance → finalize) for an ALREADY-BUILT `command`.  Both the
/// SELL/RETURN/SHIFT_OPEN path (via `build_canonical`) and the live Z path
/// (`run_z_dispatch` → `build_z_canonical`) feed it verbatim — the stages are
/// doc-type-aware (acquire fires the shift edge, sign allocates the Z number,
/// send confirms the SENT edge), so the tail is shared, not duplicated.
/// `over_unconfirmed`: the receipts the Z gate let this Z through over, recorded where
/// the Z is minted; empty for every other document.
#[allow(clippy::too_many_arguments)]
async fn run_staged(
    pool: &SqlitePool,
    pool_secure: &SqlitePool,
    dps: &dyn DpsChannel,
    sign_ctx: &SigningContext,
    fn_sign: &CheckSignBlob,
    row: &InboxRow,
    command: CanonicalFiscalCommand,
    budget_gate: TimeBudgetGate<'_>,
    over_unconfirmed: Vec<UnconfirmedReceipt>,
) -> Result<FiscalOutcome, FiscalError> {
    let request_id = row.request_id;
    // Captured BEFORE `command` is moved into stage_acquire — the reject arm
    // (PR-Z2 step 3) needs it to scope the shift-class escalate.
    let doc_type = command.doc_type;
    // build_canonical / build_z_canonical validated driver_id is present + well-formed.
    let driver_id = row
        .driver_id
        .as_deref()
        .expect("build_canonical/build_z_canonical guarantees driver_id present");

    // While the tax service's "not registered" stands, the acquire's guard refuses a document of a
    // register that is not offline (`stage_acquire`, Step 3a′). The request goes to it as a BLOCKED
    // register's does: no look at the connection, no count of offline codes with an answer of its
    // own, no session BEGIN (each would be a spent attempt). A register that works offline is not
    // the subject: everything below is as without the suspicion. Nothing changes on the way: a
    // reading is recorded only under the caller's per-FN lease.
    let mut suspected = minting_forbidden(pool, row).await?;
    // Where the config says so, that register goes offline now, by the outage's own door and rules
    // (`auto_entry::enter`); where it may not, it is refused as without the setting. The request's
    // own document is what the codes are counted for. Boxed: this future must not grow by it.
    if suspected && budget_gate.enter_on_not_registered {
        use crate::services::offline_sync::auto_entry::{enter, Trigger};
        let entered = Box::pin(enter(
            pool,
            budget_gate.clock,
            budget_gate.toggles,
            &row.fiscal_number,
            Trigger::NotRegistered,
            doc_type,
        ))
        .await;
        if let Err(e) = entered {
            tracing::error!(error = %e, "automatic offline entry (not registered): decision failed");
            return Err(FiscalError::Internal {
                request_id,
                code: codes::ACQUIRE_INTERNAL,
            });
        }
        suspected = minting_forbidden(pool, row).await?;
    }

    // Automatic entry into OFFLINE on an outage (`offline_sync::auto_entry`).  FIRST in
    // the pre-mint lane: it may change the register's mode, and every gate below reads
    // that mode.  Runs only when the production binding turned it on; outside any write
    // tx (the probe is network I/O), under the caller's per-FN lease.  Nothing has been
    // acquired, signed or sent for this request yet, so whichever way it goes there is
    // no document to hold: the register is either moved to OFFLINE and the request goes
    // on as an offline one, or — when it may not work offline now — the request is
    // refused row-less (503, the SAME op retries: the production binding frees the
    // still-NEW row's key, `release_refused_request`), exactly like the two gates below.
    if let Some(auto) = budget_gate.auto_entry.filter(|_| !suspected) {
        use crate::services::offline_sync::auto_entry::{ensure_for, Outcome};
        match ensure_for(
            pool,
            &auto,
            budget_gate.clock,
            budget_gate.toggles,
            &row.fiscal_number,
            doc_type,
        )
        .await
        {
            // `StaysStopped`: the acquire refuses the request as on any stopped register.
            Ok(Outcome::NotNeeded | Outcome::Entered { .. } | Outcome::StaysStopped) => {}
            Ok(Outcome::NotEntered(_)) => {
                return Err(FiscalError::OfflineRefused {
                    request_id,
                    code: codes::DPS_UNREACHABLE,
                });
            }
            Err(e) => {
                // Fail-closed: a fault while deciding must not let the request through
                // as if the decision had been "online".
                tracing::error!(error = %e, "automatic offline entry: decision failed");
                return Err(FiscalError::Internal {
                    request_id,
                    code: codes::ACQUIRE_INTERNAL,
                });
            }
        }
    }

    // T2 (RULING 3.5) — offline code CLOSE-RESERVE gate.  BEFORE the lazy-BEGIN
    // mint AND before stage_acquire mints any row/lnd, refuse an ORDINARY offline
    // op (every document that takes a code inside the shift — SELL/RETURN/service
    // cash/EPZ …) when granting its code would starve the codes the shift
    // needs to CLOSE offline (the lazy BEGIN, if not yet issued, + the offline Z + the
    // BEGIN of a NEXT session, should the link return and drop again before the Z).
    // A row-less, pool-less, fail-closed 503 (mirrors ensure_offline_session_begin
    // below).  Close-path ops (offline Z / BEGIN / END) bypass by doc-type — they
    // always draw the reserve.  Placed HERE (not deeper at acquire) so a refused
    // SELL does NOT even trigger its lazy-BEGIN mint, keeping the pool intact for
    // the eventual BEGIN+Z close.  Invariant: «a shift is NEVER wedged
    // un-closable for lack of a code».  An offline SHIFT_OPEN is held to it too (operator's
    // decision 2 of 2026-12-20): it must leave the codes of its own shift's close.
    if !suspected {
        enforce_offline_close_reserve(pool, row, doc_type).await?;
    }

    // T3 (RULING 3.2/3.3) — the document-derived TIME-budget enforcement gate.
    // Placed in the SAME pre-mint lane as the T2 close-reserve: a NEW ordinary
    // SELL/RETURN over an ENFORCED budget (24h shift / 36h session / 168h month)
    // is refused row-less (503), BEFORE the lazy BEGIN mint / stage_acquire, so
    // no row/lnd/code is consumed. Close-path ops bypass by doc-type inside the
    // gate (the legal close is never blocked). Tracking is always on; the auto-Z
    // ticker owns the UNCONDITIONAL 24h close (RULING 3.4), separate from here.
    // Not judged under a suspicion about the registration, nor where the register itself refuses
    // the document (inside the gate): a limit speaks only where nothing else refuses.
    if !suspected {
        enforce_time_budgets(pool, budget_gate, row, doc_type).await?;
    }

    // Item 5b — an OFFLINE SHIFT_OPEN by a cashier whose shift is open on another
    // register of this gateway: refused here, row-less, BEFORE the lazy BEGIN / any
    // code / lnd (the tax service would refuse it only at the drain, taking the
    // session's receipts with it).  The detaching open is judged
    // too: another cashier may open the next shift (E50), not one busy on another register.
    let open_elsewhere = if suspected {
        None
    } else {
        cashier_shift_open_elsewhere(pool, row, &command).await?
    };
    if let Some(other) = open_elsewhere {
        let fe = FiscalError::CashierShiftOpenElsewhere {
            request_id,
            other_fiscal_number: other.clone(),
        };
        let mut extra = serde_json::Map::new();
        extra.insert("other_fiscal_number".into(), other.into());
        return match terminalise_inbox_pre_acquire_with(
            pool,
            row,
            "INLINE_CASHIER_SHIFT_OPEN_ELSEWHERE",
            code_of(&fe),
            Some(extra),
            budget_gate.try_again_key,
        )
        .await?
        {
            PreAcquireTerminalise::Terminalised => Err(fe),
            PreAcquireTerminalise::NotNew => resolve_against_ledger(pool, request_id).await,
        };
    }

    // B10 (W10a) — the COMMON first-offline-doc seam.  BEFORE this doc mints,
    // ensure the session's DocType=9 BEGIN is issued (or fail-closed if a crashed
    // BEGIN rests non-terminal) — for SHIFT_OPEN / SELL / RETURN / Z_REPORT /
    // SHIFT_CLOSE alike (Finding B + HOLE A).  The BEGIN takes the LOWEST offline
    // lnd (drains first, opens the DPS offline window) and its
    // `unsigned_xml_sha256` becomes this doc's chain `previous_hash`.  Runs on the
    // caller's held FN gate (sequential sub-drive) and OUTSIDE every write tx
    // (INV-1: the BEGIN signs in its own `run_staged` sign stage).  The boundary
    // docs themselves are excluded inside the helper (no recursion).
    if !suspected {
        ensure_offline_session_begin(
            pool,
            pool_secure,
            dps,
            sign_ctx,
            fn_sign,
            row,
            &command,
            budget_gate,
        )
        .await?;
    }

    // A code request (T=112) whose answer was lost is a link of the tax service's chain it may
    // have taken while our seed stayed behind: settle it BEFORE this document is signed on that
    // seed (`stage_sign` reads it into `previous_hash`).  HERE because the register's mode is
    // final now — the automatic offline entry, the one thing in this lane that changes it, ran
    // first — while nothing of the document exists yet: no row, no local number, no reservation.
    // For a register trading ONLINE and MARKED only (an unmarked one costs a set lookup); an
    // offline document is not the subject.  Under the caller's per-FN lease, the question outside
    // every write tx (INV-1).  Never refuses: whatever it finds, the document goes on as before.
    // Boxed so that this future does not grow by the question's (the stack note in `run`).
    if let Some(marks) = budget_gate.unsettled_codes {
        if marks.is_set(&row.fiscal_number) {
            Box::pin(
                crate::services::offline_sync::offline_code_replenish::settle_before_document(
                    pool,
                    dps,
                    fn_sign,
                    marks,
                    &row.fiscal_number,
                ),
            )
            .await;
        }
    }

    let acq = match stage_acquire::run_with(
        pool,
        pool_secure,
        driver_id,
        request_id,
        command,
        budget_gate.try_again_key,
        over_unconfirmed,
    )
    .await
    {
        Ok(r) => r,
        Err(_e) => {
            // stage_acquire's lease+PREPARED is one tx that rolls back on
            // error → the inbox is still NEW → pre-acquire terminalise (atomic).
            let fe = FiscalError::Internal {
                request_id,
                code: codes::ACQUIRE_INTERNAL,
            };
            return match terminalise_inbox_pre_acquire(
                pool,
                row,
                "INLINE_ACQUIRE_ERROR",
                code_of(&fe),
            )
            .await?
            {
                PreAcquireTerminalise::Terminalised => Err(fe),
                PreAcquireTerminalise::NotNew => resolve_against_ledger(pool, request_id).await,
            };
        }
    };
    let ctx = match acq {
        WorkerProcessResult::Proceed(ctx) | WorkerProcessResult::Resumed(ctx) => ctx,
        WorkerProcessResult::Noop => {
            // decision e: an inline Noop is UNEXPECTED under A4 (the handler
            // hands a freshly-Created NEW row) → audit Critical for
            // observability; NEVER blind-terminalise — resolve the truth from
            // the ledger (terminal/in-flight → return it; empty → Internal/500).
            let id_hex = hex_encode_lower(&request_id);
            if let Err(err) = audit_log::append(
                pool,
                "ingress_inbox",
                &id_hex,
                "INLINE_NOOP_UNEXPECTED",
                Severity::Critical,
                None,
                None,
            )
            .await
            {
                // Best-effort by design (the ledger answer must still go
                // out), but a failed CRITICAL audit is never silent.
                tracing::error!(
                    request_id = %id_hex,
                    error = %err,
                    "INLINE_NOOP_UNEXPECTED critical audit append failed"
                );
            }
            return resolve_against_ledger(pool, request_id).await;
        }
        WorkerProcessResult::Rejected { reason } => {
            // stage_acquire ALREADY settled the inbox row (REJECTED + audit, or — a client's
            // "try again later" — deleted, `refused_key`); map ONLY — do NOT re-terminalise
            // (CORRECTION 5).
            return Err(map_rejection(&reason, request_id));
        }
    };
    let doc_id = ctx.document.document_id;
    let fiscal_number = ctx.document.fiscal_number.clone();

    match stage_sign::run(pool, sign_ctx, ctx).await {
        Ok(_signing) => {}
        Err(e) => {
            let fe = map_sign_error(&e, request_id);
            terminalise_inbox(pool, row, "INLINE_SIGN_FAIL", code_of(&fe)).await?;
            return Err(fe);
        }
    }

    let route = match dispatch_post_sign(pool, doc_id, &fiscal_number).await {
        Ok(r) => r,
        Err(_e) => {
            let fe = FiscalError::Internal {
                request_id,
                code: codes::DISPATCH_INTERNAL,
            };
            terminalise_inbox(pool, row, "INLINE_DISPATCH_ERROR", code_of(&fe)).await?;
            return Err(fe);
        }
    };
    match route {
        PostSignRoute::Refused(reason) => {
            let fe = map_dispatcher_refusal(&reason, request_id);
            let fe = stopped_register::name_the_stop(pool, &fiscal_number, fe).await;
            terminalise_inbox(pool, row, "INLINE_DISPATCH_REFUSED", code_of(&fe)).await?;
            Err(fe)
        }
        PostSignRoute::Offline { outcome, .. } => {
            match outcome {
                // A transient/ambiguous DPS auto-offline is a SUCCESS, not an Err:
                // the doc is durably at OFFLINE_LOCAL_ACK (200). No DPS id yet — the
                // receipt is known by its offline fiscal number (bd PRRO_GATE-bum).
                OfflineAckOutcome::Applied { document_id, .. } => Ok(FiscalOutcome {
                    document_id,
                    fiscal_id: None,
                    fiscal_ts: None,
                    document_state: DocState::OfflineLocalAck,
                    report_xml: None,
                    offline: Some(offline_issue_just_applied(pool, request_id, row).await),
                }),
                OfflineAckOutcome::Refused(reason) => {
                    // CORRECTION 4: granular — node-mode → OfflineRefused/503
                    // with precise code; race/structural → Internal/500 (NOT a
                    // blanket 503).
                    // A stop here is never "waits for the tax service": over a hold the fence refuses
                    // first (`stage_offline_ack`, before the mode; its one exemption needs `OFFLINE`).
                    let fe = map_offline_refusal(&reason, request_id);
                    terminalise_inbox(pool, row, "INLINE_OFFLINE_REFUSED", code_of(&fe)).await?;
                    Err(fe)
                }
            }
        }
        PostSignRoute::Online { .. } => {
            let send = match stage_send::run(pool, dps, doc_id, Some(sign_ctx)).await {
                Ok(o) => o,
                Err(e) => {
                    let fe = map_send_error(&e, request_id);
                    tracing::error!(
                        request_id = %hex_encode_lower(&request_id),
                        error = %format!("{e:#}"),
                        "inline send failed inside the gateway"
                    );
                    return close_unless_the_document_may_have_left(
                        pool,
                        row,
                        "INLINE_SEND_ERROR",
                        fe,
                    )
                    .await;
                }
            };
            // GOTCHA (arch-planner): `classify_send_outcome` drops `attempt_no`
            // on the Proceed arm — capture it from `Sent` BEFORE classifying,
            // since `advance_to_ack`'s audit payload needs it.
            let sent_attempt_no = match &send {
                StageSendOutcome::Sent { attempt_no, .. } => Some(*attempt_no),
                _ => None,
            };
            // The tax service's own code and text of a routed (refused) send, for the
            // caller of a refused SHIFT_OPEN — `classify_send_outcome` drops them.
            let server_refusal = match &send {
                StageSendOutcome::Routed {
                    wire_status_code,
                    wire_error_message,
                    ..
                } => {
                    let text = wire_error_message.as_deref().unwrap_or("");
                    let elsewhere = shift_open_elsewhere(text);
                    Some(ServerRefusal {
                        detail: format!(
                            "tax service code {}: {text}",
                            wire_status_code.map_or_else(|| "none".to_string(), |c| c.to_string()),
                        ),
                        shift_open_elsewhere: elsewhere.is_some(),
                        other_fiscal_number: elsewhere.flatten(),
                    })
                }
                _ => None,
            };
            match classify_send_outcome(send, request_id) {
                SendDisposition::Reject(fe) => {
                    // P1 2026-12-13 (operator decisions) — a DEFINITE refusal of an online
                    // shift document (the doc went Sending→Rejected; `DpsRejected` is
                    // produced only for a routed `Rejected` target) did not open / close the
                    // shift: take the shift back and answer the refusal the way a refused
                    // SELL is answered, carrying the server's code and text.  If the undo's
                    // condition does not hold, the manual-reconciliation escalation below
                    // stays.
                    let undone = is_shift_class(doc_type)
                        && matches!(fe, FiscalError::DpsRejected { .. })
                        && match undo_refused_shift_document(
                            pool,
                            &fiscal_number,
                            doc_id,
                            server_refusal.clone(),
                        )
                        .await
                        {
                            Ok(applied) => applied,
                            // The envelope rolled back (no audit row): log, then escalate.
                            Err(e) => {
                                tracing::error!(fiscal_number = %fiscal_number, document_id = %hex_encode_lower(doc_id.as_bytes()), error = %format!("{e:#}"), "the undo of a refused shift document failed; escalating to manual reconciliation");
                                false
                            }
                        };
                    if undone {
                        let refused = FiscalError::DpsRejected {
                            request_id,
                            server_refusal,
                        };
                        let event = if doc_type == DocType::ShiftOpen {
                            "INLINE_SHIFT_OPEN_REJECT"
                        } else {
                            "INLINE_Z_CLOSE_REJECT"
                        };
                        terminalise_inbox(pool, row, event, code_of(&refused)).await?;
                        return Err(refused);
                    }
                    // PR-Z2 step 3 (S5-A minimal-viable): any OTHER SHIFT-CLASS doc
                    // reject (a SHIFT_OPEN / Z_REPORT / SHIFT_CLOSE whose undo
                    // condition missed) escalates the FN shift to RMR (edge 4
                    // Opening→RMR / edge 12 Closing→RMR).  The reject REASON (a pure DocumentReject vs a
                    // Server hard-reject) is INDISTINGUISHABLE at this layer —
                    // `RoutingDecision` collapses both to `(Rejected, TerminalReject)`
                    // and does NOT carry the `AuthorizationKind` — so both
                    // conservatively escalate to RMR (the designed catch-all
                    // operator surface for shift/Z anomalies, CLAUDE.md
                    // trigger-family 2).  Edge 11 (`Closing→Opened`) is taken above
                    // for every definite refusal of an online Z / close (operator
                    // decision 2026-12-13); the reason-surfacing `ShiftRecoveryClass`
                    // stays a NAMED RESIDUAL (the recovery increment).  A
                    // SELL/RETURN reject stays a per-doc terminal — it MUST NOT kill
                    // the shift.  The doc rests `Rejected` (D2, pre-SENT) either way.
                    if is_shift_class(doc_type) {
                        let rmr =
                            escalate_shift_class_reject(pool, &fiscal_number, doc_id, request_id)
                                .await;
                        terminalise_inbox(pool, row, "INLINE_Z_SHIFT_REJECT", code_of(&rmr))
                            .await?;
                        Err(rmr)
                    } else {
                        // `fe` is ALREADY mapped by classify_send_outcome (terminal
                        // DPS reject / signer mismatch / structural) — terminalise
                        // with its own code, then return it; no re-mapping.
                        terminalise_inbox(pool, row, "INLINE_SEND_REJECT", code_of(&fe)).await?;
                        Err(fe)
                    }
                }
                SendDisposition::InProgress => {
                    // CS-3 S7-1: report the ACTUAL persisted state, NOT the routing target.  Post
                    // cutover the composed apply HOLDS a transient (`SubmittedUnknown`) in `SENDING`
                    // (`PENDING_APPLY` + STOP) — there is NO auto-redrive (R1/R2 retired the ER edge;
                    // resolution is probe/operator, see `project_backlog_classify_send_outcome`).
                    // The reported `document_state` string MUST be truthful — first-pass ↔ replay parity
                    // (`replay.rs` reads `fd.state`).  A read miss/error defaults to the held
                    // `SENDING` (the near-certain in-flight state) rather than downgrading a
                    // successful 202 to a 500.
                    let document_state = fiscal_documents::state_by_document_id(pool, doc_id)
                        .await
                        .ok()
                        .flatten()
                        .unwrap_or(DocState::Sending);
                    Ok(FiscalOutcome {
                        document_id: doc_id,
                        fiscal_id: None,
                        fiscal_ts: None,
                        document_state,
                        report_xml: None,
                        offline: None,
                    })
                }
                SendDisposition::NeverLeft => {
                    reissue_never_left(
                        pool,
                        pool_secure,
                        dps,
                        sign_ctx,
                        fn_sign,
                        row,
                        doc_type,
                        doc_id,
                        budget_gate,
                    )
                    .await
                }
                SendDisposition::ResolveReplay { observed } => {
                    // No-wire idempotent re-entry / race (stage_send StateConflict
                    // / DocumentMissing): resolve the durable truth from the
                    // ledger, never a phantom terminal 500.  On a TERMINAL
                    // resolver verdict, also terminalise OUR lease (review
                    // OCF-3/F2 — this arm owns the PROCESSING row, unlike the
                    // Noop/NotNew arms which must not touch a foreign lease).
                    tracing::warn!(
                        request_id = %hex_encode_lower(&request_id),
                        observed = ?observed,
                        "inline send hit a no-wire replay/race; resolving from the ledger"
                    );
                    match resolve_against_ledger(pool, request_id).await {
                        Ok(outcome) => Ok(outcome),
                        Err(fe) => {
                            if is_terminal_ledger_verdict(&fe) {
                                terminalise_inbox(
                                    pool,
                                    row,
                                    "INLINE_RESOLVE_TERMINAL",
                                    code_of(&fe),
                                )
                                .await?;
                            } else {
                                // Unknown truth — leave OUR lease PROCESSING
                                // so recovery converges; replay answers from
                                // the ledger (never a false REJECTED).
                                tracing::warn!(
                                    request_id = %hex_encode_lower(&request_id),
                                    code = code_of(&fe),
                                    "ledger resolve was inconclusive; lease left \
                                     PROCESSING for recovery"
                                );
                            }
                            Err(fe)
                        }
                    }
                }
                SendDisposition::Proceed { server_fiscal_no } => {
                    let attempt_no = sent_attempt_no
                        .expect("Sent disposition implies a captured Sent attempt_no");
                    // Online Sent→ACK confirm (Q1 = b): inline lastChk recovers
                    // the KVT1 evidence stage_send discarded, then advance_to_ack.
                    match online_confirm_on_ledger(
                        pool,
                        dps,
                        fn_sign,
                        &fiscal_number,
                        doc_id,
                        &server_fiscal_no,
                    )
                    .await
                    {
                        Some(kvt1_raw_bytes) => {
                            match advance_to_ack(
                                pool,
                                doc_id,
                                kvt1_raw_bytes,
                                &server_fiscal_no,
                                DocState::Sent,
                                Some(i64::from(attempt_no)),
                            )
                            .await
                            {
                                Ok(()) => {
                                    // First-pass↔replay parity (review OCF-1):
                                    // surface the `first_kvt1_at` stamp the
                                    // advance just wrote (the Sent→Kvt1 CAS
                                    // stamps it).  Best-effort read-only — a
                                    // failed read degrades to fiscal_ts=None
                                    // rather than failing an ACKed receipt.
                                    let fiscal_ts =
                                        fiscal_documents::terminal_outcome_by_request_id(
                                            pool,
                                            &request_id,
                                        )
                                        .await
                                        .ok()
                                        .flatten()
                                        .and_then(|o| o.first_kvt1_at);
                                    Ok(FiscalOutcome {
                                        document_id: doc_id,
                                        fiscal_id: Some(server_fiscal_no),
                                        fiscal_ts,
                                        document_state: DocState::Ack,
                                        report_xml: None,
                                        offline: None,
                                    })
                                }
                                Err(ConfirmError::ChainSeedMismatch { .. }) => {
                                    // SW-4 (A.3 PR-B step 8): a chain-seed breach is NOT
                                    // a StructuralDrift — it is the online-lane seed-fork
                                    // surface (AUD-L2-1b). ESCALATE the FN to Manual
                                    // reconciliation (durable operator surface), mirroring
                                    // the online-convergence tick + boot-KVT2 arms, instead
                                    // of blind-terminalising the receipt REJECTED. The doc
                                    // rests durably at `Sent`/`Kvt2` (the advance envelope
                                    // rolled back); the RMR shift IS the operator surface,
                                    // so we do NOT terminalise the inbox (that would falsely
                                    // REJECT an issued-unconfirmed receipt) — return the same
                                    // SHIFT_MANUAL_RECON 500 any RMR-blocked request yields,
                                    // leaving the lease for operator-driven resolution.
                                    //
                                    // DORMANT post-PR-A: no producer reaches this arm today
                                    // (the inline lane is UnimplementedWritePath-bound in
                                    // prod, and finalize's ChainSeedMismatch producer was
                                    // removed in PR-A — see StageFinalizeError::
                                    // ChainSeedMismatch). This wires the ROUTING so a
                                    // producer returning here (PR-C scan→escalate) lands on
                                    // the manual-recon seam, not the drift terminaliser.
                                    // Escalate is idempotent (already-RMR → clean no-op).
                                    // Extracted to `escalate_inline_chain_seed_mismatch` so
                                    // the routing is unit-pinnable via synthetic injection
                                    // (the producer is DORMANT, so it cannot be reached
                                    // through the full inline path today).
                                    Err(escalate_inline_chain_seed_mismatch(
                                        pool,
                                        &row.fiscal_number,
                                        doc_id,
                                        request_id,
                                    )
                                    .await)
                                }
                                Err(ConfirmError::StructuralDrift { .. }) => {
                                    // A routing/structural drift (NOT a chain-seed breach):
                                    // the doc stays durably at `Sent`/`Kvt2` (the advance
                                    // envelopes rolled back) — sent, so our own error is no
                                    // verdict on it: audited, the request left open, answered
                                    // as the document stands. No producer reaches this arm.
                                    let fe = FiscalError::Internal {
                                        request_id,
                                        code: codes::REPLAY_LEDGER_DRIFT,
                                    };
                                    close_unless_the_document_may_have_left(
                                        pool,
                                        row,
                                        "INLINE_ADVANCE_DRIFT",
                                        fe,
                                    )
                                    .await
                                }
                                Err(ConfirmError::Database { .. })
                                | Err(ConfirmError::Infrastructure { .. }) => {
                                    // The advance envelope rolled back: the doc is
                                    // still durably `Sent`.  Resolve against the
                                    // ledger (→ 202), NEVER a blind terminal 500.
                                    // On a TERMINAL resolver verdict, terminalise
                                    // OUR lease too (review OCF-3/F2).
                                    match resolve_against_ledger(pool, request_id).await {
                                        Ok(outcome) => Ok(outcome),
                                        Err(fe) => {
                                            if is_terminal_ledger_verdict(&fe) {
                                                terminalise_inbox(
                                                    pool,
                                                    row,
                                                    "INLINE_RESOLVE_TERMINAL",
                                                    code_of(&fe),
                                                )
                                                .await?;
                                            } else {
                                                tracing::warn!(
                                                    request_id =
                                                        %hex_encode_lower(&request_id),
                                                    code = code_of(&fe),
                                                    "ledger resolve was inconclusive; \
                                                     lease left PROCESSING for recovery"
                                                );
                                            }
                                            Err(fe)
                                        }
                                    }
                                }
                            }
                        }
                        None => Ok(FiscalOutcome {
                            // Inline lastChk had no KVT1 evidence (transient /
                            // empty data_sign / an answer that does not name
                            // the document): leave the doc at `Sent` → 202
                            // IN_PROGRESS; drain/B1 completes the KVT2 confirm.
                            // NOT a terminal failure, NOT a fake ACK. The DPS
                            // id IS known (stamped by stage_send) — informational.
                            document_id: doc_id,
                            fiscal_id: Some(server_fiscal_no),
                            fiscal_ts: None,
                            document_state: DocState::Sent,
                            report_xml: None,
                            offline: None,
                        }),
                    }
                }
            }
        }
    }
}

/// The online send of `row`'s document could not open the connection to the tax service (the
/// transport-minted `NoResponse{LocalHandshakeFailure}`: not one byte written), and the apply
/// aborted the document (`Sending → Aborted`, the register NOT stopped). Serve the SAME request
/// again, offline — exactly what the automatic entry would have done had its probe caught the
/// outage first (operator 2026-12-12, "lost answer like WebCheck and the protocol"):
///
/// 1. may the register work offline now? — auto-entry's own predicate and machinery
///    (`auto_entry::enter`, `admin::go_offline_as`); if not, the request is refused
///    `DPS_UNREACHABLE` (its inbox row terminalised), the register stays usable;
/// 2. the request is copied under its DERIVED request id (`fiscal_documents::reissue_request_id`,
///    deterministic) and that row runs through the same pipeline, now offline: a new document,
///    a new lnd, an offline code;
/// 3. the original inbox row is closed `DONE` (audited `SEND_NEVER_LEFT_REISSUED`); its answer —
///    now and on every replay — is the re-issued document (`terminal_outcome_by_request_id`'s
///    redirect).
///
/// One issued document per request: the aborted one was never issued, the re-issue is the only
/// one. Runs under the caller's per-register lease, outside any write transaction (signing is in
/// the sub-run's own sign stage). A re-issue is never re-issued (its row is recognised by its
/// idempotency key; it is offline anyway: no wire).
#[allow(clippy::too_many_arguments)]
async fn reissue_never_left(
    pool: &SqlitePool,
    pool_secure: &SqlitePool,
    dps: &dyn DpsChannel,
    sign_ctx: &SigningContext,
    fn_sign: &CheckSignBlob,
    row: &InboxRow,
    doc_type: DocType,
    aborted: DocumentId,
    budget_gate: TimeBudgetGate<'_>,
) -> Result<FiscalOutcome, FiscalError> {
    use crate::services::offline_sync::auto_entry::{enter, Trigger};
    let request_id = row.request_id;
    let refused = FiscalError::OfflineRefused {
        request_id,
        code: codes::DPS_UNREACHABLE,
    };

    // 1. May the register work offline now?
    let is_reissue = row
        .idempotency_key
        .starts_with(fiscal_documents::REISSUE_IDEMPOTENCY_KEY_PREFIX);
    let offline = !is_reissue
        && match enter(
            pool,
            budget_gate.clock,
            budget_gate.toggles,
            &row.fiscal_number,
            Trigger::SendNeverLeft,
            doc_type,
        )
        .await
        {
            Ok(_) => matches!(
                node_state::get(pool, &row.fiscal_number).await,
                Ok(Some(ns)) if ns.mode == NodeMode::Offline
            ),
            Err(e) => {
                tracing::error!(error = %format!("{e:#}"), "never-left send: offline entry failed");
                false
            }
        };
    if !offline {
        terminalise_inbox(
            pool,
            row,
            "INLINE_SEND_NEVER_LEFT_REFUSED",
            code_of(&refused),
        )
        .await?;
        return Err(refused);
    }

    // 2. The same request under its derived id, through the same pipeline — now offline.
    let derived_id = fiscal_documents::reissue_request_id(&request_id);
    let entry = ingress_inbox::NewInboxEntry {
        request_id: derived_id,
        fiscal_number: row.fiscal_number.clone(),
        protocol: row.protocol,
        operation_type: row.operation_type.clone(),
        idempotency_key: fiscal_documents::reissue_idempotency_key(&request_id),
        payload_json: row.payload_json.clone(),
        payload_sha256_canonical: row.payload_sha256_canonical,
        correlation_id: row.correlation_id.clone(),
        signed_by_cashier_id: row.signed_by_cashier_id.clone(),
        driver_id: row.driver_id.clone(),
        business_ts: row.business_ts.clone(),
        total_sum_kop: row.total_sum_kop,
    };
    let internal = FiscalError::Internal {
        request_id,
        code: codes::ACQUIRE_INTERNAL,
    };
    let derived = match ingress_inbox::insert(pool, &entry).await {
        Ok(ingress_inbox::InboxInsertOutcome::Created(r)) => r,
        other => {
            // The derived row can exist only if this request was re-issued already — which the
            // single document per request id rules out — or a client used the reserved key.
            tracing::error!(
                request_id = %hex_encode_lower(&request_id),
                outcome = ?other.map(|o| matches!(o, ingress_inbox::InboxInsertOutcome::Created(_))),
                "never-left send: the re-issue inbox row could not be created"
            );
            terminalise_inbox(
                pool,
                row,
                "INLINE_SEND_NEVER_LEFT_REFUSED",
                code_of(&internal),
            )
            .await?;
            return Err(internal);
        }
    };
    let command = match build_canonical(&derived) {
        Ok(c) => c,
        Err(_) => {
            let _ = ingress_inbox::delete_new_by_request_id(pool, &derived_id).await;
            terminalise_inbox(
                pool,
                row,
                "INLINE_SEND_NEVER_LEFT_REFUSED",
                code_of(&internal),
            )
            .await?;
            return Err(internal);
        }
    };
    // `Box::pin` breaks the recursion `run_staged → reissue_never_left → run_staged`; depth 1:
    // the sub-run is offline (no wire, so no second never-left), and a re-issue row is refused
    // above in any case.
    let reissued = Box::pin(run_staged(
        pool,
        pool_secure,
        dps,
        sign_ctx,
        fn_sign,
        &derived,
        command,
        budget_gate.for_the_gateways_own_request(),
        Vec::new(),
    ))
    .await;

    // 3. The original request is answered by the re-issued document.
    match reissued {
        Ok(outcome) if outcome.document_state == DocState::OfflineLocalAck => {
            close_reissued(pool, row, aborted, derived_id, outcome.document_id).await;
            Ok(outcome)
        }
        other => {
            // The sub-run's answer is not the ledger: a fault after the re-issue's offline commit
            // leaves an ISSUED receipt behind a failed answer. The re-issue's own document decides
            // — an issued one is the request's answer, never a refusal.
            match fiscal_documents::terminal_outcome_of_request(pool, &derived_id).await {
                Ok(Some(o)) if is_issued_reissue(&o) => {
                    let outcome = terminal_to_outcome(o, request_id)?;
                    close_reissued(pool, row, aborted, derived_id, outcome.document_id).await;
                    return Ok(outcome);
                }
                Ok(_) => {}
                Err(e) => {
                    // Unknown truth: the original row stays PROCESSING and the inbox reaper
                    // converges it from the ledger (the redirect) — never a refusal of a
                    // receipt that may be issued.
                    tracing::error!(
                        request_id = %hex_encode_lower(&request_id),
                        error = %e,
                        "never-left send: the re-issue's document could not be read"
                    );
                    return Err(FiscalError::Internal {
                        request_id,
                        code: codes::REPLAY_LEDGER_DRIFT,
                    });
                }
            }
            // Not issued offline (a refusal of the offline lane: a time budget, the close
            // reserve, …). The derived row, if still NEW, is released; the original request is
            // refused with the sub-run's own answer.
            let _ = ingress_inbox::delete_new_by_request_id(pool, &derived_id).await;
            let fe = match other {
                Err(fe) => fe,
                Ok(_) => internal,
            };
            let code = code_of(&fe);
            terminalise_inbox(pool, row, "INLINE_SEND_NEVER_LEFT_REFUSED", code).await?;
            Err(retarget(fe, request_id))
        }
    }
}

/// Is the re-issue's document ISSUED: the documents the ONE table ([`told_of`]) answers as completed
/// — accepted, and, a re-issue being an offline document, on its way through the drain or waiting
/// for a person's ruling about its delivery.
fn is_issued_reissue(o: &TerminalOutcome) -> bool {
    matches!(told_of(o), Told::Issued | Told::IssuedOffline)
}

/// Close the original request of a send that never left: its inbox row `DONE`, audited
/// `SEND_NEVER_LEFT_REISSUED`, in one transaction. Best-effort: the receipt IS issued, so a
/// failure is logged and the inbox reaper converges the row (its ledger answer is the re-issued
/// document, `terminal_outcome_by_request_id`'s redirect).
async fn close_reissued(
    pool: &SqlitePool,
    row: &InboxRow,
    aborted: DocumentId,
    derived_id: [u8; 16],
    reissued: DocumentId,
) {
    let request_id = row.request_id;
    let payload = serde_json::json!({
        "request_id": hex_encode_lower(&request_id),
        "fiscal_number": row.fiscal_number,
        "aborted_document_id": hex_encode_lower(aborted.as_bytes()),
        "reissue_request_id": hex_encode_lower(&derived_id),
        "reissued_document_id": hex_encode_lower(reissued.as_bytes()),
    })
    .to_string();
    let closed = with_immediate(pool, move |tx| {
        Box::pin(async move {
            let done = ingress_inbox::mark_done_tx(tx, &request_id).await?;
            audit_log::append_tx(
                tx,
                "ingress_inbox",
                &hex_encode_lower(&request_id),
                "SEND_NEVER_LEFT_REISSUED",
                Severity::Warning,
                None,
                Some(&payload),
            )
            .await?;
            Ok::<bool, anyhow::Error>(done)
        })
    })
    .await;
    if !matches!(closed, Ok(true)) {
        tracing::warn!(
            request_id = %hex_encode_lower(&request_id),
            "never-left send: re-issued, but the original inbox row was not closed DONE"
        );
    }
}

/// The same refusal, answered for `request_id` (a sub-run's error carries its own request id).
fn retarget(fe: FiscalError, request_id: [u8; 16]) -> FiscalError {
    match fe {
        FiscalError::OfflineRefused { code, .. } => {
            FiscalError::OfflineRefused { request_id, code }
        }
        FiscalError::Internal { code, .. } => FiscalError::Internal { request_id, code },
        FiscalError::ShiftGuardRefused { code, .. } => {
            FiscalError::ShiftGuardRefused { request_id, code }
        }
        other => other,
    }
}

/// B10 (W10a) — ensure the active offline session has its DocType=9
/// (OFFLINE_SESSION_BEGIN) minted+issued BEFORE the FIRST offline doc of the
/// session signs.
///
/// **Fires for the FIRST offline doc of ANY type** (SHIFT_OPEN / SELL / RETURN /
/// Z_REPORT / SHIFT_CLOSE) — hoisted to the common `run_staged` seam (review
/// Finding B + HOLE A, 2026-07-08).  A Pattern-C shift opens OFFLINE, so the
/// first offline doc is a SHIFT_OPEN, NOT a SELL; and the offline-Z surface is
/// live — both must be bracketed by the BEGIN too.  The BEGIN must ALWAYS be
/// the lowest-lnd offline doc so the drain sends `[9, <first doc>, …, 10]` and
/// the DPS offline window is opened before ANY offline doc is drained.  Only
/// the boundary docs themselves (`OfflineSessionBegin`/`End`) are excluded (they
/// ARE the BEGIN, or the drain-time END — no recursion).
///
/// No-op unless: (a) the doc is NOT a boundary doc, AND (b) the node is in an
/// offline mode with an active OPEN session bound to the current shift.  Then,
/// keyed on `(fiscal_number, shift_id)` (NOT the sign-stamped
/// `offline_session_id`, which is NULL until sign — the crash-safe anchor):
///   - **BEGIN already issued** (`OFFLINE_LOCAL_ACK`/`SENT`/`KVT1`/`KVT2`/`ACK`)
///     → proceed (the seed already advanced; this doc chains off it).
///   - **BEGIN present but BELOW `OFFLINE_LOCAL_ACK`** (a crashed-mid-sign
///     PREPARED/SIGNED/… BEGIN) → fail-closed RETRYABLE 503
///     (`OFFLINE_SESSION_BEGIN_PENDING`): the offline lane bypasses the D5 gate,
///     so this guard stops ANY offline doc (incl. an offline Z — HOLE A) from
///     signing past a non-issued BEGIN predecessor (chain-fork + #192-wedge
///     prevention).  Boot-resume drives the BEGIN to OLA; the client retries.
///   - **BEGIN absent** → mint+sign+OLA it via [`mint_offline_session_begin`]
///     on the SAME FN gate the caller holds (sequential sub-drive), then
///     proceed.  It takes the lower lnd (allocated first) → drains first.
///
/// Runs BEFORE the doc's `stage_acquire`; INV-1 preserved (the BEGIN signs in
/// its own `run_staged` sign stage, outside every write tx).  The caller's FN
/// gate is held across this whole `run_staged` scope (no re-lock).
///
/// B10 — the DETERMINISTIC synthetic inbox `idempotency_key` of an offline
/// session's BEGIN: `b10-begin-<fn>-<offline_session_id hex>`.
///
/// One per OFFLINE SESSION, not per FN: the former per-FN key
/// (`b10-begin-<fn>`) made every later session of a register find the FIRST
/// session's BEGIN (ACK) and mint none, so its offline docs reached the DPS
/// without a session BEGIN (`-5 "offline id in online mode"`, 2026-12-09
/// rehearsal).  A BEGIN minted under the old key is never read as a later
/// session's BEGIN (different key → different `request_id`).
///
/// The FIRST attempt's key.  Its request id is `sha256(key)[..16]`, stamped at
/// mint: the crash-safe idempotency anchor shared by
/// [`session_begin_state_tx`] (every probe) and `mint_offline_session_begin`'s
/// inbox/doc insert — all keyed on the active OPEN session, so a crashed
/// PREPARED/SIGNED BEGIN of the CURRENT session is found (no double mint) while
/// a previous session's BEGIN is not.  A later attempt, made only when the last
/// one can no longer produce a BEGIN, appends its ordinal
/// (`internal_attempts`).
fn begin_idempotency_key(fiscal_number: &str, session_id: OfflineSessionId) -> String {
    format!(
        "b10-begin-{fiscal_number}-{}",
        hex_encode_lower(session_id.as_bytes())
    )
}

/// B10 — the state of the active offline session's BEGIN (`None` = it has none):
/// the attempt that stands or, with none, the last dead one's
/// ([`internal_attempts::last_attempt`]).
///
/// Keyed on the per-session [`begin_idempotency_key`].  Upgrade bridge, read-only: a
/// BEGIN minted before per-session ids carries the former per-register id
/// `sha256("b10-begin-<fn>")[..16]`; it is THIS session's BEGIN only when its
/// document is stamped with this session (`offline_session_id`, set at sign) —
/// a previous session's BEGIN under that id is not.  Shared by both BEGIN
/// probes (`ensure_offline_session_begin`, `enforce_offline_close_reserve`), and read by the
/// drain's crash-recovery finalize (`backlog_drain`: does a session without an END owe one).
pub(crate) async fn session_begin_state_tx(
    tx: &mut crate::db::tx::WriteTxConn<'_>,
    fiscal_number: &str,
    session_id: OfflineSessionId,
) -> sqlx::Result<Option<DocState>> {
    let first_key = begin_idempotency_key(fiscal_number, session_id);
    match internal_attempts::last_attempt(tx, &first_key).await? {
        LastAttempt::Stands { state, .. }
        | LastAttempt::Free {
            last_state: Some(state),
            ..
        } => return Ok(Some(state)),
        LastAttempt::Free {
            last_state: None, ..
        } => {}
    }
    let legacy: [u8; 32] =
        <sha2::Sha256 as sha2::Digest>::digest(format!("b10-begin-{fiscal_number}").as_bytes())
            .into();
    let state: Option<DbDocState> = sqlx::query_scalar(
        "SELECT state FROM fiscal_documents \
         WHERE request_id = ? AND offline_session_id = ? LIMIT 1",
    )
    .bind(&legacy[..16])
    .bind(crate::db::types::DbOfflineSessionId(session_id))
    .fetch_optional(&mut **tx)
    .await?;
    if let Some(w) = state {
        return Ok(Some(w.0));
    }
    // The fail-closed backstop the dropped `ux_fd_active_offline_boundary`
    // (migration 043) gave against a BEGIN the id probes do not recognise: a
    // BEGIN of the CURRENT shift resting below OLA (a crash mid-mint / mid-sign)
    // still blocks — no doc may sign past a non-issued BEGIN.  An issued BEGIN of
    // the shift (an earlier session's) no longer does.
    let stuck: Option<DbDocState> = sqlx::query_scalar(
        "SELECT fd.state FROM fiscal_documents fd \
         JOIN node_state ns ON ns.fiscal_number = fd.fiscal_number \
         WHERE fd.fiscal_number = ? AND fd.doc_type = 'OFFLINE_SESSION_BEGIN' \
           AND fd.shift_id = ns.current_shift_id \
           AND fd.state IN ('PREPARED','SIGNED','ENCRYPTED','SENDING','ERROR_RETRYABLE') \
         LIMIT 1",
    )
    .bind(fiscal_number)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(stuck.map(|w| w.0))
}

/// Item 5b (operator decision 2026-12-13) — the fiscal number of ANOTHER register of this
/// gateway on which the cashier opening a shift OFFLINE already has an active shift, or
/// `None`.  Active: the register's `node_state.shift_state` is anything but `CREATED` /
/// `CLOSED` / `ERROR` (opening, opened, the pending-drain states, closing, manual
/// reconciliation — the tax service most likely still has it open), and its current shift
/// was opened by this cashier — or a DETACHED shift of that register (closed offline, not yet
/// delivered, not its current one) was.  A register the tax service no longer holds
/// (`DEREGISTERED`) keeps nobody busy: its shift will never be closed.
/// Only for a `SHIFT_OPEN` on an `OFFLINE` / `GOING_OFFLINE`
/// register with no active shift of its own (its own re-open keeps `SHIFT_ALREADY_OPEN`) —
/// or whose own shift is closing in the offline drain:
/// the detaching open, which another cashier may make (E50) but not one busy elsewhere.
/// Online the tax service decides (its `-2` "this key opens a shift on another device fn
/// <N>" is the refused-open path).  A plain read of the other registers' rows: no write
/// transaction, no cross-register lock — two simultaneous offline opens by one cashier on
/// two registers can both pass; the tax service stays the arbiter at the drain.
async fn cashier_shift_open_elsewhere(
    pool: &SqlitePool,
    row: &InboxRow,
    command: &CanonicalFiscalCommand,
) -> Result<Option<String>, FiscalError> {
    if command.doc_type != DocType::ShiftOpen {
        return Ok(None);
    }
    let Some(cashier) = command.signed_by_cashier_id.as_ref() else {
        return Ok(None);
    };
    let internal = |what: &str, e: &dyn std::fmt::Display| {
        tracing::error!(error = %e, "cashier_shift_open_elsewhere: {what} read failed");
        FiscalError::Internal {
            request_id: row.request_id,
            code: codes::ACQUIRE_INTERNAL,
        }
    };
    let ns = match node_state::get(pool, &row.fiscal_number).await {
        Ok(Some(ns)) => ns,
        // No node_state row: the op's own stages surface that breach precisely.
        Ok(None) => return Ok(None),
        Err(e) => return Err(internal("node_state", &e)),
    };
    let own_shift_lets_it_open = matches!(
        ns.shift_state,
        ShiftState::Created
            | ShiftState::Closed
            | ShiftState::Error
            | ShiftState::ClosingLocalPendingDrain
    );
    if !matches!(ns.mode, NodeMode::Offline | NodeMode::GoingOffline) || !own_shift_lets_it_open {
        return Ok(None);
    }
    // ordering-justified: `fiscal_number` is node_state's key — a total order.
    let current: Option<String> = sqlx::query_scalar(
        "SELECT ns.fiscal_number FROM node_state ns \
         JOIN shifts s ON s.shift_id = ns.current_shift_id \
         WHERE ns.fiscal_number != ? AND s.opened_by_cashier_id = ? \
           AND ns.shift_state NOT IN ('CREATED', 'CLOSED', 'ERROR') \
           AND ns.mode <> 'DEREGISTERED' \
         ORDER BY ns.fiscal_number LIMIT 1",
    )
    .bind(&row.fiscal_number)
    .bind(cashier.as_str())
    .fetch_optional(pool)
    .await
    .map_err(|e| internal("other registers' shifts", &e))?;
    if current.is_some() {
        return Ok(current);
    }
    // Design "a new shift during a long outage", slice 4 — and a DETACHED shift of this cashier on
    // another register: closed offline there (`CLOSING_LOCAL_PENDING_DRAIN`, or
    // `REQUIRES_MANUAL_RECONCILIATION` after a stop) and not that register's current shift. The
    // tax service still has it open until that register's drain delivers its Z, and the
    // registers drain independently: this open could reach it first and be refused there. The
    // register's OWN detached shift does not count (its documents drain in order before this
    // one; operator's decision 4 — another or the same cashier may open its next shift).
    // ordering-justified: the answer is the fiscal number alone; every row of one register gives
    // the same one, and `fiscal_number` orders the registers totally.
    sqlx::query_scalar(
        "SELECT s.fiscal_number FROM shifts s \
         WHERE s.fiscal_number != ? AND s.opened_by_cashier_id = ? \
           AND s.state IN ('CLOSING_LOCAL_PENDING_DRAIN', 'REQUIRES_MANUAL_RECONCILIATION') \
           AND s.shift_id IS NOT (SELECT n.current_shift_id FROM node_state n \
                                  WHERE n.fiscal_number = s.fiscal_number) \
           AND NOT EXISTS (SELECT 1 FROM node_state n \
                           WHERE n.fiscal_number = s.fiscal_number AND n.mode = 'DEREGISTERED') \
         ORDER BY s.fiscal_number LIMIT 1",
    )
    .bind(&row.fiscal_number)
    .bind(cashier.as_str())
    .fetch_optional(pool)
    .await
    .map_err(|e| internal("other registers' detached shifts", &e))
}

/// T2 (RULING 3.5) — is an offline document of `doc_type` held to the close reserve of the shift
/// it belongs to?
///
/// Every document minted while the register works offline takes an offline code at signing —
/// `stage_sign::resolve_offline_dps_code` draws one for any offline-origin document, whatever its
/// type (a sale, a return, service cash in / out, the cash advance to a card, …) — so every one
/// of them could spend the code the Z needs. Held: all of them, EXCEPT the documents that end
/// the shift or carry the session, which draw the reserve itself (`ZReport`, `ShiftClose`,
/// `OfflineSessionBegin`, `OfflineSessionEnd` — the lazy BEGIN's own sub-drive re-enters
/// `run_staged` as `OfflineSessionBegin`). `ShiftOpen` is held too (operator's decision 2 of
/// 2026-12-20, PRRO_GATE-eww): an offline open must leave the codes of the close of the shift it
/// opens — it is judged where its guard admits it, see [`enforce_offline_close_reserve`]. A doc
/// type added later is held by default — the safe side.
fn held_to_offline_close_reserve(doc_type: DocType) -> bool {
    !matches!(
        doc_type,
        DocType::ZReport
            | DocType::ShiftClose
            | DocType::OfflineSessionBegin
            | DocType::OfflineSessionEnd
    )
}

/// Is a document of `doc_type` over a shift in `shift_state` one the session's BEGIN may be minted
/// for? Every offline document but the boundary ones themselves — SHIFT_OPEN, SELL, RETURN,
/// Z_REPORT, SHIFT_CLOSE … — and only where its OWN shift guard would admit it
/// ([`stage_acquire::shift_guard_admits`]): a refused document mints nothing, a repeated
/// SHIFT_OPEN over an open shift included (bd `PRRO_GATE-12fx`).
///
/// The detaching open (a SHIFT_OPEN on `ClosingLocalPendingDrain`) is excluded though the guard
/// admits it: it finds its session's BEGIN issued already — the closing shift's Z, issued in that
/// OPEN session, follows it (stage_acquire Step 5′ refuses the open otherwise) — so nothing is
/// minted for it.
fn begin_may_be_minted_for(doc_type: DocType, shift_state: ShiftState) -> bool {
    !matches!(
        (doc_type, shift_state),
        (DocType::OfflineSessionBegin | DocType::OfflineSessionEnd, _)
            | (DocType::ShiftOpen, ShiftState::ClosingLocalPendingDrain)
    ) && stage_acquire::shift_guard_admits(doc_type, shift_state, Channel::Offline)
}

/// T2 (RULING 3.5) — the offline code CLOSE-RESERVE gate.
///
/// Refuses an ORDINARY offline op ([`held_to_offline_close_reserve`]: every document that takes
/// an offline code inside the shift — SELL / RETURN / SERVICE_IN / SERVICE_OUT /
/// CASH_ADVANCE_EPZ …) fail-closed PRE-MINT when granting its pool code would leave fewer free
/// codes than the shift needs to be CLOSED offline — and, by the same formula, an offline
/// SHIFT_OPEN that would leave the shift it opens fewer codes than its close needs (operator's
/// decision 2 of 2026-12-20, PRRO_GATE-eww; refused
/// [`FiscalError::OfflineCodesTooFewForShift`], which names the codes held and needed).  The
/// dynamic legal reserve:
///
/// ```text
///   reserve = (this session's BEGIN missing ? 1 : 0) + 1 (the offline Z)
///             + 1 (the BEGIN of a next session)
///   admit an ordinary offline document  ⟺  free_codes >= 1 + reserve
/// ```
///
/// The `1 +` is the op's OWN code.  The BEGIN term is complementary across the
/// admit-cost / close-cost sides (admitting the op mints the BEGIN, so it is
/// present thereafter and does not need reserving twice) — arch adjudication
/// 2026-07-10.  The last term (bd `PRRO_GATE-03el`): the codes are the shift's, not the
/// session's.  The link may return without a Z and drop again: the next outage is a new session,
/// whose BEGIN takes a code before the Z can (the END is issued online and takes none), so with
/// one code left the shift could not be closed offline.  A third outage without a refill is not
/// reserved for — there [`ensure_offline_session_begin`]'s own count refuses the Z by name.
/// Example pins: pool=3 + BEGIN-missing → need `1+3=4 > 3` → REFUSE; pool=4 → ADMIT, two codes
/// left; pool=2 + BEGIN-present → need `1+2=3 > 2` → REFUSE; pool=3 → ADMIT.
///
/// SCOPE (bypass = fall through to the normal flow, admit):
///   - doc-type: [`held_to_offline_close_reserve`].  Close-path ops
///     (`ZReport` / `ShiftClose` / `OfflineSessionBegin` / `OfflineSessionEnd`)
///     always draw the reserve → excluded.  The lazy-BEGIN sub-drive re-enters
///     `run_staged` with `doc_type == OfflineSessionBegin`, so it is excluded too.
///   - node mode: only `Offline` / `GoingOffline`.  Online ops are never gated
///     (INV-5 is an OFFLINE budget; the reserve protects the offline pool only).
///   - shift: where the document's own guard admits it ([`stage_acquire::shift_guard_admits`]) —
///     `Opened` / `OpenedLocalPendingDrain` for an ordinary document (the open shift still owes
///     an offline Z); for a `ShiftOpen` the shift it opens (`Closed`, or beside one closing in
///     the offline drain).  Other shift states → nothing to protect → bypass.
///   - an active OPEN offline session MUST exist (residual-hole #2): with no
///     session there is no offline shift to protect and no BEGIN to reserve for;
///     the op proceeds online-shaped (deferred at offline-ack) — bypass.
///
/// BEGIN-present predicate: `state ∈ {OfflineLocalAck, Sending, Sent, Kvt1, Kvt2, Ack}`
/// (the ISSUED set — the code is already consumed; `Sending`: a BEGIN held under an interrupted
/// drain, bd `PRRO_GATE-e69` step 3).  EVERYTHING else — `None`
/// AND terminal-FAILED (Aborted/Rejected/Cancelled/RMR, which
/// `ensure_offline_session_begin` RE-mints) — counts as MISSING, so its code is
/// reserved (residual-hole #1).  This mirrors that helper's admit set verbatim.
///
/// One `with_immediate` READ probe (INV-1: pure SQLite reads, no crypto/network)
/// computing the decision atomically under the caller's held FN write-lease
/// (INV-2: single-writer per fiscal_number — no other writer can interleave
/// between this probe and the mints that follow).  Read failure → fail-CLOSED
/// `Internal` (never fail-open — a read fault must not admit an op that could
/// strand the shift).
async fn enforce_offline_close_reserve(
    pool: &SqlitePool,
    row: &InboxRow,
    doc_type: DocType,
) -> Result<(), FiscalError> {
    // Doc-type filter: every document that takes an offline code, but those that close the shift
    // or carry the session.  Everything else bypasses.
    if !held_to_offline_close_reserve(doc_type) {
        return Ok(());
    }
    let request_id = row.request_id;
    let fiscal_number = row.fiscal_number.as_str();

    // Node-mode gate (pool read; no write tx).  Online → not an offline op → no
    // reserve to protect.  Reuse the same offline-family predicate as the BEGIN
    // seam (inline.rs `ensure_offline_session_begin`).
    let ns = match node_state::get(pool, fiscal_number).await {
        Ok(Some(ns)) => ns,
        // No node_state row is a structural breach the op's own stages surface
        // with precise diagnostics; do not pre-empt them here.
        Ok(None) => return Ok(()),
        Err(e) => {
            tracing::error!(error=%e, "enforce_offline_close_reserve: node_state read failed");
            return Err(FiscalError::Internal {
                request_id,
                code: codes::ACQUIRE_INTERNAL,
            });
        }
    };
    if !matches!(ns.mode, NodeMode::Offline | NodeMode::GoingOffline) {
        return Ok(());
    }
    // Shift gate: only a shift that still owes an offline Z has a close-reserve. For every held
    // document that is the guard's own question: an ordinary one is admitted over the open shift,
    // which owes it; a SHIFT_OPEN where it may open one, which will. Anywhere else the document is
    // refused by its guard, and the reserve does not pre-empt that answer.
    if !stage_acquire::shift_guard_admits(doc_type, ns.shift_state, Channel::Offline) {
        return Ok(());
    }

    let probe = close_reserve(pool, fiscal_number)
        .await
        .map_err(|_| FiscalError::Internal {
            request_id,
            code: codes::ACQUIRE_INTERNAL,
        })?;
    let Some(reserve) = probe else {
        // No active OPEN session → nothing to protect → bypass.
        return Ok(());
    };
    // Boundary hand-off: when the pool is EMPTY and the BEGIN is not yet minted,
    // the session cannot even be OPENED — that is the more-specific domain of the
    // lazy-BEGIN pre-mint guard (`ensure_offline_session_begin` → 503
    // `OFFLINE_SESSION_BEGIN_PENDING`), which also refuses row-less/retryable.
    // Defer to it so the empty-pool diagnosis stays "can't open" rather than
    // "close-reserve held" (both are retryable 503; the specific code aids the
    // operator).  The reserve gate owns every OTHER starve case, INCLUDING
    // `free == 0` with a BEGIN already present (a subsequent sell on a drained
    // pool — the shift still owes a Z, so refusing here is exactly the invariant).
    if reserve.free_codes == 0 && !reserve.begin_present {
        return Ok(());
    }
    if reserve.short() {
        // The same reserve; a SHIFT_OPEN's refusal names the codes held and needed.
        if doc_type == DocType::ShiftOpen {
            return Err(FiscalError::OfflineCodesTooFewForShift {
                request_id,
                free_codes: reserve.free_codes,
                codes_needed: reserve.need(),
            });
        }
        return Err(FiscalError::OfflineRefused {
            request_id,
            code: codes::OFFLINE_CODE_RESERVE_HELD,
        });
    }
    Ok(())
}

/// What the close reserve is judged by, for the register's active offline session.
struct CloseReserve {
    free_codes: i64,
    /// The session's BEGIN is issued: its code is spent already.
    begin_present: bool,
}

impl CloseReserve {
    /// The codes one more document of a shift that owes an offline Z needs: its own, the Z's,
    /// the BEGIN's while it is missing, and the BEGIN of a next session (bd `PRRO_GATE-03el`).
    fn need(&self) -> i64 {
        // (BEGIN missing?1:0) + Z(1, the shift owes a Z here) + the BEGIN of a next session(1)
        let reserve = i64::from(!self.begin_present) + 1 + 1;
        1 + reserve // this op's own code + the close-reserve
    }

    /// The codes a document of `doc_type` needs: [`Self::need`] of one held to the reserve; of one
    /// that draws it (a Z, a shift close) its own and the BEGIN's while it is missing — what the
    /// session's BEGIN is minted by ([`ensure_offline_session_begin`]).
    fn need_of(&self, doc_type: DocType) -> i64 {
        if held_to_offline_close_reserve(doc_type) {
            self.need()
        } else {
            1 + i64::from(!self.begin_present)
        }
    }

    fn short(&self) -> bool {
        self.free_codes < self.need()
    }
}

/// Would the next offline sale (or shift open) of `fiscal_number` be refused for want of codes
/// ([`enforce_offline_close_reserve`], or the BEGIN's own check of an empty pool)? For the hold
/// of an ordered offline, which ends there (`offline_sync::offline_hold`). `false` without an
/// active offline session.
pub(crate) async fn next_offline_sale_lacks_codes(
    pool: &SqlitePool,
    fiscal_number: &str,
) -> anyhow::Result<bool> {
    Ok(close_reserve(pool, fiscal_number)
        .await?
        .is_some_and(|reserve| reserve.short()))
}

/// The free offline codes the next offline sale of `fiscal_number` needs ([`CloseReserve::need`]):
/// in its live offline session, or — with none — as the first document of a new one, whose BEGIN is
/// still to be issued. For a register about to sell offline over a resting online document
/// (`offline_sync::drain_interrupt::sell_over_online_hold`): it does not go where its first sale
/// would be refused.
pub(crate) async fn codes_the_next_offline_sale_needs(
    pool: &SqlitePool,
    fiscal_number: &str,
) -> anyhow::Result<i64> {
    codes_the_next_offline_document_needs(pool, fiscal_number, DocType::Sell).await
}

/// [`codes_the_next_offline_sale_needs`] for a document of `doc_type` ([`CloseReserve::need_of`]):
/// a register cut off with codes for its Z alone may still close its shift. For the automatic entry
/// (`offline_sync::auto_entry::enter`, bd `PRRO_GATE-66oy`), which judges by the document that asks.
pub(crate) async fn codes_the_next_offline_document_needs(
    pool: &SqlitePool,
    fiscal_number: &str,
    doc_type: DocType,
) -> anyhow::Result<i64> {
    Ok(close_reserve(pool, fiscal_number)
        .await?
        .unwrap_or(CloseReserve {
            free_codes: 0,
            begin_present: false,
        })
        .need_of(doc_type))
}

/// The register's close reserve, read atomically; `None` — no active OPEN offline session.
async fn close_reserve(
    pool: &SqlitePool,
    fiscal_number: &str,
) -> anyhow::Result<Option<CloseReserve>> {
    let fn_owned = fiscal_number.to_string();
    // One atomic read snapshot: (has active OPEN session, free code count, BEGIN
    // state).  `None` for the whole tuple ⇒ no active OPEN session ⇒ bypass.
    let probe: Option<(i64, Option<DocState>)> = crate::db::tx::with_immediate(pool, move |tx| {
        Box::pin(async move {
            // Residual-hole #2: gate only when an active OPEN session exists (the
            // same early-return the BEGIN seam's probe uses).  The BEGIN probed
            // below is THAT session's (per-session identity).
            let Some(session_id) =
                offline_sessions::current_active_session_id_tx(tx, &fn_owned).await?
            else {
                return Ok::<Option<(i64, Option<DocState>)>, anyhow::Error>(None);
            };
            let free = offline_sessions::usable_codes(&mut **tx, &fn_owned).await?;
            let begin_state = session_begin_state_tx(tx, &fn_owned, session_id).await?;
            Ok(Some((free, begin_state)))
        })
    })
    .await?;
    let Some((free_codes, begin_state)) = probe else {
        return Ok(None);
    };

    // BEGIN "present" iff it rests in the ISSUED set (code already consumed) — `SENDING`
    // included: the drain moves an issued BEGIN `OFFLINE_LOCAL_ACK → SENDING`, and a BEGIN held
    // there under an interrupted drain (bd `PRRO_GATE-e69` step 3, review round R4) must not be
    // reserved a second time. None + terminal-FAILED both count as MISSING (residual-hole #1):
    // the BEGIN seam re-mints those, so their code must be reserved.
    let begin_present = matches!(
        begin_state,
        Some(
            DocState::OfflineLocalAck
                | DocState::Sending
                | DocState::Sent
                | DocState::Kvt1
                | DocState::Kvt2
                | DocState::Ack
        )
    );
    Ok(Some(CloseReserve {
        free_codes,
        begin_present,
    }))
}

/// Is a document of `doc_type` refused once a time limit is passed — the shift's 24 h, the
/// offline session's 36 h, the month's 168 h offline (operator's decision 2026-12-20)?
///
/// The rule: past a limit the register does only what removes the cause of the block. The
/// requirements for registers (Cabinet resolution No. 199, point 7) block every mode of work
/// once the maximum length of a shift is exceeded, except those that remove the cause; the
/// offline limits are held to the same. So every document is refused EXCEPT those that end the
/// shift (`ZReport`, `ShiftClose`) or carry the offline session the close is issued in
/// (`OfflineSessionBegin`, `OfflineSessionEnd` — the offline Z's lazy BEGIN re-enters
/// `run_staged` as `OfflineSessionBegin`; the END is minted and signed by the drain itself and
/// does not pass this gate today, it is exempt so that no later path can stop it).
/// Refused, then: a sale, a return, service cash in / out, the cash advance to a card, a shift
/// open — and a doc type added later, by default (the safe side).
///
/// A `ShiftOpen` is judged by the two OFFLINE limits only (operator's decision 2026-12-27: past
/// 36 h / 168 h the shift it opens could sell nothing), never by the 24 h one
/// ([`judged_by_the_shift_clock`]).
///
/// Past an OFFLINE limit (36 h / 168 h) the offline Z still passes here, deliberately: a shift
/// that cannot be closed is worse for the client than a Z issued late. Whether the tax service
/// accepts such a Z is for a live experiment on the test server to show.
///
/// The X report never reaches this gate: the ingress answers it read-only, before the inbox
/// (`handler::handle_x_report`). So it is served past every limit, as decided — it registers
/// nothing, and the cashier needs it to count the drawer before the Z.
///
/// Not merged with [`held_to_offline_close_reserve`], on purpose: that one says which documents
/// may not spend the offline codes the close needs, this one which documents a passed time limit
/// stops: two different questions.
fn refused_past_a_time_limit(doc_type: DocType) -> bool {
    !matches!(
        doc_type,
        DocType::ZReport
            | DocType::ShiftClose
            | DocType::OfflineSessionBegin
            | DocType::OfflineSessionEnd
    )
}

/// Is a document of this type judged by the 24 h shift clock? Not a `ShiftOpen`: that clock is
/// the PREVIOUS shift's (`node_state.current_shift_id` stays on it until the next shift opens), so
/// it would keep the next shift from opening once the last one was opened 24 h ago (operator's
/// decision 2026-12-20).
fn judged_by_the_shift_clock(doc_type: DocType) -> bool {
    doc_type != DocType::ShiftOpen
}

/// T3 (RULING 3.2/3.3) — the document-derived TIME-budget enforcement gate.
///
/// Refuses a NEW op ([`refused_past_a_time_limit`]: every document but those that close the
/// shift or carry the offline session) fail-closed PRE-MINT (row-less 503
/// `FiscalError::OfflineRefused`, the same lane as the T2 close-reserve) when a
/// budget is over its legal limit AND that budget's enforcement toggle is ON:
///   - 24h shift duration (`now − SHIFT_OPEN.business_ts`) — the widest wedge; not of a shift
///     open ([`judged_by_the_shift_clock`]);
///   - 36h continuous offline session (`now − offline_sessions.opened_at`);
///   - 168h cumulative offline / calendar month (recomputed from sessions).
///
/// The legal CLOSE path is NEVER blocked (RULING 3.2): close-path ops
/// (`ZReport` / `ShiftClose` / `OfflineSessionBegin` / `OfflineSessionEnd`)
/// bypass by doc-type — a shift over 24h must still be closable, and the offline
/// budgets must not trap the offline Z / session END / drain. Tracking is ALWAYS
/// on (RULING 3.2); only refusal is toggled per budget via `gate.toggles`
/// (RULING 3.3). The auto-Z ticker acts on the 24h boundary UNCONDITIONALLY
/// (RULING 3.4) — separate from this gate.
///
/// Reads only (pure SQLite SELECTs via [`time_budget::compute_budgets_for_fn`];
/// INV-1 safe) under the caller's held FN write-lease (INV-2). A read fault →
/// fail-CLOSED `Internal` (never fail-open — RULING 3.6). Placed BEFORE the lazy
/// BEGIN mint + `stage_acquire`, so a refused op mints no row/lnd/code.
async fn enforce_time_budgets(
    pool: &SqlitePool,
    gate: TimeBudgetGate<'_>,
    row: &InboxRow,
    doc_type: DocType,
) -> Result<(), FiscalError> {
    // Doc-type filter: past a limit only the close passes (operator's decision 2026-12-20,
    // `refused_past_a_time_limit`). Close-path + boundary ops (Z / SHIFT_CLOSE / BEGIN / END)
    // always pass — the legal close is never blocked (RULING 3.2). Everything else — a sale, a
    // return, service cash, the cash advance to a card, a shift open — is judged below.
    if !refused_past_a_time_limit(doc_type) {
        return Ok(());
    }
    let request_id = row.request_id;
    let fiscal_number = row.fiscal_number.as_str();

    // A mode read fault → fail-CLOSED.
    let ns = match node_state::get(pool, fiscal_number).await {
        Ok(ns) => ns,
        Err(e) => {
            tracing::error!(error=%e, "enforce_time_budgets: node_state read failed");
            return Err(FiscalError::Internal {
                request_id,
                code: codes::ACQUIRE_INTERNAL,
            });
        }
    };
    // bd `PRRO_GATE-s3yt` — a limit speaks only where nothing else refuses: over a shift the
    // document's own guard refuses it in (a CLOSED one stays `current_shift_id`, its 24 h clock
    // still running), or in a mode that issues nothing, `stage_acquire` gives its own answer and
    // mints nothing, whatever the clock says.
    if ns
        .as_ref()
        .is_some_and(|ns| stage_acquire::register_refuses(doc_type, ns.mode, ns.shift_state))
    {
        return Ok(());
    }

    let budgets = match time_budget::compute_budgets_for_fn(pool, gate.clock, fiscal_number).await {
        Ok(b) => b,
        Err(e) => {
            // Fail-CLOSED: a read fault must not admit an op that could push a
            // budget past its legal wall (RULING 3.6 — never fail-open).
            tracing::error!(error=%e, "enforce_time_budgets: budget read failed");
            return Err(FiscalError::Internal {
                request_id,
                code: codes::ACQUIRE_INTERNAL,
            });
        }
    };

    // The 36 h and 168 h limits are on OFFLINE work (Law 265/95 art. 5; Order 317 V.1: "ПРРО не
    // може працювати в режимі офлайн після спливу ... строків"): an op on a register that is
    // ONLINE is issued online and is never refused for them — only the 24 h shift limit applies.
    // OFFLINE / GOING_OFFLINE issue offline and are judged; the other modes never get here.
    let online = ns.is_some_and(|ns| ns.mode == NodeMode::Online);
    let budgets = if online {
        time_budget::Budgets {
            session_seconds: None,
            month_seconds: None,
            ..budgets
        }
    } else {
        budgets
    };
    let budgets = if judged_by_the_shift_clock(doc_type) {
        budgets
    } else {
        time_budget::Budgets {
            shift_seconds: None,
            ..budgets
        }
    };
    if let Some(refusal) = budgets.admission_refusal(gate.toggles) {
        // Map to the canonical `codes::` registry constant (the round-trip fence
        // in inline_map + the handler's 503 status map key off these literals).
        // `BudgetRefusal::code()` returns the SAME string (SSOT-checked below).
        let code = match refusal {
            time_budget::BudgetRefusal::Shift24h => codes::SHIFT_DURATION_LIMIT_EXCEEDED,
            time_budget::BudgetRefusal::Session36h => codes::OFFLINE_SESSION_LIMIT_EXCEEDED,
            time_budget::BudgetRefusal::Month168h => codes::OFFLINE_MONTH_LIMIT_EXCEEDED,
        };
        debug_assert_eq!(
            code,
            refusal.code(),
            "code registry ↔ BudgetRefusal::code drift"
        );
        return Err(FiscalError::OfflineRefused { request_id, code });
    }
    // Admitted. A limit config lifts (the emergency regime, owner's ruling 2026-12-16) that this
    // op is past gets its audit row — once per crossing, derived from the audit log itself. A
    // write fault → fail-CLOSED like the read above.
    if let Err(e) = crate::services::offline_regime::record_crossings(
        pool,
        gate.clock.now_utc(),
        fiscal_number,
        gate.lifted,
        &budgets,
    )
    .await
    {
        tracing::error!(error=%e, "enforce_time_budgets: crossing audit failed");
        return Err(FiscalError::Internal {
            request_id,
            code: codes::ACQUIRE_INTERNAL,
        });
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)] // T3 threaded the budget gate (deps kept explicit)
async fn ensure_offline_session_begin(
    pool: &SqlitePool,
    pool_secure: &SqlitePool,
    dps: &dyn DpsChannel,
    sign_ctx: &SigningContext,
    fn_sign: &CheckSignBlob,
    row: &InboxRow,
    command: &CanonicalFiscalCommand,
    budget_gate: TimeBudgetGate<'_>,
) -> Result<(), FiscalError> {
    // (a) The boundary docs themselves never recurse here (the BEGIN's own
    // `run_staged`, and the drain-time END, are excluded, before any read).
    if matches!(
        command.doc_type,
        DocType::OfflineSessionBegin | DocType::OfflineSessionEnd
    ) {
        return Ok(());
    }
    let request_id = row.request_id;
    let fiscal_number = row.fiscal_number.as_str();

    // (b) Offline-mode + active-shift gate.  A pool read (no write tx); if the
    // node is online, or no shift is bound, there is no offline session to
    // bracket — proceed to the normal (online) path.
    let ns = match node_state::get(pool, fiscal_number).await {
        Ok(Some(ns)) => ns,
        // No node_state row is a structural breach the SELL's own stages surface
        // with precise diagnostics; do not pre-empt them here.
        Ok(None) => return Ok(()),
        Err(e) => {
            tracing::error!(error=%e, "ensure_offline_session_begin: node_state read failed");
            return Err(FiscalError::Internal {
                request_id,
                code: codes::ACQUIRE_INTERNAL,
            });
        }
    };
    if !matches!(ns.mode, NodeMode::Offline | NodeMode::GoingOffline) {
        return Ok(());
    }

    // Shift-admissibility gate: only bracket a doc that its OWN shift guard would
    // ADMIT — otherwise the doc is refused at acquire and no BEGIN is minted for it.
    if !begin_may_be_minted_for(command.doc_type, ns.shift_state) {
        return Ok(());
    }

    // Existence + state probe keyed on the BEGIN's DETERMINISTIC `request_id`
    // for the ACTIVE OPEN SESSION (the attempts of `begin_idempotency_key(fn, session)`,
    // whose ids `mint_offline_session_begin` stamps; a previous session's BEGIN has another
    // id and is never taken for this session's).  This is the ONLY crash-safe
    // anchor that works for EVERY first-doc type (Finding B):
    //   - `shift_id` fails when the first offline doc is a SHIFT_OPEN (the shift
    //     does not exist yet — the SHIFT_OPEN creates it), so a shift-keyed probe
    //     would miss and the SHIFT_OPEN would mint at lnd=1 with no BEGIN.
    //   - `offline_session_id` fails for a crashed PREPARED BEGIN (the column is
    //     NULL until sign) → a session-keyed probe would double-mint.
    // The synthetic `request_id` is stamped at MINT (stage_acquire INSERT) and is
    // present on a PREPARED / SIGNED / OLA / ACK BEGIN alike → no miss, no
    // double-mint.  Still gated on an active OPEN session (nothing to bracket
    // otherwise).  INV-1 static-scan: INLINE closure, captures hoisted.
    let fn_owned = fiscal_number.to_string();
    // Returns `Some((session_id, begin_state, free_codes, fenced, begin_held_offline))` when an
    // active OPEN session exists, else `None`.  `free_codes` is the pre-mint fail-closed guard
    // (bd `PRRO_GATE-03el`): a BEGIN is minted only when the pool holds its code AND the code of
    // the document that triggers it — else the last code would go to a BEGIN alone, the document
    // refused behind it, and a session holding nothing but its BEGIN left in delivery.
    // `fenced` — the register's S7-2 fence is up (an in-flight delivery reservation): the
    // BEGIN's sign would be refused its code by that very fence (`stage_sign`) and the BEGIN
    // would rest ABORTED — one of the few attempts its session has
    // (`internal_attempts::MAX_ATTEMPTS`). Same pre-mint refusal, nothing minted (S3-F2).
    // bd `PRRO_GATE-e69` step 3: the fence's one exemption (`drain_interrupt`) — a drain hold
    // resting under an interrupted drain. When that hold is this session's BEGIN itself (its
    // first send lost), the BEGIN rests `SENDING` though it was issued (offline, at its
    // OFFLINE_LOCAL_ACK, the seed advanced): `begin_held_offline`, the documents after it chain
    // as always.
    type BeginProbe = Option<(OfflineSessionId, Option<DocState>, i64, bool, bool)>;
    let probe = crate::db::tx::with_immediate(pool, move |tx| {
        Box::pin(async move {
            // Require an active OPEN session (the doc would defer at offline-ack
            // otherwise; do not mint a BEGIN with no session).
            let Some(session_id) =
                offline_sessions::current_active_session_id_tx(tx, &fn_owned).await?
            else {
                return Ok::<BeginProbe, anyhow::Error>(None);
            };
            let st = session_begin_state_tx(tx, &fn_owned, session_id).await?;
            let free_codes = offline_sessions::usable_codes(&mut **tx, &fn_owned).await?;
            let fenced =
                crate::services::offline_sync::drain_interrupt::offline_issuance_fenced_tx(
                    tx, &fn_owned,
                )
                .await?;
            let begin_held_offline =
                match crate::services::offline_sync::drain_interrupt::hold_rests_offline(
                    tx, &fn_owned,
                )
                .await?
                {
                    Some((_, held_document)) => sqlx::query_scalar::<_, bool>(
                        "SELECT doc_type = 'OFFLINE_SESSION_BEGIN' AND offline_session_id = ? \
                     FROM fiscal_documents WHERE document_id = ?",
                    )
                    .bind(crate::db::types::DbOfflineSessionId(session_id))
                    .bind(held_document)
                    .fetch_optional(&mut **tx)
                    .await?
                    .unwrap_or(false),
                    None => false,
                };
            Ok(Some((
                session_id,
                st,
                free_codes,
                fenced,
                begin_held_offline,
            )))
        })
    })
    .await
    .map_err(|_| FiscalError::Internal {
        request_id,
        code: codes::ACQUIRE_INTERNAL,
    })?;

    let Some((session_id, begin_state, free_codes, fenced, begin_held_offline)) = probe else {
        // No active OPEN session → nothing to bracket yet.  The doc proceeds;
        // offline-ack defers it (NoActiveSession) per the established asymmetry.
        return Ok(());
    };
    // The BEGIN's code + the triggering document's: every document that reaches here takes one at
    // signing (`stage_sign::resolve_offline_dps_code`, whatever its type).  For the documents the
    // close reserve does not hold — the Z and the shift close — this is the only count there is
    // (bd `PRRO_GATE-03el`).
    let codes_needed: i64 = 1 + 1;
    let codes_too_few = free_codes < codes_needed;

    match begin_state {
        // Issued (or drained): the seed already advanced — proceed.
        Some(
            DocState::OfflineLocalAck
            | DocState::Sent
            | DocState::Kvt1
            | DocState::Kvt2
            | DocState::Ack,
        ) => Ok(()),
        // Terminal-FAILED (a prior BEGIN attempt aborted / was rejected /
        // escalated): a new attempt, unless the document may still be the real one
        // (`internal_attempts::claim` judges it by the ledger and refuses).
        Some(
            DocState::Aborted
            | DocState::Rejected
            | DocState::Cancelled
            | DocState::RequiresManualReconciliation,
        )
        | None
            if fenced || codes_too_few =>
        {
            // Pre-mint fail-closed: too few codes for the BEGIN and the document
            // behind it refuse the session's first doc RETRYABLE (503), nothing
            // minted and no code taken — the operator seeds codes (seed-codes /
            // T=112) or the link returns, and the same request is carried out.
            // The refusal of a document that closes the shift names the numbers.
            if !fenced && matches!(command.doc_type, DocType::ZReport | DocType::ShiftClose) {
                return Err(FiscalError::OfflineCodesTooFewToClose {
                    request_id,
                    free_codes,
                    codes_needed,
                });
            }
            Err(FiscalError::OfflineRefused {
                request_id,
                code: codes::OFFLINE_SESSION_BEGIN_PENDING,
            })
        }
        Some(
            DocState::Aborted
            | DocState::Rejected
            | DocState::Cancelled
            | DocState::RequiresManualReconciliation,
        )
        | None => {
            // The BEGIN is the shift opener's, whoever's document opens the session (E11).
            let begin_ctx = match begin_signer(
                pool,
                budget_gate.register_keys,
                fiscal_number,
                sign_ctx,
            )
            .await
            {
                Ok(Some(ctx)) => ctx,
                Ok(None) => {
                    // A BEGIN by anybody else would be refused at the drain → refuse the
                    // document now, pre-acquire: nothing minted, no code taken, the inbox
                    // row REJECTED with one audit row. (Under the per-register lease the
                    // row is NEW here; were it not, the refusal still stands.)
                    let fe = FiscalError::ShiftGuardRefused {
                        request_id,
                        code: codes::SHIFT_OPENER_KEY_UNAVAILABLE,
                    };
                    terminalise_inbox_pre_acquire(
                        pool,
                        row,
                        "OFFLINE_BEGIN_REFUSED_OPENER_KEY_UNAVAILABLE",
                        code_of(&fe),
                    )
                    .await?;
                    return Err(fe);
                }
                Err(e) => {
                    tracing::error!(error=%e, "ensure_offline_session_begin: the shift opener could not be read");
                    return Err(FiscalError::Internal {
                        request_id,
                        code: codes::ACQUIRE_INTERNAL,
                    });
                }
            };
            mint_offline_session_begin(
                pool,
                pool_secure,
                dps,
                begin_ctx,
                fn_sign,
                fiscal_number,
                session_id,
                row.driver_id.as_deref(),
                request_id,
                budget_gate,
            )
            .await
        }
        // bd `PRRO_GATE-e69` step 3 — the BEGIN is the drain hold resting under an
        // interrupted drain: issued (offline), its delivery held — proceed.
        Some(DocState::Sending) if begin_held_offline => Ok(()),
        // Crashed mid-sign, below OLA (PREPARED/SIGNED/ENCRYPTED/SENDING/
        // ERROR_RETRYABLE) → fail-closed RETRYABLE (Decision 5 / HOLE A): no doc
        // of any type may sign past a non-issued BEGIN.  Boot-resume drives it.
        Some(_) => Err(FiscalError::OfflineRefused {
            request_id,
            code: codes::OFFLINE_SESSION_BEGIN_PENDING,
        }),
    }
}

/// The BEGIN's `business_ts`: the OPEN session's `opened_at`, or — with no such row, never the
/// case in practice — `clock`'s now (the write path's gate clock, the clock the session's own
/// times are stamped from and the limits are judged by).
fn begin_business_ts(
    opened_at: Option<String>,
    clock: &dyn crate::services::time_budget::Clock,
) -> String {
    opened_at.unwrap_or_else(|| clock.now_utc().to_rfc3339())
}

/// B10 — mint+sign+offline-ack a DocType=9 (OFFLINE_SESSION_BEGIN) via a
/// synthetic inbox row + the shared `run_staged` pipeline (Mechanism A —
/// reuses the proven offline mint path: lnd alloc, code acquire, `<MAC ID>`
/// stamp, `offline_session_id` stamp, chain-seed advance, crash recovery).
///
/// The command is built DIRECTLY (bypassing ingress `build_canonical`, which
/// rejects the gateway-internal boundary op-types by design).  Idempotent: the
/// synthetic inbox `idempotency_key` is deterministic per offline session
/// (`b10-begin-<fn>-<session hex>`, [`begin_idempotency_key`]), so a BEGIN that
/// stands is met rather than minted twice; a new attempt is made only when the
/// last one can no longer produce a BEGIN ([`internal_attempts::claim`]).
/// Runs on the caller's FN gate (sequential sub-drive; no re-lock).
#[allow(clippy::too_many_arguments)]
async fn mint_offline_session_begin(
    pool: &SqlitePool,
    pool_secure: &SqlitePool,
    dps: &dyn DpsChannel,
    sign_ctx: &SigningContext,
    fn_sign: &CheckSignBlob,
    fiscal_number: &str,
    session_id: OfflineSessionId,
    driver_id: Option<&str>,
    parent_request_id: [u8; 16],
    budget_gate: TimeBudgetGate<'_>,
) -> Result<(), FiscalError> {
    let internal_fail = |code: &'static str| FiscalError::Internal {
        request_id: parent_request_id,
        code,
    };

    // The BEGIN business_ts = the session's offline-entry time (`opened_at`) so
    // the DPS 168h budget counts from the real go-offline moment (docs-as-canon).
    // Fall back to now() only if the session row has no timestamp (never in
    // practice — insert_opening always stamps it) — the gate's clock's now, the
    // clock the session's own times and the limits read.
    let opened_at: Option<String> = sqlx::query_scalar(
        "SELECT opened_at FROM offline_sessions \
         WHERE fiscal_number = ? AND state = 'OPEN' LIMIT 1",
    )
    .bind(fiscal_number)
    .fetch_optional(pool)
    .await
    .map_err(|_| internal_fail(codes::ACQUIRE_INTERNAL))?;
    let business_ts = begin_business_ts(opened_at, budget_gate.clock);

    let payload_json = "{}".to_string();
    let payload_sha256_canonical: [u8; 32] =
        <sha2::Sha256 as sha2::Digest>::digest(payload_json.as_bytes()).into();

    // Deterministic synthetic inbox row (idempotent per offline session) — the
    // SAME attempts the existence probe reads (`session_begin_state_tx`).
    let first_key = begin_idempotency_key(fiscal_number, session_id);
    let entry = ingress_inbox::NewInboxEntry {
        // The key and the id are the attempt's (`internal_attempts::claim`).
        request_id: [0; 16],
        fiscal_number: fiscal_number.to_string(),
        protocol: crate::db::models::enums::Protocol::Internal,
        operation_type: DocType::OfflineSessionBegin.as_str().to_string(),
        idempotency_key: first_key.clone(),
        payload_json: payload_json.clone(),
        payload_sha256_canonical,
        correlation_id: None,
        signed_by_cashier_id: None,
        driver_id: driver_id.map(|s| s.to_string()),
        business_ts: Some(business_ts.clone()),
        total_sum_kop: None,
    };

    let purpose = internal_attempts::Purpose {
        first_key,
        entity_type: "offline_session",
        entity_id: hex_encode_lower(session_id.as_bytes()),
        exhausted_event: "OFFLINE_BEGIN_ATTEMPTS_EXHAUSTED",
    };
    let synth_row: Box<InboxRow> = match internal_attempts::claim(pool, purpose, entry, None)
        .await
        .map_err(|_| internal_fail(codes::ACQUIRE_INTERNAL))?
    {
        Claim::New(r) => r,
        // The last attempt stands though it did not issue a BEGIN (it waits for a
        // person: manual reconciliation without a ruling), or the attempts are used
        // up.  Nothing re-drives a BEGIN by itself: fail-closed RETRYABLE, the next
        // document of the session asks again.
        Claim::Stands(_) | Claim::Refused(_) | Claim::Exhausted | Claim::Conflict => {
            return Err(FiscalError::OfflineRefused {
                request_id: parent_request_id,
                code: codes::OFFLINE_SESSION_BEGIN_PENDING,
            })
        }
    };

    // Build the boundary CanonicalFiscalCommand DIRECTLY (ingress build rejects
    // the internal op-type by design).
    let command = CanonicalFiscalCommand {
        doc_type: DocType::OfflineSessionBegin,
        business_ts,
        total_sum_kop: None,
        payload_json,
        payload_sha256_canonical,
        source_sha256: payload_sha256_canonical,
        signed_by_cashier_id: None,
        driver_id: driver_id
            .map(crate::db::models::ids::DriverId::new)
            .transpose()
            .map_err(|_| internal_fail(codes::ACQUIRE_INTERNAL))?,
    };

    // Drive the BEGIN through the SAME staged pipeline as any offline doc.  On
    // the offline path it lands `OFFLINE_LOCAL_ACK` (seed advanced).  Anything
    // else → fail-closed RETRYABLE so the SELL does not sign off a non-issued
    // BEGIN (INV-4 chain integrity, Decision 5).
    //
    // `Box::pin` breaks the async-fn recursion cycle `run_staged →
    // ensure_offline_session_begin → mint_offline_session_begin → run_staged`.
    // The recursion is depth-1 by construction: the sub-`run_staged` runs a
    // boundary doc (`doc_type = OfflineSessionBegin`), which
    // `ensure_offline_session_begin` excludes → no further nesting.
    let begin_run = Box::pin(run_staged(
        pool,
        pool_secure,
        dps,
        sign_ctx,
        fn_sign,
        &synth_row,
        command,
        budget_gate.for_the_gateways_own_request(),
        Vec::new(),
    ));
    match begin_run.await {
        Ok(outcome) if outcome.document_state == DocState::OfflineLocalAck => Ok(()),
        _ => Err(FiscalError::OfflineRefused {
            request_id: parent_request_id,
            code: codes::OFFLINE_SESSION_BEGIN_PENDING,
        }),
    }
}

/// Live `Z_REPORT` / `SHIFT_CLOSE` dispatch (PR-Z2 online-half).  Pre-acquire:
/// resolve the open shift → quiesce it (C10 gate, INV #8) → aggregate the
/// shift's receipts → build the Z canonical (D5 dual-hash) → feed the shared
/// staged pipeline `run_staged` (acquire edge 8 Opened→Closing, sign the Z
/// number, send edge 10 Closing→Closed, advance→Ack).  Gated by
/// `FULL_Z_SURFACE_READY` at the caller (production stays fail-closed until the
/// step-4 flip); tested directly (flag-independent).
async fn run_z_dispatch(
    pool: &SqlitePool,
    pool_secure: &SqlitePool,
    dps: &dyn DpsChannel,
    sign_ctx: &SigningContext,
    fn_sign: &CheckSignBlob,
    row: &InboxRow,
    budget_gate: TimeBudgetGate<'_>,
) -> Result<FiscalOutcome, FiscalError> {
    let request_id = row.request_id;
    let fiscal_number = row.fiscal_number.clone();

    // Resolve the FN's open shift (the one to quiesce / aggregate / close).  No
    // open shift → refuse (ShiftNotOpen 422); stage_acquire's Z@Closed guard
    // would reach the same verdict, but quiescence needs the shift_id up front.
    let ns = match node_state::get(pool, &fiscal_number).await {
        Ok(ns) => ns,
        Err(_e) => {
            let fe = FiscalError::Internal {
                request_id,
                code: codes::Z_DISPATCH_INTERNAL,
            };
            return match terminalise_inbox_pre_acquire(
                pool,
                row,
                "INLINE_Z_NODE_READ_ERROR",
                code_of(&fe),
            )
            .await?
            {
                PreAcquireTerminalise::Terminalised => Err(fe),
                PreAcquireTerminalise::NotNew => resolve_against_ledger(pool, request_id).await,
            };
        }
    };
    // The shift's state is looked at BEFORE the gate: a shift that is closed already (its last
    // receipts may still wait for the tax service's confirmation) has nothing to close, and the
    // gate's "wait, then the same request" (`Z_QUIESCENCE_PENDING`) would promise a Z that never
    // comes. The answers are the shift guard's own (`stage_acquire::check_shift_guard`). Only
    // where the register issues documents at all: a stop, a block or a suspicion is answered by
    // the stages as before (a suspicion that cannot be read too — `run_staged` fails closed on it).
    let closed_already = match &ns {
        Some(ns)
            if matches!(
                ns.shift_state,
                ShiftState::Closed | ShiftState::ClosingLocalPendingDrain
            ) && stage_acquire::works_as(ns.mode).is_some()
                && matches!(
                    registration_check::forbids_minting(pool, &fiscal_number, ns.mode).await,
                    Ok(false)
                ) =>
        {
            Some(ns.shift_state)
        }
        _ => None,
    };
    if closed_already == Some(ShiftState::ClosingLocalPendingDrain) {
        return refuse_pre_acquire(
            pool,
            row,
            "SHIFT_CLOSING_IN_FLIGHT_OP_REFUSED",
            codes::SHIFT_CLOSING_IN_FLIGHT,
        )
        .await;
    }
    let shift_id = match ns
        .and_then(|n| n.current_shift_id)
        .filter(|_| closed_already.is_none())
    {
        Some(s) => s,
        None => {
            let fe = FiscalError::ShiftNotOpen { request_id };
            return match terminalise_inbox_pre_acquire(
                pool,
                row,
                "INLINE_Z_NO_OPEN_SHIFT",
                code_of(&fe),
            )
            .await?
            {
                PreAcquireTerminalise::Terminalised => Err(fe),
                PreAcquireTerminalise::NotNew => resolve_against_ledger(pool, request_id).await,
            };
        }
    };

    // C10 quiescence gate (INV #8 — Z closes only via the C10 gate).  quiesce +
    // aggregate are benign PRE-guard: quiesce only inline-finalizes the leading
    // contiguous KVT2 run (short tx, no IO/crypto), aggregate is read-only — the
    // shift-state guard (Z@Opened) runs at stage_acquire below.  The gate's
    // exemptions (receipts that wait only for a confirmation; the held receipt the
    // register sells offline over) are `z_gate`'s; what it lets the Z through over
    // is recorded where the Z is minted.
    let over_unconfirmed = match z_gate(pool, budget_gate.clock, &fiscal_number, shift_id).await {
        Ok(ZGate::Passed { over_unconfirmed }) => over_unconfirmed,
        Ok(ZGate::Pending { blocking }) => {
            // The retryable Z-quiescence-pending is CARRIED on
            // `OfflineRefused{Z_QUIESCENCE_PENDING}` (503).  Nothing of this Z
            // exists yet, so a client's request leaves no row (`refused_key`):
            // once the receipts are settled the SAME key closes the shift, and so
            // does a new one.  The automatic Z's own request keeps its row
            // `REJECTED` (its attempts are counted, `internal_attempts`).
            let fe = FiscalError::OfflineRefused {
                request_id,
                code: codes::Z_QUIESCENCE_PENDING,
            };
            // Forensic (best-effort, S6 condition 2): which docs blocked the Z.
            let blockers: Vec<serde_json::Value> = blocking
                .iter()
                .map(|(id, st)| {
                    serde_json::json!({
                        "document_id": hex_encode_lower(id.as_bytes()),
                        "state": st.as_str(),
                    })
                })
                .collect();
            let payload = serde_json::json!({
                "blocking": blockers,
                "code": codes::Z_QUIESCENCE_PENDING,
            })
            .to_string();
            let _ = audit_log::append(
                pool,
                "ingress_inbox",
                &hex_encode_lower(&request_id),
                "INLINE_Z_QUIESCENCE_PENDING",
                Severity::Warning,
                None,
                Some(&payload),
            )
            .await;
            return match terminalise_inbox_pre_acquire_with(
                pool,
                row,
                "INLINE_Z_QUIESCENCE_PENDING",
                code_of(&fe),
                None,
                budget_gate.try_again_key,
            )
            .await?
            {
                PreAcquireTerminalise::Terminalised => Err(fe),
                PreAcquireTerminalise::NotNew => resolve_against_ledger(pool, request_id).await,
            };
        }
        Err(_e) => {
            let fe = FiscalError::Internal {
                request_id,
                code: codes::Z_DISPATCH_INTERNAL,
            };
            return match terminalise_inbox_pre_acquire(
                pool,
                row,
                "INLINE_Z_QUIESCENCE_ERROR",
                code_of(&fe),
            )
            .await?
            {
                PreAcquireTerminalise::Terminalised => Err(fe),
                PreAcquireTerminalise::NotNew => resolve_against_ledger(pool, request_id).await,
            };
        }
    };

    // Aggregate the quiesced shift's receipts into the signer-ready Z body. The one online receipt
    // held without an answer is counted by the Z that is let through over it (an offline one is in
    // the turnover already); no other `SENDING` is.
    let minted_over = over_unconfirmed
        .iter()
        .find(|r| r.kind == UnconfirmedKind::HeldOnline)
        .map(|r| r.document_id);
    let aggregated = match aggregate_z_payload_over(pool, &fiscal_number, shift_id, minted_over)
        .await
    {
        Ok(a) => a,
        // The cause is told, as the X report tells it for the same sums: one mapping. What it says
        // (which tax group) is kept in the audit row.
        Err(e) => {
            let fe = FiscalError::Internal {
                request_id,
                code: convert_error_code(&e),
            };
            let cause = serde_json::Map::from_iter([("cause".to_string(), e.to_string().into())]);
            return match terminalise_inbox_pre_acquire_with(
                pool,
                row,
                "INLINE_Z_AGGREGATE_ERROR",
                code_of(&fe),
                Some(cause),
                TryAgainKey::Recorded,
            )
            .await?
            {
                PreAcquireTerminalise::Terminalised => Err(fe),
                PreAcquireTerminalise::NotNew => resolve_against_ledger(pool, request_id).await,
            };
        }
    };

    // Build the Z canonical (D5 dual-hash: source = wire-intent hash, canonical
    // = the recomputed aggregated-body hash).
    let command = match build_z_canonical(row, &aggregated) {
        Ok(c) => c,
        Err(reject) => {
            let fe = map_build_reject(&reject, request_id);
            return match terminalise_inbox_pre_acquire(
                pool,
                row,
                "INLINE_Z_BUILD_REJECT",
                code_of(&fe),
            )
            .await?
            {
                PreAcquireTerminalise::Terminalised => Err(fe),
                PreAcquireTerminalise::NotNew => resolve_against_ledger(pool, request_id).await,
            };
        }
    };

    run_staged(
        pool,
        pool_secure,
        dps,
        sign_ctx,
        fn_sign,
        row,
        command,
        budget_gate,
        over_unconfirmed,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    // CS-1b′: store-side id wrappers for the sqlx boundary in test fixtures.
    use crate::db::types::{DbDocumentId, DbShiftId};
    use crate::transports::dps::dto::{CheckAck, CheckEnvelope, RroInfo, StatusSnapshot};
    use crate::transports::dps::error::DpsError;
    use async_trait::async_trait;
    use std::sync::Mutex;

    const FN_SIGN: &[u8] = &[0xAB, 0xCD];
    const SERVER_FISCAL_NO: &str = "DPS-FN-ONLINE-1";

    /// The gate (bd `PRRO_GATE-12fx`): over every document type and every shift state the session's
    /// BEGIN is admitted for exactly the documents the shift guard would admit offline — the
    /// guard's own answer ([`stage_acquire::shift_guard_admits`]) and the table written out here
    /// agree with it, so neither may move alone — but one: the detaching open, which the guard
    /// admits, finds its session's BEGIN issued. The boundary documents never bring a BEGIN.
    #[test]
    fn a_begin_is_minted_only_for_a_document_its_own_shift_guard_admits() {
        use DocType::*;
        use ShiftState::*;
        let states = [
            Created,
            Opening,
            OpenedLocalPendingDrain,
            Opened,
            ClosingLocalPendingDrain,
            Closing,
            Closed,
            RequiresManualReconciliation,
            Error,
        ];
        for doc_type in [
            ShiftOpen,
            ShiftClose,
            Sell,
            Return,
            ServiceIn,
            ServiceOut,
            CashWithdrawal,
            CashAdvanceEpz,
            XReport,
            ZReport,
            OfflineSessionBegin,
            OfflineSessionEnd,
        ] {
            for state in states {
                let admitted = begin_may_be_minted_for(doc_type, state);
                let expected = match doc_type {
                    OfflineSessionBegin | OfflineSessionEnd => false,
                    ShiftOpen => state == Closed,
                    _ => matches!(state, Opened | OpenedLocalPendingDrain),
                };
                assert_eq!(admitted, expected, "{doc_type:?} over {state:?}");
                if !matches!(doc_type, OfflineSessionBegin | OfflineSessionEnd) {
                    let detaching = (doc_type, state) == (ShiftOpen, ClosingLocalPendingDrain);
                    assert_eq!(
                        admitted || detaching,
                        stage_acquire::shift_guard_admits(doc_type, state, Channel::Offline),
                        "the guard and the BEGIN's admission: {doc_type:?} over {state:?}"
                    );
                }
            }
        }
    }

    /// Minimal `DpsChannel` stub: a single scripted `last_chk` reply (consumed
    /// once).  Other RPCs are unreachable for this seam.
    struct StubLastChk(Mutex<Option<Result<CheckAck, DpsError>>>);

    impl StubLastChk {
        fn new(reply: Result<CheckAck, DpsError>) -> Self {
            Self(Mutex::new(Some(reply)))
        }
    }

    #[async_trait]
    impl DpsChannel for StubLastChk {
        async fn send_chk(&self, _: CheckEnvelope) -> Result<CheckAck, DpsError> {
            unreachable!("online_confirm never sends");
        }
        async fn send_chk_observed(
            &self,
            envelope: CheckEnvelope,
        ) -> (
            Result<CheckAck, DpsError>,
            crate::transports::dps::raw_reply::RawSendObservation,
        ) {
            crate::transports::dps::dto::scripted_observation(self.send_chk(envelope).await)
        }
        async fn last_chk(&self, _: &CheckSignBlob) -> Result<CheckAck, DpsError> {
            self.0
                .lock()
                .unwrap()
                .take()
                .expect("StubLastChk: last_chk called more than once")
        }
        async fn ping(&self, _: CheckEnvelope) -> Result<CheckAck, DpsError> {
            unreachable!("stub: ping not exercised");
        }
        async fn status_rro(&self, _: &CheckSignBlob) -> Result<StatusSnapshot, DpsError> {
            unreachable!("stub: status_rro not exercised");
        }
        async fn info_rro(&self, _: &CheckSignBlob) -> Result<RroInfo, DpsError> {
            unreachable!("stub: info_rro not exercised");
        }
        async fn ask_offline_codes(
            &self,
            _: CheckEnvelope,
        ) -> Result<crate::transports::dps::dto::OfflineCodesResponse, DpsError> {
            unreachable!("stub: ask_offline_codes not exercised");
        }
    }

    fn ack(id: &str, data_sign: Vec<u8>) -> CheckAck {
        CheckAck {
            id: id.to_string(),
            id_sign: vec![],
            data_sign,
        }
    }

    fn fn_sign() -> CheckSignBlob {
        CheckSignBlob(FN_SIGN.to_vec())
    }

    /// A register whose one document was just sent (`SENT`, numbered [`SERVER_FISCAL_NO`]) and the
    /// question about it answered `reply`: the receipt, and the `INLINE_CONFIRM_*` rows.
    async fn confirmed(reply: Result<CheckAck, DpsError>) -> (Option<Vec<u8>>, Vec<String>) {
        let pool = sw4_pool().await;
        let shift = seed_opened_shift_and_node(&pool).await;
        seed_leased_inbox_with_signed_doc(&pool, [0x65; 16], "SELL", shift).await;
        sqlx::query("UPDATE fiscal_documents SET state = 'SENT', server_fiscal_no = ?")
            .bind(SERVER_FISCAL_NO)
            .execute(&pool)
            .await
            .unwrap();
        let id: DbDocumentId = sqlx::query_scalar("SELECT document_id FROM fiscal_documents")
            .fetch_one(&pool)
            .await
            .unwrap();
        let dps = StubLastChk::new(reply);
        let receipt =
            online_confirm_on_ledger(&pool, &dps, &fn_sign(), SW4_FN, id.0, SERVER_FISCAL_NO).await;
        let rows = sqlx::query_scalar(
            "SELECT event_type FROM audit_log WHERE event_type LIKE 'INLINE_CONFIRM_%'",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        (receipt, rows)
    }

    /// Match + non-empty data_sign → Acked carrying the exact evidence bytes
    /// (which the caller feeds into advance_to_ack as kvt1_raw_bytes).
    #[tokio::test]
    async fn acked_returns_data_sign_evidence() {
        let said = confirmed(Ok(ack(SERVER_FISCAL_NO, vec![0xDE; 64]))).await;
        assert_eq!(said, (Some(vec![0xDE; 64]), vec![]));
    }

    /// PRRO_GATE-91b part 1 — the BEGIN's `business_ts` without a session time is the gate
    /// clock's now, not the wall clock's (RED when the fallback reads `Utc::now()` again); with
    /// one it is the session's `opened_at`, verbatim.
    #[test]
    fn the_begins_time_without_a_session_time_is_the_gate_clocks() {
        let clock = crate::services::time_budget::FixedClock::from_rfc3339("2026-06-09T12:00:00Z");
        assert_eq!(begin_business_ts(None, &clock), "2026-06-09T12:00:00+00:00");
        assert_eq!(
            begin_business_ts(Some("2026-06-09T00:00:00Z".into()), &clock),
            "2026-06-09T00:00:00Z"
        );
    }

    /// Match but EMPTY data_sign → Hold (no KVT1 evidence → 202, NOT a fake ACK).
    #[tokio::test]
    async fn empty_data_sign_returns_hold() {
        let said = confirmed(Ok(ack(SERVER_FISCAL_NO, vec![]))).await;
        assert_eq!(said, (None, vec![]));
    }

    /// Transport error → Hold (transient → 202, NOT terminal 500).
    #[tokio::test]
    async fn transport_error_returns_hold() {
        let said = confirmed(Err(DpsError::Transport("conn reset".into()))).await;
        assert_eq!(said, (None, vec![]));
    }

    /// "No document of this register", in both shapes it comes in → no receipt, one Warning row; no
    /// drift (the name is from before the empty answer had its own row).
    #[tokio::test]
    async fn not_found_returns_drift() {
        for reply in [Ok(ack("", vec![])), Err(DpsError::NotFound)] {
            let (receipt, rows) = confirmed(reply).await;
            assert_eq!(receipt, None);
            assert_eq!(rows, vec!["INLINE_CONFIRM_EMPTY_ANSWER"]);
        }
    }

    /// Another number → no receipt. Its signed data cannot be opened, so nothing says it is not
    /// ours: no drift row (a check that opens and is not ours is in `tests/drain_answer_behind.rs`).
    #[tokio::test]
    async fn id_mismatch_returns_drift() {
        let said = confirmed(Ok(ack("DPS-FN-OTHER", vec![0x01]))).await;
        assert_eq!(said, (None, vec![]));
    }

    // ─── terminal_to_outcome (replay-resolve ledger projection) ─────────

    use crate::db::models::enums::DocType;

    const RID: [u8; 16] = [0x11; 16];

    fn term(state: DocState, server_fiscal_no: Option<&str>) -> TerminalOutcome {
        TerminalOutcome {
            document_id: hex_encode_lower(DocumentId::new().as_bytes()),
            state,
            doc_type: DocType::Sell,
            server_fiscal_no: server_fiscal_no.map(str::to_string),
            first_kvt1_at: None,
            total_sum_kop: Some(15000),
            business_ts: "2026-12-12T09:00:00+00:00".to_string(),
            issued_offline: false,
            offline_code: None,
            chain_superseded: false,
        }
    }

    /// bd PRRO_GATE-bum — the ledger-resolved outcome (Noop / replay / post-`Sent` arms)
    /// carries the offline identity of an offline-issued receipt, at `OFFLINE_LOCAL_ACK` and at
    /// `ACK` alike; an online one carries none.
    #[test]
    fn terminal_outcome_carries_the_offline_identity_of_an_offline_issued_receipt() {
        for (state, sfn) in [
            (DocState::OfflineLocalAck, None),
            (DocState::Ack, Some("DPS-FN-9")),
        ] {
            let o = TerminalOutcome {
                issued_offline: true,
                offline_code: Some("code-7".to_string()),
                ..term(state, sfn)
            };
            let r = terminal_to_outcome(o, RID).expect("accepted");
            assert_eq!(
                r.offline,
                Some(OfflineIssue {
                    fiscal_no: Some("code-7".to_string()),
                    issued_at: Some("2026-12-12T09:00:00+00:00".to_string()),
                }),
                "{state:?}"
            );
            assert_eq!(
                r.fiscal_id.as_deref(),
                sfn,
                "the seam's fiscal_id stays the DPS id"
            );
        }
        let online = terminal_to_outcome(term(DocState::Ack, Some("DPS-FN-9")), RID).unwrap();
        assert_eq!(online.offline, None);
    }

    /// Terminal-accepted Ack → success outcome carrying the DPS id (→ 200).
    #[test]
    fn terminal_ack_is_success_with_fiscal_id() {
        let r = terminal_to_outcome(term(DocState::Ack, Some("DPS-FN-9")), RID)
            .expect("Ack resolves to a success outcome");
        assert_eq!(r.document_state, DocState::Ack);
        assert_eq!(r.fiscal_id.as_deref(), Some("DPS-FN-9"));
    }

    /// OfflineLocalAck → success, no DPS id (→ 200).
    #[test]
    fn terminal_offline_local_ack_is_success_no_id() {
        let r = terminal_to_outcome(term(DocState::OfflineLocalAck, None), RID)
            .expect("offline-local-ack resolves to a success outcome");
        assert_eq!(r.document_state, DocState::OfflineLocalAck);
        assert_eq!(r.fiscal_id, None);
    }

    /// In-flight Sent → 202 IN_PROGRESS (a success-shape, not an Err).
    #[test]
    fn terminal_sent_is_in_flight_in_progress() {
        let r = terminal_to_outcome(term(DocState::Sent, Some("DPS-FN-9")), RID)
            .expect("Sent resolves to an in-flight outcome");
        assert_eq!(r.document_state, DocState::Sent);
    }

    /// Terminal-failed Rejected, and Cancelled → DpsRejected (422), a verdict that closes the
    /// request; Aborted → its own code (422).
    #[test]
    fn terminal_rejected_is_dps_rejected() {
        for state in [DocState::Rejected, DocState::Cancelled] {
            let e = terminal_to_outcome(term(state, None), RID).unwrap_err();
            assert!(matches!(e, FiscalError::DpsRejected { .. }), "{state:?}");
            assert!(is_terminal_ledger_verdict(&e), "{state:?}");
        }
        let e = terminal_to_outcome(term(DocState::Aborted, None), RID).unwrap_err();
        assert_eq!(code_of(&e), codes::DOC_ABORTED);
    }

    /// RequiresManualReconciliation by its standing: nobody ruled on it → an outcome carrying the
    /// document and its number (202), never an error; ruled out → DpsRejected (422).
    #[test]
    fn terminal_manual_recon_is_internal_manual_recon() {
        let undecided = term(DocState::RequiresManualReconciliation, Some("DPS-FN-9"));
        let ruled_out = TerminalOutcome {
            chain_superseded: true,
            ..undecided.clone()
        };
        let r = terminal_to_outcome(undecided, RID).expect("undecided is not a failure");
        assert_eq!(r.document_state, DocState::RequiresManualReconciliation);
        assert_eq!(r.fiscal_id.as_deref(), Some("DPS-FN-9"));
        let e = terminal_to_outcome(ruled_out, RID).unwrap_err();
        assert!(matches!(e, FiscalError::DpsRejected { .. }));
        assert!(is_terminal_ledger_verdict(&e));
    }

    /// The terminalise-on-resolver-Err discriminator: ONLY a positive
    /// terminal verdict (DpsRejected) may terminalise our
    /// lease; unknown-truth drift must NOT (a doc still converging to ACK
    /// via boot recovery would otherwise replay as a false `Failed`).
    #[test]
    fn terminal_ledger_verdict_discriminates_known_terminal_from_unknown_drift() {
        const RID2: [u8; 16] = [0x22; 16];
        assert!(is_terminal_ledger_verdict(&FiscalError::DpsRejected {
            request_id: RID2,
            server_refusal: None,
        }));
        // The SHIFT waits for a person: says nothing about this request's document.
        assert!(!is_terminal_ledger_verdict(&FiscalError::Internal {
            request_id: RID2,
            code: codes::SHIFT_MANUAL_RECON,
        }));
        // Unknown truth — never terminalise.
        assert!(!is_terminal_ledger_verdict(&FiscalError::Internal {
            request_id: RID2,
            code: codes::REPLAY_LEDGER_DRIFT,
        }));
        assert!(!is_terminal_ledger_verdict(&FiscalError::Internal {
            request_id: RID2,
            code: codes::INBOX_TERMINALISE_FAILED,
        }));
    }

    /// A malformed `document_id` is ledger drift → Internal(REPLAY_LEDGER_DRIFT).
    #[test]
    fn terminal_malformed_document_id_is_internal_drift() {
        let mut o = term(DocState::Ack, Some("DPS-FN-9"));
        o.document_id = "not-a-valid-document-id".to_string();
        let e = terminal_to_outcome(o, RID).unwrap_err();
        assert!(
            matches!(e, FiscalError::Internal { code, .. } if code == codes::REPLAY_LEDGER_DRIFT)
        );
    }

    // ── SW-4 (A.3 PR-B step 8): inline confirm-error arm hygiene ────────────
    //
    // The `ConfirmError::ChainSeedMismatch` producer is DORMANT post-PR-A
    // (finalize's typed producer was removed), so the arm cannot be reached
    // through the full inline path — pin the ROUTING via synthetic injection:
    // call the extracted handler directly. `escalate_inline_chain_seed_mismatch`
    // routes to the shared FN → Manual-recon seam (→ RMR, idempotent); the
    // paired negative proves the StructuralDrift action (terminalise) leaves the
    // shift UNTOUCHED (no RMR).

    use crate::db::models::enums::Protocol;
    use crate::db::models::ids::ShiftId;
    use crate::db::repositories::ingress_inbox::NewInboxEntry;

    const SW4_FN: &str = "1234567890";

    async fn sw4_pool() -> sqlx::SqlitePool {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sw4.db");
        std::mem::forget(dir);
        let pool = crate::db::open_pool(&path).await.unwrap();
        sqlx::query(
            "INSERT INTO fiscal_number_config(fiscal_number, tax_number, fiscal_mode) \
             VALUES (?, '12345678', 'test')",
        )
        .bind(SW4_FN)
        .execute(&pool)
        .await
        .unwrap();
        pool
    }

    async fn seed_opened_shift_and_node(pool: &sqlx::SqlitePool) -> ShiftId {
        let shift_id = ShiftId::new();
        sqlx::query(
            "INSERT INTO shifts(shift_id, fiscal_number, serial, state, open_mode, \
                cash_balance_kop, opened_by_cashier_id) \
             VALUES (?, ?, 1, 'OPENED', 'ONLINE', 0, 'test-cashier')",
        )
        .bind(DbShiftId(shift_id))
        .bind(SW4_FN)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO node_state(fiscal_number, mode, shift_state, current_shift_id, next_lnd, \
                backend_profile_id, transport_profile_id) \
             VALUES (?, 'ONLINE', 'OPENED', ?, 1, 'b', 't')",
        )
        .bind(SW4_FN)
        .bind(DbShiftId(shift_id))
        .execute(pool)
        .await
        .unwrap();
        shift_id
    }

    async fn read_shift_state(pool: &sqlx::SqlitePool, shift_id: ShiftId) -> String {
        sqlx::query_scalar("SELECT state FROM shifts WHERE shift_id = ?")
            .bind(DbShiftId(shift_id))
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn escalate_audit_count(pool: &sqlx::SqlitePool) -> i64 {
        sqlx::query_scalar(
            "SELECT COUNT(*) FROM audit_log \
             WHERE event_type = 'INLINE_ADVANCE_CHAIN_SEED_MISMATCH_ESCALATE_MANUAL'",
        )
        .fetch_one(pool)
        .await
        .unwrap()
    }

    /// SW-4 GREEN: an inline-confirm ChainSeedMismatch ESCALATES the FN shift to
    /// RequiresManualReconciliation (mirror of the online-convergence/boot arms)
    /// and returns the `SHIFT_MANUAL_RECON` 500 — NOT a blind REJECTED terminal.
    /// RED against the pre-SW-4 combined arm (which terminalised without ever
    /// escalating → the shift would stay OPENED).
    #[tokio::test]
    async fn chain_seed_mismatch_escalates_fn_to_manual() {
        let pool = sw4_pool().await;
        let shift = seed_opened_shift_and_node(&pool).await;
        let doc_id = DocumentId::new();
        let request_id = [0x5Au8; 16];

        let fe = escalate_inline_chain_seed_mismatch(&pool, SW4_FN, doc_id, request_id).await;

        assert!(
            matches!(fe, FiscalError::Internal { code, .. } if code == codes::SHIFT_MANUAL_RECON),
            "chain-seed mismatch must surface the manual-recon 500, got {fe:?}"
        );
        assert_eq!(
            read_shift_state(&pool, shift).await,
            "REQUIRES_MANUAL_RECONCILIATION",
            "the FN shift must be escalated to Manual (durable operator surface)"
        );
        assert_eq!(escalate_audit_count(&pool).await, 1, "one escalate audit");
    }

    /// SW-4: the escalation is IDEMPOTENT — a second injection (re-tick / retry)
    /// on an already-RMR shift is a clean no-op: shift stays RMR, NO duplicate
    /// escalate audit (the ledger is not flooded).
    #[tokio::test]
    async fn chain_seed_mismatch_escalation_is_idempotent() {
        let pool = sw4_pool().await;
        let shift = seed_opened_shift_and_node(&pool).await;
        let doc_id = DocumentId::new();
        let request_id = [0x5Bu8; 16];

        let _ = escalate_inline_chain_seed_mismatch(&pool, SW4_FN, doc_id, request_id).await;
        let fe2 = escalate_inline_chain_seed_mismatch(&pool, SW4_FN, doc_id, request_id).await;

        assert!(
            matches!(fe2, FiscalError::Internal { code, .. } if code == codes::SHIFT_MANUAL_RECON),
            "second injection still surfaces the manual-recon 500"
        );
        assert_eq!(
            read_shift_state(&pool, shift).await,
            "REQUIRES_MANUAL_RECONCILIATION"
        );
        assert_eq!(
            escalate_audit_count(&pool).await,
            1,
            "idempotent: already-RMR re-injection must NOT re-audit"
        );
    }

    /// PR-Z2 step 3 — the shift-class reject escalation is IDEMPOTENT (it reuses
    /// the shared escalate seam's already-RMR early-return): a second call on an
    /// already-RMR shift is a clean no-op — the shift stays RMR, NO duplicate
    /// escalate audit.  Mirrors the chain-seed idempotency proof.
    #[tokio::test]
    async fn shift_class_reject_escalation_is_idempotent() {
        let pool = sw4_pool().await;
        let shift = seed_opened_shift_and_node(&pool).await;
        let doc_id = DocumentId::new();
        let request_id = [0x5Du8; 16];

        let _ = escalate_shift_class_reject(&pool, SW4_FN, doc_id, request_id).await;
        let fe2 = escalate_shift_class_reject(&pool, SW4_FN, doc_id, request_id).await;

        assert!(
            matches!(fe2, FiscalError::Internal { code, .. } if code == codes::SHIFT_MANUAL_RECON),
            "second injection still surfaces the manual-recon 500"
        );
        assert_eq!(
            read_shift_state(&pool, shift).await,
            "REQUIRES_MANUAL_RECONCILIATION"
        );
        let n: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM audit_log \
             WHERE event_type = 'INLINE_Z_SHIFT_REJECT_ESCALATE_MANUAL'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            n, 1,
            "idempotent: already-RMR re-injection must NOT re-audit"
        );
    }

    /// SW-4 paired negative, on the seam itself: `terminalise_inbox` marks the inbox
    /// REJECTED and does NOT touch the shift (no RMR escalation) — only
    /// ChainSeedMismatch escalates. (The StructuralDrift arm now comes here only for a
    /// document that was never sent or not issued:
    /// `close_unless_the_document_may_have_left`.)
    #[tokio::test]
    async fn structural_drift_terminalises_without_escalation() {
        let pool = sw4_pool().await;
        let shift = seed_opened_shift_and_node(&pool).await;
        let request_id = [0x5Cu8; 16];
        ingress_inbox::insert(
            &pool,
            &NewInboxEntry {
                request_id,
                fiscal_number: SW4_FN.into(),
                protocol: Protocol::Rest,
                operation_type: "SELL".into(),
                idempotency_key: "sw4-drift".into(),
                payload_json: "{}".into(),
                payload_sha256_canonical: [0u8; 32],
                correlation_id: None,
                signed_by_cashier_id: None,
                driver_id: None,
                business_ts: Some("2026-07-06T00:00:00Z".into()),
                total_sum_kop: Some(1500),
            },
        )
        .await
        .unwrap();
        // Lease the row (NEW → PROCESSING) — the state terminalise_inbox requires.
        let row = with_immediate(&pool, move |tx| {
            Box::pin(async move { Ok(ingress_inbox::acquire_lease(tx, &request_id).await?) })
        })
        .await
        .unwrap()
        .expect("leased inbox row");

        terminalise_inbox(
            &pool,
            &row,
            "INLINE_ADVANCE_DRIFT",
            codes::REPLAY_LEDGER_DRIFT,
        )
        .await
        .unwrap();

        let inbox_status: String =
            sqlx::query_scalar("SELECT status FROM ingress_inbox WHERE request_id = ?")
                .bind(&request_id[..])
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(
            inbox_status, "REJECTED",
            "StructuralDrift terminalises the inbox"
        );
        assert_eq!(
            read_shift_state(&pool, shift).await,
            "OPENED",
            "StructuralDrift must NOT escalate the shift (no RMR) — that is the split"
        );
    }

    // ── STOP-O3-1 fix (b) runtime half — terminalise_inbox escalates the
    //    orphaned pending-drain shift when the ABORTED dangling doc is
    //    shift-class.  (The only remaining PRODUCTION trigger after fix (a) is
    //    the GO_ONLINE mode-race: session+pool present at acquire → edge 2/9/7
    //    commits + doc SIGNED → mode flips GoingOnline → dispatch_post_sign
    //    returns Refused → this terminalise arm.  Tested directly here.) ──────

    async fn seed_pending_drain_shift(pool: &sqlx::SqlitePool, shift_state: &str) -> ShiftId {
        let shift_id = ShiftId::new();
        sqlx::query(
            "INSERT INTO shifts(shift_id, fiscal_number, serial, state, open_mode, \
                cash_balance_kop, opened_by_cashier_id) \
             VALUES (?, ?, 1, ?, 'OFFLINE', 0, 'csh')",
        )
        .bind(DbShiftId(shift_id))
        .bind(SW4_FN)
        .bind(shift_state)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO node_state(fiscal_number, mode, shift_state, current_shift_id, next_lnd, \
                backend_profile_id, transport_profile_id) \
             VALUES (?, 'OFFLINE', ?, ?, 2, 'b', 't')",
        )
        .bind(SW4_FN)
        .bind(shift_state)
        .bind(DbShiftId(shift_id))
        .execute(pool)
        .await
        .unwrap();
        shift_id
    }

    /// Seed a leased (PROCESSING) inbox row + a dangling SIGNED doc of
    /// `doc_type` bound to `shift_id`, sharing `request_id` — the exact
    /// post-acquire/pre-offline-ack shape `terminalise_inbox` compensates.
    async fn seed_leased_inbox_with_signed_doc(
        pool: &sqlx::SqlitePool,
        request_id: [u8; 16],
        doc_type: &str,
        shift_id: ShiftId,
    ) -> InboxRow {
        ingress_inbox::insert(
            pool,
            &NewInboxEntry {
                request_id,
                fiscal_number: SW4_FN.into(),
                protocol: Protocol::Rest,
                operation_type: doc_type.into(),
                idempotency_key: format!("k-{}", hex_encode_lower(&request_id)),
                payload_json: "{}".into(),
                payload_sha256_canonical: [0u8; 32],
                correlation_id: None,
                signed_by_cashier_id: None,
                driver_id: None,
                business_ts: Some("2026-07-07T00:00:00Z".into()),
                total_sum_kop: None,
            },
        )
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO fiscal_documents(document_id, request_id, fiscal_number, shift_id, lnd, \
                doc_type, state, backend_profile_id, transport_profile_id, fs_mode, business_ts, \
                payload_json, payload_sha256_canonical, unsigned_xml_sha256) \
             VALUES (?, ?, ?, ?, 1, ?, 'SIGNED', 'b', 't', 'OFFLINE', '2026-07-07T00:00:00Z', \
                '{}', ?, ?)",
        )
        .bind(DbDocumentId(DocumentId::new()))
        .bind(&request_id[..])
        .bind(SW4_FN)
        .bind(DbShiftId(shift_id))
        .bind(doc_type)
        .bind(&[0u8; 32][..])
        .bind(&[0xA1u8; 32][..])
        .execute(pool)
        .await
        .unwrap();
        with_immediate(pool, move |tx| {
            Box::pin(async move { Ok(ingress_inbox::acquire_lease(tx, &request_id).await?) })
        })
        .await
        .unwrap()
        .expect("leased inbox row")
    }

    async fn doc_state_by_request(pool: &sqlx::SqlitePool, request_id: &[u8; 16]) -> String {
        sqlx::query_scalar("SELECT state FROM fiscal_documents WHERE request_id = ?")
            .bind(&request_id[..])
            .fetch_one(pool)
            .await
            .unwrap()
    }

    /// bd `PRRO_GATE-3sjt` item 2 — an internal error at or after the send closes the request only
    /// when the document was never sent (it is aborted then) or is terminal and not issued; over
    /// any other document, and over one that cannot be read, the request stays open.
    #[tokio::test]
    async fn an_internal_error_closes_the_request_only_on_a_verdict_of_the_ledger() {
        const RULED_OUT: &str = "REQUIRES_MANUAL_RECONCILIATION', \
             chain_superseded_at = 'x";
        // (the document, the state it is left in, whether the request is closed)
        for (state, left_in, closed) in [
            ("PREPARED", "ABORTED", true),
            ("SIGNED", "ABORTED", true),
            ("REJECTED", "REJECTED", true),
            ("CANCELLED", "CANCELLED", true),
            ("ABORTED", "ABORTED", true),
            (RULED_OUT, "REQUIRES_MANUAL_RECONCILIATION", true),
            (
                "REQUIRES_MANUAL_RECONCILIATION",
                "REQUIRES_MANUAL_RECONCILIATION",
                false,
            ),
            ("SENDING", "SENDING", false),
            ("SENT", "SENT", false),
            ("KVT1", "KVT1", false),
            ("KVT2", "KVT2", false),
            ("ERROR_RETRYABLE", "ERROR_RETRYABLE", false),
            ("ACK", "ACK", false),
        ] {
            let pool = sw4_pool().await;
            let shift = seed_opened_shift_and_node(&pool).await;
            let request_id = [0x64u8; 16];
            let row = seed_leased_inbox_with_signed_doc(&pool, request_id, "SELL", shift).await;
            sqlx::query(&format!("UPDATE fiscal_documents SET state = '{state}'"))
                .execute(&pool)
                .await
                .unwrap();
            let fe = || FiscalError::Internal {
                request_id,
                code: codes::SEND_INTERNAL,
            };
            let request = || async {
                sqlx::query_scalar::<_, String>("SELECT status FROM ingress_inbox")
                    .fetch_one(&pool)
                    .await
                    .unwrap()
            };

            let said = close_unless_the_document_may_have_left(&pool, &row, "TEST_X", fe()).await;
            assert_eq!(
                doc_state_by_request(&pool, &request_id).await,
                left_in,
                "{state}"
            );
            if closed {
                assert_eq!(code_of(&said.unwrap_err()), codes::SEND_INTERNAL, "{state}");
                assert_eq!(request().await, "REJECTED", "{state}");
                continue;
            }
            assert_eq!(said.unwrap().document_state.as_str(), left_in, "{state}");
            assert_eq!(request().await, "PROCESSING", "{state}");
            let recorded: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM audit_log \
                 WHERE event_type = 'INLINE_ERROR_REQUEST_LEFT_OPEN'",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(recorded, 1, "{state}");

            // The document cannot be read: the error itself, the request still open.
            sqlx::query("ALTER TABLE fiscal_documents RENAME TO unreadable")
                .execute(&pool)
                .await
                .unwrap();
            let said = close_unless_the_document_may_have_left(&pool, &row, "TEST_X", fe()).await;
            assert_eq!(code_of(&said.unwrap_err()), codes::SEND_INTERNAL, "{state}");
            assert_eq!(request().await, "PROCESSING", "{state}");
        }
    }

    #[tokio::test]
    async fn terminalise_aborts_shift_open_and_escalates_olpd_orphan_to_rmr() {
        let pool = sw4_pool().await;
        let shift = seed_pending_drain_shift(&pool, "OPENED_LOCAL_PENDING_DRAIN").await;
        let request_id = [0x61u8; 16];
        let row = seed_leased_inbox_with_signed_doc(&pool, request_id, "SHIFT_OPEN", shift).await;

        terminalise_inbox(
            &pool,
            &row,
            "INLINE_DISPATCH_REFUSED",
            codes::OFFLINE_CODE_POOL_EXHAUSTED,
        )
        .await
        .unwrap();

        // The dangling doc aborted (#192) AND the orphaned OLPD shift escalated.
        assert_eq!(doc_state_by_request(&pool, &request_id).await, "ABORTED");
        assert_eq!(
            read_shift_state(&pool, shift).await,
            "REQUIRES_MANUAL_RECONCILIATION",
            "fix (b): the SHIFT_OPEN abort escalates its orphaned OLPD shift (edge 6)"
        );
        let n: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM audit_log \
             WHERE event_type = 'INLINE_OFFLINE_LIFECYCLE_ABORT_ESCALATE_MANUAL'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(n, 1, "one forensic escalation audit");
    }

    #[tokio::test]
    async fn terminalise_aborts_z_report_and_escalates_clpd_orphan_to_rmr() {
        let pool = sw4_pool().await;
        let shift = seed_pending_drain_shift(&pool, "CLOSING_LOCAL_PENDING_DRAIN").await;
        let request_id = [0x62u8; 16];
        let row = seed_leased_inbox_with_signed_doc(&pool, request_id, "Z_REPORT", shift).await;

        terminalise_inbox(
            &pool,
            &row,
            "INLINE_DISPATCH_REFUSED",
            codes::OFFLINE_CODE_POOL_EXHAUSTED,
        )
        .await
        .unwrap();

        assert_eq!(doc_state_by_request(&pool, &request_id).await, "ABORTED");
        assert_eq!(
            read_shift_state(&pool, shift).await,
            "REQUIRES_MANUAL_RECONCILIATION",
            "fix (b): the Z abort escalates its orphaned CLPD shift (edge 14)"
        );
    }

    /// Doc-type gate: a REGULAR fiscal doc (SELL) aborted on an OLPD shift does
    /// NOT escalate — a receipt refusal never orphans the shift (its anchor
    /// SHIFT_OPEN doc is healthy).  The shift stays OLPD.
    #[tokio::test]
    async fn terminalise_aborts_sell_on_olpd_shift_without_escalation() {
        let pool = sw4_pool().await;
        let shift = seed_pending_drain_shift(&pool, "OPENED_LOCAL_PENDING_DRAIN").await;
        let request_id = [0x63u8; 16];
        let row = seed_leased_inbox_with_signed_doc(&pool, request_id, "SELL", shift).await;

        terminalise_inbox(
            &pool,
            &row,
            "INLINE_DISPATCH_REFUSED",
            codes::OFFLINE_CODE_POOL_EXHAUSTED,
        )
        .await
        .unwrap();

        assert_eq!(doc_state_by_request(&pool, &request_id).await, "ABORTED");
        assert_eq!(
            read_shift_state(&pool, shift).await,
            "OPENED_LOCAL_PENDING_DRAIN",
            "a SELL abort is NOT shift-class → no escalation (the shift is not orphaned)"
        );
    }
}
