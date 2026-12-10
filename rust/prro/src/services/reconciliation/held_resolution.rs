//! bd `PRRO_GATE-6bj` step 2, slice 1 — resolve a held send `Accepted` automatically when the tax
//! service provably holds OUR document.
//!
//! ## The hold
//!
//! A lost answer after the call started, or a `-3 ERROR_SAVE`, leaves the document resting `SENDING`
//! under an `OUTCOME_OBSERVED + PENDING_APPLY` reservation (`routing_class = TransientRetry`), the
//! node in `STOP_MODE`. Boot leaves a crashed call in the same shape. Until now only an operator could
//! release it (`prro admin resolve-operator-pending`), and [`super::held_evidence_probe`] only recorded
//! what `lastChk` said.
//!
//! ## The evidence, and why it is enough for ONE verdict
//!
//! The tax service offers no lookup by local number (`query_by_local_identity` →
//! `QueryNotSupported`). What it does offer is `lastChk`: the id of its latest check for the register
//! and that check's signed content (`data_sign`, an attached CMS whose `eContent` is the XML it
//! received). While the hold rests, nothing of ours can reach the tax service after the held document:
//! `STOP_MODE` refuses new documents, the delivery fence refuses every other send of the register, and
//! a code request is refused while a reservation is active. So the latest check is exactly one of:
//!
//!   * the held document itself — `sha256(eContent) == unsigned_xml_sha256` of the held document;
//!   * its predecessor — `sha256(eContent) == previous_hash` of the held document;
//!   * something foreign (or unreadable).
//!
//! Only the first is a proof, and only the first resolves: [`decide`] returns
//! [`Decision::Accept`] for it, with the tax service's own id as the server fiscal number. Every other
//! answer — predecessor, foreign, unreadable, no checks, a failed probe — keeps the hold exactly as it
//! is (the [`super::held_evidence_probe`] audit row stays the record). There is NO `NotAccepted` in
//! this slice: "the latest check is our predecessor" might be a lagging tax service.
//!
//! ## What an `Accept` does
//!
//! It runs the SAME orchestrator the CLI uses —
//! [`super::operator_completion::complete_operator_resolution_as`] with
//! `Accepted { fiscal_number: <the tax service's id> }` — in one `BEGIN IMMEDIATE` together with a
//! `HELD_AUTO_RESOLVED` audit row, attributed to [`HELD_RESOLVER_ACTOR`]. Then, still under the
//! register's write lease, it drives that one document on to `ACK` with the online-convergence arms
//! ([`converge_after_accept`]); otherwise the next sale could land first, the `SENT` probe would see
//! that newer check, take the "superseded" branch, and the accepted document would rest `SENT`
//! forever (blocking the shift's Z quiescence). The CLI's `resolve-operator-pending` runs the same
//! [`converge_after_accept`] after an operator `Accepted`.
//!
//! ## Fences
//!
//! * **No `send_chk`, ever.** The probe is `lastChk`; the convergence arms read `lastChk` too and
//!   [`super::online_convergence::converge_document`] never re-drives an `ERROR_RETRYABLE` sibling.
//! * Wire calls run under the register's lease but outside every write transaction (invariant #1).
//! * Scope: `TransientRetry` holds only (the probe's own SELECT), and of those only sales, returns,
//!   service in/out and cash advance. Shift documents (their Z closing-cash and shift edges), a
//!   register whose `node_state` was rebuilt at boot (NC-03, operator-only) and a document without a
//!   content hash are left to the operator.
//! * A race with the operator is settled by the completion's own authority CAS (generation + active
//!   pointer + `PENDING_APPLY`): the second resolution fails and its transaction rolls back.

use std::time::Duration;

use sha2::{Digest, Sha256};
use sqlx::SqlitePool;

use super::held_evidence_probe::{self, HeldEvidence};
use super::last_chk_probe::ProbeOutcome;
use super::online_convergence;
use super::operator_completion::{complete_operator_resolution_as, OperatorCompletionError};
use super::runtime::RuntimeView;
use crate::db::models::enums::Severity;
use crate::db::models::ids::DocumentId;
use crate::db::repositories::audit_log;
use crate::db::repositories::delivery_reservation::{
    CompletionResult, OperatorResolution, ReservationId,
};
use crate::db::tx::with_immediate;

/// How often the supervisor asks about a resting hold. Hardcoded (the D6 no-knob precedent). With
/// nothing held a tick is one SELECT per register and no wire call; with a hold resting it is one
/// `lastChk` a minute. After a failed probe the supervisor backs off to
/// [`held_evidence_probe::HELD_PROBE_TICK_INTERVAL`].
pub const HELD_RESOLVE_TICK_INTERVAL: Duration = Duration::from_secs(60);

