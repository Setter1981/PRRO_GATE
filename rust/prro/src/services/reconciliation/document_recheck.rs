//! «Перевірити в ДПС ще раз» — the operator's action on a document the `SENT` probe sent to manual
//! reconciliation (`prro admin recheck-document`, the maintenance page; operator decision
//! 2026-12-23, bd `PRRO_GATE-r2vs`).
//!
//! The document was answered with its fiscal number when it was sent, and then `lastChk` named a
//! check that is not ours (an earlier version sent it there over an empty answer or "not found"
//! too). Nothing asks about it again, and
//! while it rests there a receipt of the shift holds the shift's Z. The action asks the SAME
//! question again, through the SAME probe — it decides nothing itself, and sends nothing:
//!
//! 1. one `with_immediate`: the operator-only move back to `SENT`
//!    ([`fiscal_documents::return_probe_escalated_to_sent_tx`]), the document's request reopened if
//!    the inbox reaper of an earlier version has closed it
//!    ([`ingress_inbox::reopen_reaped_request_tx`]: `stage_finalize` completes a document only with
//!    its request open), and the audit row [`DOCUMENT_RECHECK_REQUESTED_EVENT`];
//! 2. outside any transaction: `online_convergence::converge_document` — the convergence tick's own
//!    arms. A document of an OFFLINE SESSION is not taken that way: the drain owns it (with the
//!    return-online probe), under another lock, and it asks while it delivers the session;
//! 3. the answer ([`Rechecked`]): what became of the document, from the ledger as the probe left it,
//!    and for one that still waits — what the tax service said of it, in the one wording
//!    (`tax_answer::Reading::said`).
//!
//! **A document never leaves manual reconciliation without the question being put, or a pass of the
//! gateway that is going to put it** — so [`check`] refuses where neither is true: a stopped
//! register (nothing asks there), and an online document of a register that is not `ONLINE`
//! (`converge_document` asks only there). It is asked twice: under the register's lease, and again
//! in the transaction of step 1.
//!
//! **A crash between step 1 and step 2** leaves the document `SENT` with the request's audit row.
//! For an online document the node was `ONLINE` when it was moved: the convergence tick asks about it
//! while the node is `ONLINE`, and the start's reconciliation asks in `ONLINE`, `OFFLINE` and
//! `GOING_OFFLINE`; in `STOP_MODE`, `BLOCKED` and `CRYPTO_DEGRADED` nothing asks until the register
//! is returned to work. A document of an offline session is asked about by the drain.
//!
//! **The request of a document nobody ruled on stays open** (the reaper leaves it, the client is told
//! `AWAITS_OPERATOR_RULING`), so there is as a rule nothing to reopen. **A reopened request** is one
//! an earlier version closed "rejected" and answered so to its client. It answers "accepted" only
//! once the document is confirmed; not confirmed again, it stays open as any other. A sale rung
//! again in the meantime is a second real receipt: [`SECOND_RECEIPT_WARNING`].
//!
//! The action never touches the node's mode, and neither does the probe: "not found" again leaves the
//! document `SENT`.

use sqlx::{SqliteConnection, SqlitePool};

use super::tax_answer::Reading;
use super::RuntimeView;
use crate::db::models::enums::{DocState, DocType, NodeMode, Severity, ShiftState};
use crate::db::models::ids::DocumentId;
use crate::db::repositories::audit_log;
use crate::db::repositories::fiscal_documents::{self, ProbeEscalatedDocument, ProbeEscalation};
use crate::db::repositories::ingress_inbox::{self, RecheckRequest};
use crate::db::tx::with_immediate;

/// The audit `event_type` of step 1 (Info, entity `fiscal_document`): the document went back to
/// `SENT` on the operator's request.
pub const DOCUMENT_RECHECK_REQUESTED_EVENT: &str = "OPERATOR_DOCUMENT_RECHECK_REQUESTED";

/// Said with "confirmed" of a receipt whose request had been closed and was reopened: its client had
/// been told "rejected" ([`Rechecked::may_be_a_second_receipt`]). The page's banner and the command
/// line print the same sentence.
pub const SECOND_RECEIPT_WARNING: &str =
    "Якщо цей чек після відмови пробивали повторно, у ДПС два \
     чеки: за потреби оформіть повернення.";

