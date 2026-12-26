//! RS-2 piece-4b — the ingress replay resolver.
//!
//! When `ingress_inbox::insert` returns `Replay` (the `(fn, idem_key)`
//! was already seen) or `Conflict`, the handler can NOT re-fiscalize.
//! This module turns that outcome into a TRUTHFUL response by joining the
//! **inbox status** with the **terminal fiscal-document state** for the
//! same `request_id` (the JOINT matrix, review H3).  All responses are
//! built from the piece-4a DTOs ([`CanonicalResponse`] /
//! [`CanonicalErrorResponse`]) with the hex [`request_id_to_string`] and
//! nullable `fiscal_id`/`fiscal_ts`.
//!
//! Read-only: it reads `fiscal_documents` (and is handed the already-read
//! inbox row) — NEVER inside a write transaction (invariant #1), NEVER a
//! write-path stage.
//!
//! Matrix (operator-locked acceptance): the document answers, by the ONE table [`told`], for ANY
//! inbox status —
//!   - accepted (`ACK`/`OFFLINE_LOCAL_ACK`, a client-terminal ACCEPTED state) → `Completed`;
//!   - in manual reconciliation, UNDECIDED → `202 AWAITS_OPERATOR_RULING`, or, issued offline,
//!     `Completed` with the answer given at `OFFLINE_LOCAL_ACK`;
//!   - ruled out, cancelled, refused, aborted → `Failed`;
//!   - in flight → `InProgress` (deterministic retry; NEVER a fake success).
//!
//! The row adds what the document cannot say:
//!   - no fd: `REJECTED`/`ERROR` → `Failed`; `DONE` → `Failed` (drift: do NOT trust the inbox
//!     alone); `NEW`/`PROCESSING` → `InProgress`;
//!   - `REJECTED`/`ERROR` + fd refused or aborted → the row's refusal, as with no fd;
//!   - `DONE` + fd in flight → `Failed` (drift). Exception: an OFFLINE-origin doc in a drain state
//!     (SENDING/SENT/KVT1/KVT2/ERROR_RETRYABLE) — its row was reaped to DONE at
//!     `OFFLINE_LOCAL_ACK` — answers that `OFFLINE_LOCAL_ACK` completion.

use super::dto::{
    receipt_identity, request_id_to_string, CanonicalErrorResponse, CanonicalResponse,
    SCHEMA_VERSION,
};
use super::seam::OfflineIssue;
use crate::db::models::enums::{DocState, DocType};
use crate::db::repositories::fiscal_documents::{self, TerminalOutcome};
use crate::db::repositories::ingress_inbox::InboxRow;
use crate::services::write_path::inline_map::codes;
use sqlx::SqlitePool;

/// How a replayed (or conflicting) submission resolves into a response.
/// Every variant carries a piece-4a DTO; the handler (piece-5) maps the
/// variant to an HTTP status (Completed→2xx, InProgress→202/425,
/// Failed→4xx/5xx).
#[derive(Debug, Clone, PartialEq)]
pub enum ReplayResolution {
    /// The receipt is terminal-accepted — the truthful success response
    /// (from the fiscal document, NOT a re-fiscalization).
    Completed(CanonicalResponse),
    /// The receipt is still being processed (inbox NEW/PROCESSING, no
    /// terminal fiscal doc).  A deterministic "retry", NOT a fake success.
    InProgress(CanonicalErrorResponse),
    /// The receipt terminally failed, or the inbox/ledger drifted.
    Failed(CanonicalErrorResponse),
}

/// What the cash program is told about a document ([`told`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Told {
    /// Issued: `200` with its receipt.
    Issued,
    /// Issued offline, and its delivery waits for a person: `200`, the answer it got at
    /// `OFFLINE_LOCAL_ACK` — the customer holds the receipt.
    IssuedOffline,
    /// On its way: `202 IN_PROGRESS`.
    InProgress,
    /// Waits for a person: `202 AWAITS_OPERATOR_RULING`.
    AwaitsRuling,
    /// Failed: `422`, [`Failure::code`].
    Failed(Failure),
}

/// How a document failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Failure {
    /// The tax service refused it.
    Rejected,
    /// Ended before it was issued, by the gateway itself.  (One served again offline is told as its
    /// re-issue: `fiscal_documents::terminal_outcome_by_request_id`'s redirect.)
    Aborted,
    /// Cancelled behind a document a person ruled out.
    Cancelled,
    /// A person ruled it "not accepted".
    RuledOut,
}