/// The audit `event_type` of an automatic resolution.
pub const HELD_AUTO_RESOLVED_EVENT: &str = "HELD_AUTO_RESOLVED";

/// The `actor` of an automatic resolution — on the `HELD_AUTO_RESOLVED` row and on the
/// orchestrator's `OPERATOR_COMPLETION` row, so a reader can tell the gateway decided, not a person.
pub const HELD_RESOLVER_ACTOR: &str = "system:held-resolver";

/// The document types this slice resolves. Explicit, so a new type is out until someone puts it in.
const AUTO_RESOLVABLE_DOC_TYPES: &[&str] = &[
    "SELL",
    "RETURN",
    "SERVICE_IN",
    "SERVICE_OUT",
    "CASH_ADVANCE_EPZ",
];

/// The NC-03 marker: boot rebuilt the register's `node_state` around this reservation. Operator-only.
const NC03_RESTORED_EVENT: &str = "BOOT_LEDGER_WITHOUT_NODE_STATE_RESERVATION_RESTORED";

/// What the tax service's latest check says about the held document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// The latest check IS the held document (content hash equal) and carries an id.
    Accept { server_fiscal_no: String },
    /// Anything else: the hold stays exactly as it is.
    Keep(KeepReason),
}

/// Why a hold is kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeepReason {
    /// The latest check is the held document's predecessor — not taken, or the tax service lags.
    Predecessor { actual_id: String },
    /// The latest check is neither the held document nor its predecessor.
    Foreign { actual_id: String },
    /// The latest check's content cannot be read (not an attached CMS).
    Unreadable { actual_id: String },
    /// Ours by content, but with no id — there is no server fiscal number to stamp.
    NoFiscalId,
    /// The tax service has no check of this register.
    NoChecks,
    /// The probe failed (transport, decode, an unexpected error such as `-4`): nothing learnt.
    Indeterminate { reason: String },
}

impl KeepReason {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Predecessor { .. } => "Predecessor",
            Self::Foreign { .. } => "Foreign",
            Self::Unreadable { .. } => "Unreadable",
            Self::NoFiscalId => "NoFiscalId",
            Self::NoChecks => "NoChecks",
            Self::Indeterminate { .. } => "Indeterminate",
        }
    }
}

/// The pure verdict. `held_unsigned_xml_sha256` is the held document's content hash (H),
/// `held_previous_hash` its chain predecessor (P, `None` at genesis).
pub fn decide(
    held_unsigned_xml_sha256: &[u8; 32],
    held_previous_hash: Option<&[u8]>,
    probe: &ProbeOutcome,
) -> Decision {
    let (id, data_sign) = match probe {
        ProbeOutcome::Match { ack } => (ack.id.as_str(), ack.data_sign.as_slice()),
        ProbeOutcome::Mismatch {
            actual_id,
            data_sign,
        } => (actual_id.as_str(), data_sign.as_slice()),
        ProbeOutcome::NotFound => return Decision::Keep(KeepReason::NoChecks),
        ProbeOutcome::TransportRetry { reason } | ProbeOutcome::DecodeEscalate { reason } => {
            return Decision::Keep(KeepReason::Indeterminate {
                reason: reason.clone(),
            })
        }
        ProbeOutcome::Unexpected { dps_error } => {
            return Decision::Keep(KeepReason::Indeterminate {
                reason: dps_error.clone(),
            })
        }
    };
    let Ok(content) = prro_crypto::cms::signed_data::extract_econtent(data_sign) else {
        return Decision::Keep(KeepReason::Unreadable {
            actual_id: id.to_string(),
        });
    };
    let theirs: [u8; 32] = Sha256::digest(&content).into();
    if theirs == *held_unsigned_xml_sha256 {
        if id.trim().is_empty() {
            Decision::Keep(KeepReason::NoFiscalId)
        } else {
            Decision::Accept {
                server_fiscal_no: id.to_string(),
            }
        }
    } else if held_previous_hash == Some(theirs.as_slice()) {
        Decision::Keep(KeepReason::Predecessor {
            actual_id: id.to_string(),
        })
    } else {
        Decision::Keep(KeepReason::Foreign {
            actual_id: id.to_string(),
        })
    }
}

/// What one resolution attempt did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeldOutcome {
    /// Resolved `Accepted`; `document_state` is where the document rests afterwards (`ACK` once the
    /// convergence ran; `SENT` when it could not — an offline-origin document is the drain's).
    Accepted {
        server_fiscal_no: String,
        document_state: String,
    },
    /// The hold stays; the probe audit row is the record.
    Kept(KeepReason),
    /// Not a hold this slice resolves; the probe audit row is the record.
    NotEligible { why: &'static str },
    /// The completion refused (a concurrent resolution won the authority CAS) — nothing changed.
    Refused { error: String },
}