/// Why a document may not be rechecked now. Nothing is changed by a refusal, and no row of its own
/// is written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecheckRefused {
    /// The document is not in manual reconciliation because of the `SENT` probe
    /// ([`fiscal_documents::probe_escalated_documents`]): another state, a person's ruling, a
    /// refused re-drive, another register's document, or none.
    NotAProbeEscalation,
    /// The service has no loaded cashier key for the register: nothing can be asked in its name.
    /// The page's; the action itself refuses `AdminError::NoOperatorKey` before it gets here.
    NoOperatorKey,
    /// The register is stopped: nothing asks the tax service there.
    RegisterStopped { mode: String },
    /// The register's CURRENT shift is in manual reconciliation: the register is halted, and the
    /// convergence does not ask about its documents.
    ShiftInManualReconciliation,
    /// An online document of a register that is not `ONLINE`: the online road asks only there.
    RegisterNotOnline { mode: String },
    /// The document's request row rests in a state the recheck may not reopen
    /// ([`ingress_inbox::recheck_request`]); `status` is the row's.
    RequestNotReopenable { status: String },
    /// The tax service no longer holds the register: it has nobody to answer for.
    RegisterDeregistered,
}

impl RecheckRefused {
    /// The stable name.
    pub fn code(&self) -> &'static str {
        match self {
            Self::NotAProbeEscalation => "RECHECK_NOT_A_PROBE_ESCALATION",
            Self::NoOperatorKey => "RECHECK_NO_OPERATOR_KEY",
            Self::RegisterStopped { .. } => "RECHECK_REGISTER_STOPPED",
            Self::ShiftInManualReconciliation => "RECHECK_SHIFT_IN_MANUAL_RECONCILIATION",
            Self::RegisterNotOnline { .. } => "RECHECK_REGISTER_NOT_ONLINE",
            Self::RequestNotReopenable { .. } => "RECHECK_REQUEST_NOT_REOPENABLE",
            Self::RegisterDeregistered => crate::services::deregistered::REGISTER_DEREGISTERED,
        }
    }

    /// What the operator reads: one sentence, and what to do.
    pub fn message(&self) -> String {
        match self {
            Self::NotAProbeEscalation => "this register has no such document in manual \
                 reconciliation after the tax service did not confirm it — there is nothing to ask \
                 again"
                .to_string(),
            Self::NoOperatorKey => "no cashier key is loaded for this register — the gateway \
                 cannot ask the tax service in its name"
                .to_string(),
            Self::RegisterStopped { mode } => format!(
                "the register is {mode} — return it to work first (reset-stop-mode / recheck-tip), \
                 then recheck the document"
            ),
            Self::ShiftInManualReconciliation => "the register's current shift is in manual \
                 reconciliation — resolve the shift first"
                .to_string(),
            Self::RegisterNotOnline { mode } => format!(
                "the register is {mode}, not ONLINE — the gateway cannot ask the tax service about \
                 this document now; repeat when the register is back online"
            ),
            Self::RequestNotReopenable { status } => format!(
                "the request this document was issued for rests {status}, and it was not the \
                 gateway's own closing of an unconfirmed document — escalate (support)"
            ),
            Self::RegisterDeregistered => crate::services::deregistered::REFUSAL.to_string(),
        }
    }
}

/// May `document_id` be rechecked now, and if not — why. Reads only.
///
/// THE one check of the action and of the maintenance page's button (shown only when this says yes;
/// the refusal's sentence stands in its place otherwise). `key_loaded` — whether the service has the
/// register's key (the action, which holds it, passes `true`). With the document comes what its
/// request row needs: reopened or left as it is.
pub async fn check(
    conn: &mut SqliteConnection,
    fiscal_number: &str,
    document_id: DocumentId,
    key_loaded: bool,
) -> sqlx::Result<Result<(ProbeEscalatedDocument, RecheckRequest), RecheckRefused>> {
    let Some(document) = fiscal_documents::probe_escalated_documents(&mut *conn, fiscal_number)
        .await?
        .into_iter()
        .find(|d| d.document_id == document_id)
    else {
        return Ok(Err(RecheckRefused::NotAProbeEscalation));
    };
    if !key_loaded {
        return Ok(Err(RecheckRefused::NoOperatorKey));
    }
    let (mode, shift_state) = sqlx::query_as::<_, (String, String)>(
        "SELECT mode, shift_state FROM node_state WHERE fiscal_number = ?",
    )
    .bind(fiscal_number)
    .fetch_optional(&mut *conn)
    .await?
    // A register that lost its state row works again only after a start: nothing asks until then.
    .unwrap_or_else(|| ("UNKNOWN".to_string(), String::new()));
    let online = match NodeMode::from_sql_str(&mode) {
        Some(NodeMode::Online) => true,
        Some(NodeMode::Offline | NodeMode::GoingOffline | NodeMode::GoingOnline) => false,
        Some(NodeMode::Deregistered) => return Ok(Err(RecheckRefused::RegisterDeregistered)),
        Some(NodeMode::StopMode | NodeMode::Blocked | NodeMode::CryptoDegraded) | None => {
            return Ok(Err(RecheckRefused::RegisterStopped { mode }));
        }
    };
    if shift_state == ShiftState::RequiresManualReconciliation.as_str() {
        return Ok(Err(RecheckRefused::ShiftInManualReconciliation));
    }
    if !online && document.offline_session_id.is_none() {
        return Ok(Err(RecheckRefused::RegisterNotOnline { mode }));
    }
    Ok(
        match ingress_inbox::recheck_request(&mut *conn, document_id).await? {
            RecheckRequest::NotReopenable { status } => {
                Err(RecheckRefused::RequestNotReopenable { status })
            }
            request => Ok((document, request)),
        },
    )
}

