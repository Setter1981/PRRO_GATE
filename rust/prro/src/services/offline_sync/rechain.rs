//! The undelivered offline tail is re-chained and re-signed onto another previous hash
//! (design "the chain heals at delivery", part B).
//!
//! An offline document is chained and signed when it is ISSUED, on what the register believed the
//! tax service's chain tip was: its `previous_hash` is the seed at signing, the closing
//! `<MAC ID='code'>hash</MAC>` of its XML carries it, and the delivery sends the stored signed
//! bytes. When that belief turns out wrong — and the real tip can be EXPLAINED — [`rechain_tail`]
//! puts the whole undelivered tail onto it, instead of leaving it to be refused `-12` one document
//! at a time and voided.
//!
//! ## The rule
//!
//! **A document whose bytes have never left may be re-chained; one whose bytes have ever left may
//! not.** "Ever left" = it has a delivery reservation with `call_started_at` (migration 035).
//! Only the previous hash inside `<MAC>` changes: the content, the number, the offline code, the
//! time and the signer stay. That is PROVEN per document before anything is written: its XML is
//! first rebuilt from its pinned inputs on its OLD previous hash and must equal the stored one byte
//! for byte ([`RechainRefusal::InputsDiffer`] otherwise). The one input that is not pinned on the
//! document — the header's tax number, read from the register's settings — is covered by this check.
//!
//! ## The tail
//!
//! The register's `OFFLINE_LOCAL_ACK` documents of its live offline session, in `lnd` order. Dead
//! documents between them (`REJECTED` / `ABORTED` / `CANCELLED`) moved no seed and are passed over.
//! Refused by name, with nothing changed ([`RechainRefusal`]): no such document; a document in flight
//! inside or behind the tail, or an active delivery fence; a tail document whose bytes have left; any
//! other live document behind the first; the session's END minted; a signer that is not available; the
//! seed not the tail's tip.
//!
//! ## Two steps
//!
//! 1. OUTSIDE any transaction (frozen invariant #1): every document rebuilt, hashed and signed — the
//!    first on `new_previous_hash`, each next on the new own hash of the one before.
//! 2. ONE write transaction, all or nothing: a compare-and-set per document (`OFFLINE_LOCAL_ACK`, own
//!    hash = the one read in step 1, no started call), its two hashes and its two stored files (they
//!    live in the DATABASE, `document_files`, so the row and the bytes cannot disagree after a crash);
//!    the seed moved to the last document's new hash by a compare-and-set on the old tip; what the
//!    cause records; one Warning row [`EVENT_TAIL_RECHAINED`].
//!
//! The CALLER holds the register's write lease from before step 1 to after step 2 (frozen invariant
//! #2): no sale can chain onto the old tip in between. The compare-and-sets are the backstop
//! ([`RechainError::LostRace`]).
//!
//! ## The printed hash
//!
//! The paper the customer holds carries the OLD hash. After a re-chain the row, the files and a
//! reprint carry the new one; the audit row is the only place the printed one lives on, so it is never
//! trimmed.

use sha2::{Digest, Sha256};
use sqlx::SqlitePool;

use crate::db::models::enums::{DocState, DocType, Severity};
use crate::db::models::ids::DocumentId;
use crate::db::repositories::document_files::{self, DocumentFileKind};
use crate::db::repositories::{
    audit_log, delivery_reservation, fiscal_number_config, node_state, offline_sessions,
    signing_config_snapshots,
};
use crate::db::tx::with_immediate;
use crate::db::types::{DbDocState, DbDocType, DbDocumentId, DbOfflineSessionId};
use crate::runtime::bindings::{OperatorBindings, SignerSelectError};
use crate::services::offline_sync::backlog_drain::session_end_request_id;
use crate::services::offline_sync::offline_code_replenish::{self, Ambiguity};
use crate::services::write_path::stage_sign::{
    self, NoTxBuildSignInputs, SignError, SigningContext,
};
use crate::services::write_path::types::hex_encode_lower;

/// The one row of a re-chain, on the register's `node_state` entity, Warning: the cause, the count,
/// the old and new tips, and per document its id, the PRINTED (old) hash and the new one.
pub const EVENT_TAIL_RECHAINED: &str = "OFFLINE_TAIL_RECHAINED";