/// One attempt: the probe's evidence plus what was done with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldResolution {
    pub evidence: HeldEvidence,
    pub outcome: HeldOutcome,
}

/// One resolution attempt for a register. The caller holds the register's write lease
/// ([`crate::app::App::resolve_held_for_fn`]).
///
/// `Ok(None)`: nothing held — and no wire call was made.
pub async fn resolve_held_for_fn(
    pool: &SqlitePool,
    view: &RuntimeView<'_>,
    fiscal_number: &str,
) -> anyhow::Result<Option<HeldResolution>> {
    // The probe and its audit row, exactly as step 1 records them.
    let Some((evidence, probe)) =
        held_evidence_probe::run_tick_for_fn_observed(pool, view, fiscal_number).await?
    else {
        return Ok(None);
    };
    let outcome = resolve_observed(pool, view, fiscal_number, &evidence, &probe).await?;
    Ok(Some(HeldResolution { evidence, outcome }))
}

async fn resolve_observed(
    pool: &SqlitePool,
    view: &RuntimeView<'_>,
    fiscal_number: &str,
    evidence: &HeldEvidence,
    probe: &ProbeOutcome,
) -> anyhow::Result<HeldOutcome> {
    // Re-read the hold with what the verdict needs: the same predicate the probe used.
    #[allow(clippy::type_complexity)]
    let row: Option<(Vec<u8>, Vec<u8>, String, Option<Vec<u8>>, Option<Vec<u8>>)> = sqlx::query_as(
        "SELECT dr.reservation_id, fd.document_id, fd.doc_type, fd.unsigned_xml_sha256, \
                fd.previous_hash \
         FROM delivery_reservation dr \
         JOIN fiscal_documents fd \
           ON fd.document_id = dr.document_id AND fd.fiscal_number = dr.fiscal_number \
         JOIN node_state ns ON ns.fiscal_number = dr.fiscal_number \
         WHERE dr.fiscal_number = ? \
           AND dr.state = 'OUTCOME_OBSERVED' \
           AND dr.apply_state = 'PENDING_APPLY' \
           AND dr.routing_class = 'TransientRetry' \
           AND dr.reservation_id = ns.active_delivery_reservation_id \
           AND dr.authorized_generation = ns.delivery_generation \
           AND fd.state = 'SENDING' LIMIT 1",
    )
    .bind(fiscal_number)
    .fetch_optional(pool)
    .await?;
    let Some((reservation_blob, doc_blob, doc_type, unsigned_sha, previous_hash)) = row else {
        return Ok(HeldOutcome::NotEligible {
            why: "the hold no longer rests",
        });
    };
    if hex_lower(&reservation_blob) != evidence.reservation_id_hex {
        return Ok(HeldOutcome::NotEligible {
            why: "the hold changed under the probe",
        });
    }
    if !AUTO_RESOLVABLE_DOC_TYPES.contains(&doc_type.as_str()) {
        return Ok(HeldOutcome::NotEligible {
            why: "document type is operator-only in this slice (shift documents and others)",
        });
    }
    let nc03: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM audit_log WHERE event_type = ? AND entity_id = ? \
           AND json_extract(event_payload_json, '$.restored_reservation_id') = ?)",
    )
    .bind(NC03_RESTORED_EVENT)
    .bind(fiscal_number)
    .bind(&evidence.reservation_id_hex)
    .fetch_one(pool)
    .await?;
    if nc03 {
        return Ok(HeldOutcome::NotEligible {
            why: "node_state was rebuilt at boot around this hold (NC-03) — operator-only",
        });
    }
    let Some(h) = unsigned_sha.and_then(|v| <[u8; 32]>::try_from(v.as_slice()).ok()) else {
        return Ok(HeldOutcome::NotEligible {
            why: "the held document has no content hash",
        });
    };

    let server_fiscal_no = match decide(&h, previous_hash.as_deref(), probe) {
        Decision::Keep(reason) => return Ok(HeldOutcome::Kept(reason)),
        Decision::Accept { server_fiscal_no } => server_fiscal_no,
    };

    let reservation_id: ReservationId = reservation_blob
        .as_slice()
        .try_into()
        .map_err(|_| anyhow::anyhow!("reservation_id != 16 bytes"))?;
    let doc_arr: [u8; 16] = doc_blob
        .as_slice()
        .try_into()
        .map_err(|_| anyhow::anyhow!("document_id != 16 bytes"))?;
    let document_id = DocumentId::from_bytes(doc_arr);

    if let Err(e) = accept_held(
        pool,
        fiscal_number,
        reservation_id,
        &server_fiscal_no,
        &h,
        evidence.lnd,
    )
    .await
    {
        tracing::warn!(
            target: "prro::services::reconciliation::held_resolution",
            fiscal_number,
            error = %e,
            "held resolution refused at the completion — nothing changed"
        );
        return Ok(HeldOutcome::Refused {
            error: e.to_string(),
        });
    }

    let document_state = converge_after_accept(pool, view, fiscal_number, document_id).await?;
    Ok(HeldOutcome::Accepted {
        server_fiscal_no,
        document_state,
    })
}