/// Why a rechecked document is still not confirmed — and not refused either.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotYet {
    /// The tax service was asked, and this is what its answer said of the document.
    Answered(Reading),
    /// The question was not put, or what it was answered was not recorded.
    NotAsked,
    /// A document of an offline session: not asked here, the session's delivery asks.
    LeftToDelivery,
}

impl NotYet {
    /// The stable word. The document was answered with its number once, so whatever stands before
    /// it is an answer that is behind.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::LeftToDelivery => "LEFT_TO_OFFLINE_DELIVERY",
            Self::NotAsked => "NOT_ASKED",
            Self::Answered(reading) => match reading {
                Reading::NoAnswer => "NO_ANSWER",
                Reading::SaysNothing(_) => "ANSWER_SAYS_NOTHING",
                Reading::Refused { .. } => "QUESTION_REFUSED",
                Reading::Empty { .. }
                | Reading::Predecessor
                | Reading::OwnBehind { .. }
                | Reading::OwnRequest { .. } => "ANSWER_BEHIND",
                Reading::OwnLater { .. } => "SUPERSEDED",
                Reading::OwnRuledOut { .. } => "RULED_OUT_DOCUMENT_NAMED",
                Reading::OwnUndecided { .. } => "UNDECIDED_DOCUMENT_NAMED",
                // The document moves on these three: it rests `SENT` only when that was not
                // recorded.
                Reading::This | Reading::OwnNeverOwed { .. } | Reading::Foreign => "NOT_RECORDED",
            },
        }
    }

    /// What a person reads of it.
    pub fn message(&self) -> String {
        match self {
            Self::Answered(reading) => reading.said(None),
            Self::NotAsked => "the question was not put to the tax service".to_string(),
            Self::LeftToDelivery => "a document of an offline session is asked about when the \
                 session is delivered"
                .to_string(),
        }
    }
}

/// What the recheck came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecheckVerdict {
    /// The tax service holds the document; its state now.
    Confirmed { state: DocState },
    /// The document rests `SENT`: the gateway asks again by itself.
    NotYet(NotYet),
    /// The probe sent it to manual reconciliation again, and why.
    NotConfirmed(ProbeEscalation),
}

/// A recheck carried out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rechecked {
    pub fiscal_number: String,
    pub lnd: i64,
    pub server_fiscal_no: Option<String>,
    /// The document's request had been closed by the inbox reaper and was reopened.
    pub request_reopened: bool,
    pub doc_type: DocType,
    pub verdict: RecheckVerdict,
}

impl Rechecked {
    /// Whether "confirmed" comes with [`SECOND_RECEIPT_WARNING`]: the client had been told
    /// "rejected", and the document is a receipt — a Z, a shift opening or an offline session's
    /// BEGIN / END is not rung again.
    pub fn may_be_a_second_receipt(&self) -> bool {
        self.request_reopened && fiscal_documents::is_z_quiescence_receipt(self.doc_type)
    }
}