impl Failure {
    /// The code of the refusal, as the published contract names it.
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::Aborted => codes::DOC_ABORTED,
            Self::Rejected | Self::Cancelled | Self::RuledOut => "FISCAL_REJECTED",
        }
    }

    pub(crate) fn text(self) -> String {
        let what = match self {
            Self::Rejected => DocState::Rejected.as_str(),
            Self::Aborted => DocState::Aborted.as_str(),
            Self::Cancelled => DocState::Cancelled.as_str(),
            Self::RuledOut => "ruled not accepted",
        };
        format!("fiscal document terminally failed: {what}")
    }
}

/// THE table: what the cash program is told about a document, by its state and by what the ledger
/// knows of it — `superseded`, the mark of a person's "not accepted" ruling, and `issued_offline`.
/// Asked by every answer: the first one (`write_path::inline::terminal_to_outcome`, then
/// `handler`), the repeat's and `GET /v1/request`'s ([`resolve_replay`]); and by the inbox reaper,
/// through [`is_accepted`] / [`is_terminally_failed`], so it closes a request as it is answered.
///
/// Exhaustive over `DocState` (no `_`): a new state forces a decision here.
pub(crate) fn told(state: DocState, superseded: bool, issued_offline: bool) -> Told {
    match state {
        DocState::Ack | DocState::OfflineLocalAck => Told::Issued,
        DocState::Prepared
        | DocState::Signed
        | DocState::Encrypted
        | DocState::Sending
        | DocState::Sent
        | DocState::Kvt1
        | DocState::Kvt2
        | DocState::ErrorRetryable => Told::InProgress,
        DocState::RequiresManualReconciliation => {
            if fiscal_documents::is_ruled_out(state.as_str(), superseded) {
                Told::Failed(Failure::RuledOut)
            } else if issued_offline {
                Told::IssuedOffline
            } else {
                Told::AwaitsRuling
            }
        }
        DocState::Rejected => Told::Failed(Failure::Rejected),
        DocState::Cancelled => Told::Failed(Failure::Cancelled),
        DocState::Aborted => Told::Failed(Failure::Aborted),
    }
}

/// [`told`] of a document as read from the ledger.
pub(crate) fn told_of(o: &TerminalOutcome) -> Told {
    told(o.state, o.chain_superseded, o.issued_offline)
}

/// The document is issued and answered as such ([`told`]).
pub(crate) fn is_accepted(state: DocState) -> bool {
    told(state, false, false) == Told::Issued
}

/// The states an offline-issued doc passes through in the drain AFTER
/// `OFFLINE_LOCAL_ACK` (ACK excluded — accepted): the send intent, the wire
/// reply, the two confirmations, and a transient hold for retry.
pub(crate) fn is_offline_drain_state(state: DocState) -> bool {
    matches!(
        state,
        DocState::Sending
            | DocState::Sent
            | DocState::Kvt1
            | DocState::Kvt2
            | DocState::ErrorRetryable
    )
}

/// Whether the doc of `request_id` is offline-origin (`offline_fiscal_no` set —
/// the durable discriminator the drain and finalize use too).
async fn is_offline_origin(pool: &SqlitePool, request_id: &[u8; 16]) -> sqlx::Result<bool> {
    let hit: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM fiscal_documents \
         WHERE request_id = ? AND offline_fiscal_no IS NOT NULL LIMIT 1",
    )
    .bind(&request_id[..])
    .fetch_optional(pool)
    .await?;
    Ok(hit.is_some())
}

/// The document failed ([`told`]).  In manual reconciliation it did only once a person ruled it "not
/// accepted" (`fiscal_documents::is_ruled_out`): an UNDECIDED one is neither accepted nor failed —
/// nobody is told it failed, and its request stays as it is (`awaits_ruling`).
pub(crate) fn is_terminally_failed(o: &TerminalOutcome) -> bool {
    matches!(told_of(o), Told::Failed(_))
}

/// What the cashier is told about an undecided document.
const AWAITS_RULING_TEXT: &str = "Документ очікує рішення адміністратора. Повторно не пробивайте.";