/// The write: the operator-completion orchestrator with `Accepted { server_fiscal_no }` plus the
/// `HELD_AUTO_RESOLVED` audit row, in ONE `BEGIN IMMEDIATE`. Any refusal rolls the whole thing back.
///
/// Public so the race with an operator can be pinned directly: called for a reservation the operator
/// already resolved, it fails on the completion's authority / `PENDING_APPLY` check and changes nothing.
pub async fn accept_held(
    pool: &SqlitePool,
    fiscal_number: &str,
    reservation_id: ReservationId,
    server_fiscal_no: &str,
    content_sha256: &[u8; 32],
    lnd: i64,
) -> Result<CompletionResult, OperatorCompletionError> {
    let sfn = server_fiscal_no.to_string();
    let payload = serde_json::json!({
        "fiscal_number": fiscal_number,
        "reservation_id": hex_lower(&reservation_id),
        "lnd": lnd,
        "verdict": "OurDocument",
        "unsigned_xml_sha256": hex_lower(content_sha256),
        "tax_service_id": server_fiscal_no,
    })
    .to_string();
    let entity = hex_lower(&reservation_id);
    let result = with_immediate(pool, move |tx| {
        Box::pin(async move {
            let result = complete_operator_resolution_as(
                tx,
                reservation_id,
                OperatorResolution::Accepted { fiscal_number: sfn },
                Some(HELD_RESOLVER_ACTOR),
            )
            .await?;
            audit_log::append_tx(
                tx,
                "delivery_reservation",
                &entity,
                HELD_AUTO_RESOLVED_EVENT,
                Severity::Critical,
                Some(HELD_RESOLVER_ACTOR),
                Some(&payload),
            )
            .await
            .map_err(|e| OperatorCompletionError::Db(e.to_string()))?;
            Ok::<_, anyhow::Error>(result)
        })
    })
    .await;
    result.map_err(|e| match e.downcast::<OperatorCompletionError>() {
        Ok(oce) => oce,
        Err(other) => OperatorCompletionError::Db(other.to_string()),
    })
}

/// After an `Accepted` resolution, drive that ONE document on to `ACK` with the online-convergence
/// arms, before the register can trade again (the caller holds its write lease, or the service is
/// stopped). Shared by the automatic path and the CLI's `resolve-operator-pending`.
///
/// An offline-origin document is left to the drain (its node is `GOING_ONLINE`); a failed
/// convergence is logged and leaves the document where it is — the resolution is committed and the
/// runtime convergence tick retries. Returns the document's state afterwards.
pub async fn converge_after_accept(
    pool: &SqlitePool,
    view: &RuntimeView<'_>,
    fiscal_number: &str,
    document_id: DocumentId,
) -> anyhow::Result<String> {
    let offline: Option<Option<i64>> =
        sqlx::query_scalar("SELECT offline_fiscal_no FROM fiscal_documents WHERE document_id = ?")
            .bind(&document_id.as_bytes()[..])
            .fetch_optional(pool)
            .await?;
    if matches!(offline, Some(None)) {
        if let Err(e) =
            online_convergence::converge_document(pool, view, fiscal_number, document_id).await
        {
            tracing::warn!(
                target: "prro::services::reconciliation::held_resolution",
                fiscal_number,
                error = ?e,
                "convergence after an Accepted resolution failed; the runtime tick retries"
            );
        }
    }
    let state: String =
        sqlx::query_scalar("SELECT state FROM fiscal_documents WHERE document_id = ?")
            .bind(&document_id.as_bytes()[..])
            .fetch_one(pool)
            .await?;
    Ok(state)
}

/// [`converge_after_accept`] for a reservation id (the CLI knows the reservation, not the document).
pub async fn converge_after_accept_for_reservation(
    pool: &SqlitePool,
    view: &RuntimeView<'_>,
    fiscal_number: &str,
    reservation_id: ReservationId,
) -> anyhow::Result<String> {
    let doc: Vec<u8> =
        sqlx::query_scalar("SELECT document_id FROM delivery_reservation WHERE reservation_id = ?")
            .bind(&reservation_id[..])
            .fetch_one(pool)
            .await?;
    let arr: [u8; 16] = doc
        .as_slice()
        .try_into()
        .map_err(|_| anyhow::anyhow!("document_id != 16 bytes"))?;
    converge_after_accept(pool, view, fiscal_number, DocumentId::from_bytes(arr)).await
}

fn hex_lower(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