/// A recheck that was not carried out.
#[derive(Debug, thiserror::Error)]
pub enum RecheckError {
    #[error("recheck refused ({}): {}", .0.code(), .0.message())]
    Refused(RecheckRefused),
    #[error("recheck: {0:#}")]
    Internal(#[from] anyhow::Error),
}

impl From<sqlx::Error> for RecheckError {
    fn from(e: sqlx::Error) -> Self {
        Self::Internal(e.into())
    }
}

/// Recheck one document (module docs). The caller holds the register's write lease; `view` is the
/// register's own key and tax-service address. `actor` — the admin page's, `None` for the command
/// line.
pub async fn recheck(
    pool: &SqlitePool,
    view: &RuntimeView<'_>,
    fiscal_number: &str,
    document_id: DocumentId,
    actor: Option<&str>,
) -> Result<Rechecked, RecheckError> {
    {
        let mut conn = pool.acquire().await?;
        if let Err(refusal) = check(&mut conn, fiscal_number, document_id, true).await? {
            return Err(RecheckError::Refused(refusal));
        }
    }
    let (document, request_reopened) = request(pool, fiscal_number, document_id, actor)
        .await?
        .map_err(RecheckError::Refused)?;

    let mut not_yet = NotYet::LeftToDelivery;
    if document.offline_session_id.is_none() {
        // The request is committed: a failure here is a question without an answer, and the
        // convergence tick puts it again. What the ledger holds is read below either way.
        let answer =
            super::online_convergence::converge_document(pool, view, fiscal_number, document_id)
                .await
                .unwrap_or_else(|e| {
                    tracing::warn!(
                        fiscal_number,
                        lnd = document.lnd,
                        error = %format!("{e:#}"),
                        "recheck-document: the probe did not finish; the document is read as it \
                         was left"
                    );
                    None
                });
        not_yet = answer.map_or(NotYet::NotAsked, NotYet::Answered);
    }

    Ok(Rechecked {
        fiscal_number: fiscal_number.to_string(),
        lnd: document.lnd,
        server_fiscal_no: document.server_fiscal_no,
        request_reopened,
        doc_type: document.doc_type,
        verdict: verdict(pool, fiscal_number, document_id, not_yet).await?,
    })
}

/// Step 1: the preconditions once more, the move, the request reopened if it was closed, and the
/// audit row — one transaction. Returns the document and whether its request was reopened.
async fn request(
    pool: &SqlitePool,
    fiscal_number: &str,
    document_id: DocumentId,
    actor: Option<&str>,
) -> anyhow::Result<Result<(ProbeEscalatedDocument, bool), RecheckRefused>> {
    let fiscal_number = fiscal_number.to_string();
    let actor = actor.map(str::to_string);
    with_immediate(pool, move |tx| {
        Box::pin(async move {
            let (document, request) =
                match check(&mut *tx, &fiscal_number, document_id, true).await? {
                    Ok(found) => found,
                    Err(refusal) => return Ok(Err(refusal)),
                };
            if !fiscal_documents::return_probe_escalated_to_sent_tx(tx, document_id).await? {
                // The check above read this row in this transaction.
                anyhow::bail!("the document (lnd {}) did not move to SENT", document.lnd);
            }
            let reopened = match request {
                RecheckRequest::Reaped { request_id } => {
                    if !ingress_inbox::reopen_reaped_request_tx(tx, document_id).await? {
                        // The check above read this row in this transaction.
                        anyhow::bail!("the request of lnd {} was not reopened", document.lnd);
                    }
                    Some(hex_lower(&request_id))
                }
                RecheckRequest::LeftAsItIs | RecheckRequest::NotReopenable { .. } => None,
            };
            let id = hex_lower(document_id.as_bytes());
            let mut payload = serde_json::json!({
                "document_id": id,
                "lnd": document.lnd,
                "doc_type": document.doc_type.as_str(),
                "escalated_by": document.escalated_by.event(),
                "entrance": if actor.is_some() { "page" } else { "cli" },
                "request_reopened": reopened.is_some(),
            });
            let request_reopened = reopened.is_some();
            if let Some(request_id) = reopened {
                payload["request_id"] = request_id.into();
            }
            audit_log::append_tx(
                tx,
                "fiscal_document",
                &id,
                DOCUMENT_RECHECK_REQUESTED_EVENT,
                Severity::Info,
                actor.as_deref(),
                Some(&payload.to_string()),
            )
            .await?;
            Ok(Ok((document, request_reopened)))
        })
    })
    .await
}

fn hex_lower(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Step 3: what the ledger says now — never what the probe was expected to do. `not_yet` — why, if
/// the document still rests `SENT`.
async fn verdict(
    pool: &SqlitePool,
    fiscal_number: &str,
    document_id: DocumentId,
    not_yet: NotYet,
) -> anyhow::Result<RecheckVerdict> {
    let state = fiscal_documents::state_by_document_id(pool, document_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("the rechecked document is gone from the ledger"))?;
    Ok(match state {
        DocState::Kvt1 | DocState::Kvt2 | DocState::Ack => RecheckVerdict::Confirmed { state },
        DocState::Sent => RecheckVerdict::NotYet(not_yet),
        DocState::RequiresManualReconciliation => {
            let escalated_by = fiscal_documents::probe_escalated_documents(pool, fiscal_number)
                .await?
                .into_iter()
                .find(|d| d.document_id == document_id)
                .map(|d| d.escalated_by)
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "the rechecked document is in manual reconciliation, not by the probe"
                    )
                })?;
            RecheckVerdict::NotConfirmed(escalated_by)
        }
        other => anyhow::bail!("the rechecked document is {}", other.as_str()),
    })
}