/// Why the tail is re-chained — the explanation of the tip it is put onto — and what is recorded
/// with it in the same transaction.
#[derive(Debug, Clone, Copy)]
pub enum RechainCause<'a> {
    /// The tax service's latest check IS our codes request whose answer was lost: it processed it.
    /// Recorded with the re-chain: the `T112_CONFIRMED_LATE` seed witness at the FIRST tail
    /// document's ordinal (the request stands between the last delivered document and the tail) and
    /// the `OFFLINE_CODES_REQUEST_CLEARED` row, so the ambiguity is settled exactly when the tail
    /// follows it.
    CodesRequestConfirmedLate {
        ambiguity: &'a Ambiguity,
        /// The id of the tax service's latest check that proved it.
        last_chk_id: &'a str,
    },
    /// A person ruled the document before the tail "not accepted — deliver the rest"
    /// (`OperatorResolution::NotAcceptedOfflineDeliverRest`): the tail chains from a document the
    /// tax service never took, and its latest check is what it last took before that one. The
    /// ruled-out documents are named in the audit row; nothing else is recorded (the new previous
    /// hash is already an element of the ledger's chain).
    RulingNotAccepted {
        /// The ruled-out documents between the tail and `last_taken`, `(document_id, lnd)`, the
        /// nearest to the tail first — one, unless a kept document was itself ruled out before the
        /// tail was re-chained (`fiscal_documents::last_taken_before`).
        ruled_out: &'a [(DocumentId, i64)],
        last_taken: [u8; 32],
        /// The id of the tax service's latest check that proved it.
        last_chk_id: &'a str,
    },
    /// The register sold offline over an ONLINE document whose answer was lost, and the tax service
    /// took it (bd `PRRO_GATE-hdgz`, `fiscal_documents::taken_online_under_the_tail`): the tail
    /// chains from what stood before that document, and its latest check IS that document. The
    /// document is named in the audit row; nothing else is recorded (it is an element of the
    /// ledger's chain).
    HeldOnlineAccepted {
        document_id: DocumentId,
        lnd: i64,
        /// Its own hash.
        own_hash: [u8; 32],
        /// The id of the tax service's latest check that proved it.
        last_chk_id: &'a str,
    },
}

impl RechainCause<'_> {
    /// The `cause` of the audit row.
    pub fn as_str(&self) -> &'static str {
        match self {
            RechainCause::CodesRequestConfirmedLate { .. } => "codes_request_confirmed_late",
            RechainCause::RulingNotAccepted { .. } => "ruling_not_accepted",
            RechainCause::HeldOnlineAccepted { .. } => "held_online_accepted",
        }
    }

    /// The tip the cause explains — the only one the tail may be put onto.
    fn explained_tip(&self) -> [u8; 32] {
        match self {
            RechainCause::CodesRequestConfirmedLate { ambiguity, .. } => ambiguity.request_sha256,
            RechainCause::RulingNotAccepted { last_taken, .. } => *last_taken,
            RechainCause::HeldOnlineAccepted { own_hash, .. } => *own_hash,
        }
    }
}

/// Why the tail may not be re-chained. Nothing was changed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RechainRefusal {
    #[error("the register has no undelivered offline document of a live offline session")]
    NoTail,
    #[error("document {lnd} is in flight ({state}) inside or behind the tail")]
    DocumentInFlight { lnd: i64, state: String },
    #[error("a delivery of the register is not resolved (an active reservation)")]
    DeliveryUnresolved,
    #[error(
        "document {lnd} ({state}) stands behind the tail's first document and is not of the tail"
    )]
    UnexpectedDocument { lnd: i64, state: String },
    #[error("the bytes of document {lnd} have already left")]
    BytesHaveLeft { lnd: i64 },
    #[error("the offline session's END is minted")]
    SessionEndMinted,
    #[error("the signer of document {lnd} is not available: {why}")]
    SignerUnavailable { lnd: i64, why: &'static str },
    #[error("document {lnd} rebuilt from its pinned inputs is not the stored one: {detail}")]
    InputsDiffer { lnd: i64, detail: String },
    #[error("the register's chain seed is not the tail's last hash")]
    SeedNotTheTailTip,
}