/// The answer for a request whose document rests in manual reconciliation and nobody ruled on
/// (`fiscal_documents::is_undecided`) — the ONE shape of the first answer and of every replay.
/// `202`: not a refusal, the request stays open for what the person decides.
pub(super) fn awaits_ruling(
    request_id: &str,
    document_id: &str,
    server_fiscal_no: Option<&str>,
) -> CanonicalErrorResponse {
    CanonicalErrorResponse {
        document_id: Some(document_id.to_string()),
        server_fiscal_no: server_fiscal_no
            .filter(|n| !n.is_empty())
            .map(str::to_string),
        ..error(
            request_id,
            codes::AWAITS_OPERATOR_RULING,
            AWAITS_RULING_TEXT.to_string(),
        )
    }
}

/// A receipt issued offline as it was answered at `OFFLINE_LOCAL_ACK`: its offline number and
/// business time (carried by `..o`), not the DPS id / KVT1 time the drain may have stamped since.
fn as_issued_offline(o: TerminalOutcome) -> TerminalOutcome {
    TerminalOutcome {
        state: DocState::OfflineLocalAck,
        server_fiscal_no: None,
        first_kvt1_at: None,
        ..o
    }
}

fn error(request_id: &str, error_code: &str, error_message: String) -> CanonicalErrorResponse {
    CanonicalErrorResponse {
        ok: false,
        request_id: request_id.to_string(),
        schema_version: SCHEMA_VERSION.to_string(),
        error_code: error_code.to_string(),
        error_message,
        config_drift: false,
        other_fiscal_number: None,
        document_id: None,
        server_fiscal_no: None,
    }
}

/// Build the response for an ACCEPTED fiscal document (`Ack` /
/// `OfflineLocalAck`), **FAIL-CLOSED** on a malformed accepted row (which
/// would otherwise be a fake success):
///   - `Ack` MUST carry a non-empty `server_fiscal_no` (the DPS id);
///     missing/empty → `INBOX_LEDGER_DRIFT` (an ACK without a DPS id is a
///     corrupt ledger row, NOT an `ok:true` with `fiscal_id:null`).
///   - `Sell`/`Return` MUST carry a `total_sum_kop >= 0`; missing/negative
///     → drift (do not mask a corrupt total as 0 / a wrong-sum success).
///
/// The receipt's identity is [`receipt_identity`] — the SAME rule as the first
/// answer: online → `fiscal_id` = the DPS id, `fiscal_ts` = `first_kvt1_at`
/// (the truthful DPS-confirmed-at stamp); issued offline → its offline fiscal
/// number and business time with `issued_offline = true`, before AND after the
/// drain (bd PRRO_GATE-bum).
fn build_accepted(request_id: &str, fd: &TerminalOutcome) -> ReplayResolution {
    let dps_fiscal_id = match fd.state {
        DocState::Ack => match fd.server_fiscal_no.as_deref() {
            Some(s) if !s.is_empty() => Some(s.to_string()),
            _ => {
                return ReplayResolution::Failed(error(
                    request_id,
                    "INBOX_LEDGER_DRIFT",
                    "fiscal document is ACK but has no server_fiscal_no".to_string(),
                ))
            }
        },
        // OfflineLocalAck (the only other accepted state) → no DPS id yet.
        _ => None,
    };

    let (sale_total_kopecks, return_total_kopecks) = match fd.doc_type {
        DocType::Sell | DocType::Return => {
            let total = match fd.total_sum_kop {
                Some(t) if t >= 0 => t as u64,
                _ => {
                    return ReplayResolution::Failed(error(
                        request_id,
                        "INBOX_LEDGER_DRIFT",
                        format!(
                            "accepted {} fiscal document has missing/negative total_sum_kop",
                            fd.doc_type.as_str()
                        ),
                    ))
                }
            };
            if matches!(fd.doc_type, DocType::Sell) {
                (total, 0)
            } else {
                (0, total)
            }
        }
        _ => (0, 0),
    };

    let (fiscal_id, fiscal_ts, issued_offline) = receipt_identity(
        dps_fiscal_id,
        fd.first_kvt1_at.clone(),
        OfflineIssue::from_ledger(fd).as_ref(),
    );
    ReplayResolution::Completed(CanonicalResponse {
        ok: true,
        request_id: request_id.to_string(),
        schema_version: SCHEMA_VERSION.to_string(),
        document_id: fd.document_id.clone(),
        fiscal_id,
        fiscal_ts,
        issued_offline,
        document_state: fd.state.as_str().to_string(),
        sale_total_kopecks,
        return_total_kopecks,
        // Filled by `resolve_replay` from the inbox row's payload.
        change_kopecks: None,
        cash_rounding_kopecks: None,
        to_pay_kopecks: None,
        // Q4 report_xml on a COMPLETED ZReport/ShiftClose REPLAY is
        // deferred to piece-5/RS-3: it must read the stored Z XML from
        // `document_files` (the SAME kind RS-3 emits in the first-pass
        // `seam::FiscalOutcome.report_xml`, for first-pass↔replay parity)
        // — see plan §0.4. Pre-RS-3 both paths are gated by the
        // NotImplemented seam, so `None` here manifests no gap yet.
        report_xml: None,
    })
}

/// Resolve a `Replay` inbox outcome (the already-read row) into a
/// response, joining inbox status with the terminal fiscal-document
/// state.  Read-only; the only DB access is the `fiscal_documents` read.
pub async fn resolve_replay(
    replayed: &InboxRow,
    main_pool: &SqlitePool,
) -> sqlx::Result<ReplayResolution> {
    let rid = request_id_to_string(&replayed.request_id);

    // Every row consults the ledger — the inbox status is never trusted on its
    // own (acceptance #4).
    let fd =
        fiscal_documents::terminal_outcome_by_request_id(main_pool, &replayed.request_id).await?;

    // An OFFLINE-origin doc whose row the inbox reaper converged to DONE while
    // it rested `OFFLINE_LOCAL_ACK` (the receipt was issued, and answered
    // completed, there) and that the drain is now sending / confirming / holding
    // for retry.  Read only for that shape (one extra `fiscal_documents` read).
    let issued_offline_in_drain = match &fd {
        // `o` is the request's answer — for a request whose send never left, its offline
        // re-issue (the redirect in `terminal_outcome_by_request_id`), whose own row says how
        // it was issued.
        Some(o) if replayed.status == "DONE" && is_offline_drain_state(o.state) => {
            o.issued_offline || is_offline_origin(main_pool, &replayed.request_id).await?
        }
        _ => false,
    };

    let in_progress = || {
        ReplayResolution::InProgress(error(
            &rid,
            "IN_PROGRESS",
            "the submission is still being processed; retry".to_string(),
        ))
    };
    // The row's own refusal (acceptance #6): it closed the request, and nothing was issued.
    let refused_by_the_row = || {
        ReplayResolution::Failed(error(
            &rid,
            "INBOX_REJECTED",
            format!("prior submission ended in inbox status {}", replayed.status),
        ))
    };
    let drift =
        |text: String| ReplayResolution::Failed(error(&rid, "INBOX_LEDGER_DRIFT", text));
    let row = replayed.status.as_str();
    let resolution = match fd {
        // No document: the row is all there is.
        None => match row {
            "REJECTED" | "ERROR" => refused_by_the_row(),
            "DONE" => drift("inbox DONE but no fiscal document for this request_id".to_string()),
            _ => in_progress(),
        },
        // The document answers ([`told`]), whatever became of the row — still open; DONE at
        // `OFFLINE_LOCAL_ACK`; REJECTED wrongly over a live document.
        Some(o) => match told_of(&o) {
            Told::Issued => build_accepted(&rid, &o),
            Told::IssuedOffline => build_accepted(&rid, &as_issued_offline(o)),
            Told::AwaitsRuling => ReplayResolution::InProgress(awaits_ruling(
                &rid,
                &o.document_id,
                o.server_fiscal_no.as_deref(),
            )),
            // A document that ended with its request's own refusal: the row says it, as when no
            // document was made. (Ruled out or cancelled, it was issued before, and it failed by a
            // person's decision — not by the refusal the row records.)
            Told::Failed(Failure::Rejected | Failure::Aborted)
                if matches!(row, "REJECTED" | "ERROR") =>
            {
                refused_by_the_row()
            }
            Told::Failed(how) => ReplayResolution::Failed(error(&rid, how.code(), how.text())),
            // DONE over an offline-issued doc on its way through the drain: the client gets the
            // SAME completed answer it got at `OFFLINE_LOCAL_ACK` (its offline number and business
            // time; not the DPS id / KVT1 time the drain may have stamped by now), never a failure
            // — the receipt WAS issued.
            Told::InProgress if issued_offline_in_drain => {
                build_accepted(&rid, &as_issued_offline(o))
            }
            Told::InProgress if row == "DONE" => drift(format!(
                "inbox DONE but fiscal document is {} (not terminal-accepted)",
                o.state.as_str()
            )),
            Told::InProgress => in_progress(),
        },
    };
    // The change and the cash rounding of a completed receipt: read off the inbox row's
    // converted payload — the SAME bytes the first answer read them from (`handler.rs`), so a
    // replay states them alike.
    let resolution = match resolution {
        ReplayResolution::Completed(mut answer) => {
            answer.change_kopecks = super::convert::change_kopecks_of(&replayed.payload_json);
            let rounding = super::convert::cash_rounding_of(&replayed.payload_json);
            answer.cash_rounding_kopecks = rounding.map(|r| r.rounding_kop);
            answer.to_pay_kopecks = rounding.and_then(|r| u64::try_from(r.to_pay_kop).ok());
            ReplayResolution::Completed(answer)
        }
        other => other,
    };
    Ok(resolution)
}