impl RechainRefusal {
    /// The stable name of the condition (journal rows, logs, tests).
    pub fn code(&self) -> &'static str {
        match self {
            RechainRefusal::NoTail => "NO_TAIL",
            RechainRefusal::DocumentInFlight { .. } => "DOCUMENT_IN_FLIGHT",
            RechainRefusal::DeliveryUnresolved => "DELIVERY_UNRESOLVED",
            RechainRefusal::UnexpectedDocument { .. } => "UNEXPECTED_DOCUMENT",
            RechainRefusal::BytesHaveLeft { .. } => "BYTES_HAVE_LEFT",
            RechainRefusal::SessionEndMinted => "SESSION_END_MINTED",
            RechainRefusal::SignerUnavailable { .. } => "SIGNER_UNAVAILABLE",
            RechainRefusal::InputsDiffer { .. } => "INPUTS_DIFFER",
            RechainRefusal::SeedNotTheTailTip => "SEED_NOT_THE_TAIL_TIP",
        }
    }
}

/// What a compare-and-set of the write transaction found changed since step 1. The transaction
/// rolled back: nothing was changed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LostRace {
    #[error("a delivery of the register started")]
    DeliveryStarted,
    #[error("the documents of the tail are not the ones read")]
    TailChanged,
    #[error("document {lnd} changed")]
    DocumentChanged { lnd: i64 },
    #[error("the chain seed moved")]
    SeedMoved,
}

/// [`rechain_tail`] did not re-chain. In every case nothing was changed.
#[derive(Debug, thiserror::Error)]
pub enum RechainError {
    #[error("{0}")]
    Refused(RechainRefusal),
    #[error("a concurrent change: {0}")]
    LostRace(LostRace),
    #[error("document {lnd} could not be signed: {source}")]
    Sign { lnd: i64, source: SignError },
    #[error("db error: {0}")]
    Db(#[from] sqlx::Error),
    #[error("internal: {0:#}")]
    Internal(anyhow::Error),
}

impl RechainError {
    /// The stable name of what stopped it: the refusal's own ([`RechainRefusal::code`]), or one of
    /// the others.
    pub fn code(&self) -> &'static str {
        match self {
            RechainError::Refused(refusal) => refusal.code(),
            RechainError::LostRace(_) => "CONCURRENT_CHANGE",
            RechainError::Sign { .. } => "SIGNING_FAILED",
            RechainError::Db(_) | RechainError::Internal(_) => "FAULT",
        }
    }
}

/// One re-chained document of a [`Rechained`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RechainedDocument {
    pub document_id: DocumentId,
    pub lnd: i64,
    /// Its own hash as it was printed.
    pub printed_sha256: [u8; 32],
    pub new_sha256: [u8; 32],
}

/// The tail as it was re-chained, in `lnd` order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rechained {
    pub documents: Vec<RechainedDocument>,
}

/// A document from the tail's first `OFFLINE_LOCAL_ACK` on, with its pinned signing inputs.
#[derive(Debug, sqlx::FromRow)]
struct Row {
    document_id: DbDocumentId,
    doc_type: DbDocType,
    state: DbDocState,
    offline_session_id: Option<DbOfflineSessionId>,
    lnd: i64,
    business_ts: String,
    payload_json: String,
    total_sum_kop: Option<i64>,
    z_report_number: Option<i64>,
    previous_hash: Option<Vec<u8>>,
    unsigned_xml_sha256: Option<Vec<u8>>,
    signing_config_snapshot_id: Option<i64>,
    offline_dps_code: Option<String>,
    signed_by_cashier_id: Option<String>,
    /// The cashier who opened the document's shift; `None` — it is bound to no shift.
    shift_opener: Option<String>,
    bytes_left: bool,
}

/// A tail document rebuilt and signed in step 1, to be written in step 2.
struct Rebuilt {
    document_id: DocumentId,
    lnd: i64,
    doc_type: DocType,
    previous_hash: [u8; 32],
    old_sha256: [u8; 32],
    new_sha256: [u8; 32],
    unsigned_xml: Vec<u8>,
    signed_xml: Vec<u8>,
}

fn refused<T>(refusal: RechainRefusal) -> Result<T, RechainError> {
    Err(RechainError::Refused(refusal))
}

fn hash32(bytes: Option<&[u8]>, lnd: i64, what: &str) -> Result<[u8; 32], RechainError> {
    bytes.and_then(|b| b.try_into().ok()).ok_or_else(|| {
        RechainError::Refused(RechainRefusal::InputsDiffer {
            lnd,
            detail: format!("its {what} is not a 32-byte hash"),
        })
    })
}

/// Re-chain the register's undelivered offline tail onto `new_previous_hash` and re-sign it — see the
/// module documentation for the rule, the refusals and the two steps.
///
/// The CALLER holds the register's write lease (`App::acquire_fn_gate`) across the whole call.
pub async fn rechain_tail(
    pool: &SqlitePool,
    signers: &OperatorBindings,
    fiscal_number: &str,
    new_previous_hash: [u8; 32],
    cause: RechainCause<'_>,
) -> Result<Rechained, RechainError> {
    if new_previous_hash != cause.explained_tip() {
        return Err(RechainError::Internal(anyhow::anyhow!(
            "rechain_tail({fiscal_number}): the new previous hash is not the one its cause explains"
        )));
    }

    // ─── The tail, and the refusals that need no key ────────────────────────────────────────────
    let Some((session_id, _)) =
        offline_sessions::current_open_or_draining_session(pool, fiscal_number).await?
    else {
        return refused(RechainRefusal::NoTail);
    };
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT fd.document_id, fd.doc_type, fd.state, fd.offline_session_id, fd.lnd, \
                fd.business_ts, fd.payload_json, fd.total_sum_kop, fd.z_report_number, \
                fd.previous_hash, fd.unsigned_xml_sha256, fd.signing_config_snapshot_id, \
                fd.offline_dps_code, fd.signed_by_cashier_id, \
                (SELECT s.opened_by_cashier_id FROM shifts s WHERE s.shift_id = fd.shift_id) \
                    AS shift_opener, \
                EXISTS(SELECT 1 FROM delivery_reservation r \
                        WHERE r.document_id = fd.document_id AND r.call_started_at IS NOT NULL) \
                    AS bytes_left \
         FROM fiscal_documents fd \
         WHERE fd.fiscal_number = ?1 \
           AND fd.lnd >= (SELECT MIN(t.lnd) FROM fiscal_documents t \
                           WHERE t.fiscal_number = ?1 AND t.offline_session_id = ?2 \
                             AND t.state = 'OFFLINE_LOCAL_ACK') \
         ORDER BY fd.lnd ASC",
    )
    .bind(fiscal_number)
    .bind(DbOfflineSessionId(session_id))
    .fetch_all(pool)
    .await?;
    if rows.is_empty() {
        return refused(RechainRefusal::NoTail);
    }
    // Any row of the END's request id counts, as for the interrupt of a drain (`drain_interrupt`).
    let end_minted: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM fiscal_documents WHERE request_id = ?)")
            .bind(
                session_end_request_id(fiscal_number, session_id)
                    .as_bytes()
                    .as_slice(),
            )
            .fetch_one(pool)
            .await?;
    if end_minted {
        return refused(RechainRefusal::SessionEndMinted);
    }
    let mut tail: Vec<&Row> = Vec::with_capacity(rows.len());
    for row in &rows {
        let lnd = row.lnd;
        match row.state.0 {
            DocState::Rejected | DocState::Aborted | DocState::Cancelled => {}
            DocState::Prepared | DocState::Signed | DocState::Encrypted | DocState::Sending => {
                return refused(RechainRefusal::DocumentInFlight {
                    lnd,
                    state: row.state.0.as_str().to_string(),
                });
            }
            DocState::OfflineLocalAck
                if row.offline_session_id == Some(DbOfflineSessionId(session_id)) =>
            {
                if row.bytes_left {
                    return refused(RechainRefusal::BytesHaveLeft { lnd });
                }
                tail.push(row);
            }
            other => {
                return refused(RechainRefusal::UnexpectedDocument {
                    lnd,
                    state: other.as_str().to_string(),
                });
            }
        }
    }
    // A held document BEFORE the tail (its reservation unresolved): what the tail chains from is
    // not decided yet.
    if delivery_reservation::fn_fence_active_pool(pool, fiscal_number).await? {
        return refused(RechainRefusal::DeliveryUnresolved);
    }
    let old_tip = match tail.last() {
        Some(last) => hash32(last.unsigned_xml_sha256.as_deref(), last.lnd, "own hash")?,
        None => return refused(RechainRefusal::NoTail),
    };
    let seed = node_state::get(pool, fiscal_number)
        .await?
        .ok_or_else(|| {
            RechainError::Internal(anyhow::anyhow!(
                "node_state row missing for {fiscal_number}"
            ))
        })?
        .last_known_unsigned_xml_sha256;
    if seed != Some(old_tip) {
        return refused(RechainRefusal::SeedNotTheTailTip);
    }
    // Every signer before the first signature: a tail is re-signed whole or not at all.
    let mut signed_with: Vec<&SigningContext> = Vec::with_capacity(tail.len());
    for row in &tail {
        match signer_of(signers, row, &rows) {
            Ok(ctx) => signed_with.push(ctx),
            Err(why) => {
                return refused(RechainRefusal::SignerUnavailable { lnd: row.lnd, why });
            }
        }
    }
    let tax_number = match fiscal_number_config::get(pool, fiscal_number).await? {
        Some(config) => config.header_tn().to_string(),
        None => {
            return Err(RechainError::Internal(anyhow::anyhow!(
                "no settings of register {fiscal_number}"
            )))
        }
    };

    // ─── Step 1 — rebuilt and signed, OUTSIDE any transaction ───────────────────────────────────
    let mut previous_hash = new_previous_hash;
    let mut rebuilt: Vec<Rebuilt> = Vec::with_capacity(tail.len());
    for (row, ctx) in tail.iter().zip(signed_with) {
        let document =
            rebuild_and_sign(pool, ctx, fiscal_number, &tax_number, row, previous_hash).await?;
        previous_hash = document.new_sha256;
        rebuilt.push(document);
    }
    let new_tip = previous_hash;

    // ─── Step 2 — ONE write transaction ─────────────────────────────────────────────────────────
    let first_lnd = rebuilt[0].lnd;
    let documents: Vec<RechainedDocument> = rebuilt
        .iter()
        .map(|d| RechainedDocument {
            document_id: d.document_id,
            lnd: d.lnd,
            printed_sha256: d.old_sha256,
            new_sha256: d.new_sha256,
        })
        .collect();
    let mut audit_row = serde_json::json!({
        "fiscal_number": fiscal_number,
        "cause": cause.as_str(),
        "offline_session_id": hex_encode_lower(session_id.as_bytes()),
        "new_previous_hash": hex_encode_lower(&new_previous_hash),
        "old_tip": hex_encode_lower(&old_tip),
        "new_tip": hex_encode_lower(&new_tip),
        "count": rebuilt.len(),
        "documents": rebuilt
            .iter()
            .map(|d| serde_json::json!({
                "document_id": hex_encode_lower(d.document_id.as_bytes()),
                "lnd": d.lnd,
                "doc_type": d.doc_type.as_str(),
                "printed_sha256": hex_encode_lower(&d.old_sha256),
                "new_sha256": hex_encode_lower(&d.new_sha256),
            }))
            .collect::<Vec<_>>(),
    });
    // What the cause records: the settled code request, or the documents before the tail by name.
    let cleared_row = match cause {
        RechainCause::CodesRequestConfirmedLate {
            ambiguity,
            last_chk_id,
        } => Some(offline_code_replenish::cleared_row(
            fiscal_number,
            ambiguity,
            "processed",
            Some(last_chk_id),
            offline_code_replenish::TRIGGER_BEFORE_DRAIN,
            offline_code_replenish::RequestedBy::Service,
        )),
        RechainCause::RulingNotAccepted {
            ruled_out,
            last_chk_id,
            ..
        } => {
            audit_row["dps_last_chk_id"] = serde_json::json!(last_chk_id);
            audit_row["ruled_out_documents"] = ruled_out
                .iter()
                .map(|(id, lnd)| {
                    serde_json::json!({
                        "document_id": hex_encode_lower(id.as_bytes()),
                        "lnd": lnd,
                    })
                })
                .collect();
            None
        }
        RechainCause::HeldOnlineAccepted {
            document_id,
            lnd,
            last_chk_id,
            ..
        } => {
            audit_row["dps_last_chk_id"] = serde_json::json!(last_chk_id);
            audit_row["accepted_document"] = serde_json::json!({
                "document_id": hex_encode_lower(document_id.as_bytes()),
                "lnd": lnd,
            });
            None
        }
    };
    let audit_row = audit_row.to_string();
    let fn_id = fiscal_number.to_string();
    with_immediate(pool, move |tx| {
        Box::pin(async move {
            // The fail-closed fence of every seed mover, in this envelope too.
            if delivery_reservation::fn_fence_active_tx(tx, &fn_id).await? {
                return Err(anyhow::Error::new(LostRace::DeliveryStarted));
            }
            // Nothing joined the tail since it was read (the caller's lease; this is the backstop).
            let live: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM fiscal_documents \
                 WHERE fiscal_number = ? AND lnd >= ? \
                   AND state NOT IN ('REJECTED', 'ABORTED', 'CANCELLED')",
            )
            .bind(&fn_id)
            .bind(first_lnd)
            .fetch_one(&mut **tx)
            .await?;
            if live != rebuilt.len() as i64 {
                return Err(anyhow::Error::new(LostRace::TailChanged));
            }
            for d in &rebuilt {
                // Both stored files are there (stage 3 stores them with the signature): a missing
                // one is a broken document, not one to complete here.
                let changed = sqlx::query(
                    "UPDATE fiscal_documents SET previous_hash = ?, unsigned_xml_sha256 = ? \
                     WHERE document_id = ? AND state = 'OFFLINE_LOCAL_ACK' \
                       AND unsigned_xml_sha256 = ? \
                       AND NOT EXISTS (SELECT 1 FROM delivery_reservation r \
                                        WHERE r.document_id = fiscal_documents.document_id \
                                          AND r.call_started_at IS NOT NULL) \
                       AND (SELECT COUNT(*) FROM document_files f \
                             WHERE f.document_id = fiscal_documents.document_id \
                               AND f.kind IN ('PAYLOAD_XML', 'SIGNED_XML')) = 2",
                )
                .bind(&d.previous_hash[..])
                .bind(&d.new_sha256[..])
                .bind(DbDocumentId(d.document_id))
                .bind(&d.old_sha256[..])
                .execute(&mut **tx)
                .await?
                .rows_affected();
                if changed != 1 {
                    return Err(anyhow::Error::new(LostRace::DocumentChanged { lnd: d.lnd }));
                }
                document_files::replace_tx(
                    tx,
                    d.document_id,
                    DocumentFileKind::PayloadXml,
                    &d.unsigned_xml,
                )
                .await?;
                document_files::replace_tx(
                    tx,
                    d.document_id,
                    DocumentFileKind::SignedXml,
                    &d.signed_xml,
                )
                .await?;
            }
            if !node_state::cas_last_known_xml_sha_tx(tx, &fn_id, Some(&old_tip), &new_tip).await? {
                return Err(anyhow::Error::new(LostRace::SeedMoved));
            }
            if let Some(cleared_row) = cleared_row {
                offline_code_replenish::record_confirmed_late_tx(
                    tx,
                    &fn_id,
                    first_lnd,
                    &new_previous_hash,
                    cleared_row,
                )
                .await?;
            }
            audit_log::append_tx(
                tx,
                "node_state",
                &fn_id,
                EVENT_TAIL_RECHAINED,
                Severity::Warning,
                None,
                Some(&audit_row),
            )
            .await?;
            Ok::<(), anyhow::Error>(())
        })
    })
    .await
    .map_err(|e| match e.downcast::<LostRace>() {
        Ok(lost) => RechainError::LostRace(lost),
        Err(other) => RechainError::Internal(other),
    })?;
    Ok(Rechained { documents })
}