/// Build the response for an inbox `Conflict` (same `idempotency_key`,
/// different payload).  MED-2: flagged `config_drift = true` so an
/// operator payment-slot rename (a benign payload-hash change) reads as
/// config drift, NOT tampering.
pub fn conflict_response(request_id: &[u8; 16]) -> CanonicalErrorResponse {
    CanonicalErrorResponse {
        ok: false,
        request_id: request_id_to_string(request_id),
        schema_version: SCHEMA_VERSION.to_string(),
        error_code: "IDEMPOTENCY_CONFLICT".to_string(),
        error_message: "a different payload was already submitted under this idempotency_key; \
                        this may be benign payment-method config drift (e.g. a slot rename), \
                        not tampering"
            .to_string(),
        config_drift: true,
        other_fiscal_number: None,
        document_id: None,
        server_fiscal_no: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::models::enums::Protocol;

    fn row(request_id: [u8; 16], status: &str) -> InboxRow {
        InboxRow {
            request_id,
            fiscal_number: "4000000001".to_string(),
            protocol: Protocol::Rest,
            operation_type: "SELL".to_string(),
            idempotency_key: "k".to_string(),
            status: status.to_string(),
            payload_json: "{}".to_string(),
            payload_sha256_canonical: [0u8; 32],
            correlation_id: None,
            received_at: "2026-06-06T00:00:00Z".to_string(),
            signed_by_cashier_id: None,
            driver_id: Some("drv-test".to_string()),
            business_ts: None,
            total_sum_kop: None,
        }
    }

    #[test]
    fn conflict_is_labeled_config_drift_not_tampering() {
        let e = conflict_response(&[9u8; 16]);
        assert!(!e.ok);
        assert_eq!(e.error_code, "IDEMPOTENCY_CONFLICT");
        assert!(
            e.config_drift,
            "MED-2 — Conflict must be labeled config_drift"
        );
        // request_id rendered as hex.
        assert_eq!(e.request_id, "09090909090909090909090909090909");
    }

    fn outcome(
        state: DocState,
        doc_type: DocType,
        server_fiscal_no: Option<&str>,
        first_kvt1_at: Option<&str>,
        total_sum_kop: Option<i64>,
    ) -> TerminalOutcome {
        TerminalOutcome {
            document_id: "abcd".to_string(),
            state,
            doc_type,
            server_fiscal_no: server_fiscal_no.map(str::to_string),
            first_kvt1_at: first_kvt1_at.map(str::to_string),
            total_sum_kop,
            business_ts: "2026-06-06T00:30:00+00:00".to_string(),
            issued_offline: false,
            offline_code: None,
            chain_superseded: false,
        }
    }

    /// bd PRRO_GATE-bum — a receipt issued offline is answered with its offline fiscal number
    /// and business time, at `OFFLINE_LOCAL_ACK` and after the drain (`ACK`, where the tax
    /// service's id and confirmation time are on the row too) alike.
    #[test]
    fn accepted_offline_issued_answers_its_offline_number_and_business_time() {
        for (state, sfn, kvt1) in [
            (DocState::OfflineLocalAck, None, None),
            (DocState::Ack, Some("DPS-77"), Some("2026-06-07T08:00:00Z")),
        ] {
            let fd = TerminalOutcome {
                issued_offline: true,
                offline_code: Some("eYme-jhnkWQ".to_string()),
                ..outcome(state, DocType::Sell, sfn, kvt1, Some(15000))
            };
            match build_accepted("rid", &fd) {
                ReplayResolution::Completed(r) => {
                    assert_eq!(r.document_state, state.as_str());
                    assert_eq!(r.fiscal_id.as_deref(), Some("eYme-jhnkWQ"), "{state:?}");
                    assert_eq!(
                        r.fiscal_ts.as_deref(),
                        Some("2026-06-06 00:30:00"),
                        "{state:?}"
                    );
                    assert!(r.issued_offline, "{state:?}");
                    assert_eq!(r.sale_total_kopecks, 15000);
                }
                other => panic!("{state:?}: expected Completed, got {other:?}"),
            }
        }
        // An ONLINE ACK is answered as before, marker off.
        match build_accepted(
            "rid",
            &outcome(
                DocState::Ack,
                DocType::Sell,
                Some("DPS-1"),
                Some("t1"),
                Some(1),
            ),
        ) {
            ReplayResolution::Completed(r) => {
                assert_eq!(
                    (
                        r.fiscal_id.as_deref(),
                        r.fiscal_ts.as_deref(),
                        r.issued_offline
                    ),
                    (Some("DPS-1"), Some("t1"), false)
                );
            }
            other => panic!("expected Completed, got {other:?}"),
        }
    }

    #[test]
    fn accepted_offline_local_ack_completed_null_fiscal_id_and_ts() {
        let fd = outcome(
            DocState::OfflineLocalAck,
            DocType::Sell,
            None,
            None,
            Some(15000),
        );
        match build_accepted("rid", &fd) {
            ReplayResolution::Completed(r) => {
                assert!(r.ok);
                assert_eq!(r.document_state, "OFFLINE_LOCAL_ACK");
                assert_eq!(r.fiscal_id, None, "offline-local-ack has no DPS id");
                assert_eq!(r.fiscal_ts, None, "offline-local-ack never reaches KVT1");
                assert_eq!(r.sale_total_kopecks, 15000);
            }
            other => panic!("expected Completed, got {other:?}"),
        }
    }

    #[test]
    fn accepted_online_ack_carries_fiscal_id_and_first_kvt1_at() {
        // fiscal_ts must come from first_kvt1_at, NOT business_ts.
        let fd = outcome(
            DocState::Ack,
            DocType::Return,
            Some("12345"),
            Some("2026-06-06T01:00:00Z"),
            Some(3000),
        );
        match build_accepted("rid", &fd) {
            ReplayResolution::Completed(r) => {
                assert_eq!(r.fiscal_id.as_deref(), Some("12345"));
                assert_eq!(r.fiscal_ts.as_deref(), Some("2026-06-06T01:00:00Z"));
                assert_eq!(r.document_state, "ACK");
                assert_eq!(r.return_total_kopecks, 3000);
                assert_eq!(r.sale_total_kopecks, 0);
            }
            other => panic!("expected Completed, got {other:?}"),
        }
    }

    /// External-review High: an `Ack` with no `server_fiscal_no` is ledger
    /// drift, NOT an `ok:true` success with `fiscal_id:null`.
    #[test]
    fn accepted_ack_without_server_fiscal_no_is_drift() {
        for sfn in [None, Some("")] {
            let fd = outcome(DocState::Ack, DocType::Sell, sfn, Some("t"), Some(15000));
            match build_accepted("rid", &fd) {
                ReplayResolution::Failed(e) => assert_eq!(e.error_code, "INBOX_LEDGER_DRIFT"),
                other => panic!("ACK w/o server_fiscal_no must be drift, got {other:?}"),
            }
        }
    }

    /// External-review Medium: an accepted SELL/RETURN with a missing
    /// total is drift, NOT a fake-0 success.
    #[test]
    fn accepted_sell_without_total_is_drift() {
        let fd = outcome(DocState::Ack, DocType::Sell, Some("12345"), Some("t"), None);
        match build_accepted("rid", &fd) {
            ReplayResolution::Failed(e) => assert_eq!(e.error_code, "INBOX_LEDGER_DRIFT"),
            other => panic!("SELL w/o total must be drift, got {other:?}"),
        }
    }

    /// Inbox REJECTED with no document → Failed (the JOINT fd-backed branches
    /// are covered by the integration test).
    #[tokio::test]
    async fn inbox_rejected_is_failed() {
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::db::open_pool(&dir.path().join("main.db"))
            .await
            .unwrap();
        let res = resolve_replay(&row([1u8; 16], "REJECTED"), &pool)
            .await
            .unwrap();
        match res {
            ReplayResolution::Failed(e) => assert_eq!(e.error_code, "INBOX_REJECTED"),
            other => panic!("expected Failed, got {other:?}"),
        }
    }
}