/// Step 1 for one document: prove it can be rebuilt (on its OLD previous hash it is the stored
/// XML, byte for byte), then build it on `previous_hash` and sign it. No transaction, no write.
async fn rebuild_and_sign(
    pool: &SqlitePool,
    ctx: &SigningContext,
    fiscal_number: &str,
    tax_number: &str,
    row: &Row,
    previous_hash: [u8; 32],
) -> Result<Rebuilt, RechainError> {
    let lnd = row.lnd;
    let differs =
        |detail: String| RechainError::Refused(RechainRefusal::InputsDiffer { lnd, detail });
    let old_sha256 = hash32(row.unsigned_xml_sha256.as_deref(), lnd, "own hash")?;
    let old_previous: Option<[u8; 32]> = match row.previous_hash.as_deref() {
        None => None,
        some => Some(hash32(some, lnd, "previous hash")?),
    };
    let stored = document_files::get(pool, row.document_id.0, DocumentFileKind::PayloadXml)
        .await?
        .ok_or_else(|| differs("it has no stored XML".to_string()))?;
    let stored_sha256: [u8; 32] = Sha256::digest(&stored).into();
    if stored_sha256 != old_sha256 {
        return Err(differs("its own hash is not its stored XML's".to_string()));
    }
    // The tax tables it was issued under — the pinned snapshot, never the current settings.
    let tax_resolution = match row.signing_config_snapshot_id {
        Some(id) => Some(
            signing_config_snapshots::get_by_id(pool, id)
                .await
                .map_err(|e| differs(format!("its tax snapshot {id} could not be read: {e}")))?,
        ),
        None => None,
    };
    let kind = stage_sign::derive_wire_artifact_kind(row.doc_type.0)
        .map_err(|source| RechainError::Sign { lnd, source })?;
    let mut inputs = NoTxBuildSignInputs {
        ctx,
        wire_artifact_kind: kind,
        fn_id: fiscal_number,
        tax_number,
        business_ts: &row.business_ts,
        payload_json: &row.payload_json,
        total_sum_kop: row.total_sum_kop,
        lnd,
        z_report_number: row.z_report_number,
        previous_hash: old_previous.as_ref(),
        offline_dps_code: row.offline_dps_code.clone(),
        tax_resolution,
    };
    let (as_issued, _) =
        stage_sign::build_canonical_no_tx(&inputs).map_err(|e| differs(e.to_string()))?;
    if as_issued != stored {
        return Err(differs("the rebuilt XML is not the stored one".to_string()));
    }
    inputs.previous_hash = Some(&previous_hash);
    let (unsigned_xml, new_sha256, signed) = stage_sign::build_canonical_and_sign_no_tx(inputs)
        .await
        .map_err(|source| RechainError::Sign { lnd, source })?;
    Ok(Rebuilt {
        document_id: row.document_id.0,
        lnd,
        doc_type: row.doc_type.0,
        previous_hash,
        old_sha256,
        new_sha256,
        unsigned_xml,
        signed_xml: signed.0,
    })
}

/// The key a tail document was signed with at issuance, or why it cannot be had.
///
/// - A document that names its cashier (`signed_by_cashier_id`): that cashier's.
/// - One that names none: the primary's — what a request without a cashier is signed with
///   ([`OperatorBindings::signer_for`]).
/// - Except the session's BEGIN, which never names one and is NOT signed by the primary as such
///   (`inline::begin_signer`): inside an open shift, by the shift's opener; before an offline
///   SHIFT_OPEN, by the key of the request that opened the session — that SHIFT_OPEN's.
fn signer_of<'k>(
    signers: &'k OperatorBindings,
    row: &Row,
    rows: &[Row],
) -> Result<&'k SigningContext, &'static str> {
    let cashier: Option<&str> = match (row.signed_by_cashier_id.as_deref(), row.doc_type.0) {
        (Some(cashier), _) => Some(cashier),
        (None, DocType::OfflineSessionBegin) => match row.shift_opener.as_deref() {
            Some(opener) => Some(opener),
            None => rows
                .iter()
                .find(|r| r.doc_type.0 == DocType::ShiftOpen && r.lnd > row.lnd)
                .ok_or("the offline session's BEGIN is bound to no shift and no shift opening follows it")?
                .signed_by_cashier_id
                .as_deref(),
        },
        (None, _) => None,
    };
    signers.signer_for(cashier).map_err(|e| match e {
        SignerSelectError::CashierNotRegistered => {
            "the cashier who signed it is not registered on the register"
        }
        SignerSelectError::CashierKeyUnavailable => {
            "the key of the cashier who signed it is not loaded"
        }
    })
}
