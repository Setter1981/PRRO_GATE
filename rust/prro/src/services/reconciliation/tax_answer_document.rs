//! The tax service's answer read about ONE document that waits for it (`SENT` / `KVT1`, or the first
//! one a drain is about to send): the reading ([`super::tax_answer`]) with the document's own row as
//! the subject, the rows every place writes ([`super::tax_answer_rows`]), and two more about such a
//! document, each once per document per run of the gateway:
//!
//! * [`NAMES_RULED_OUT_EVENT`] (Error) — the check that came back instead of it is a document a
//!   person ruled "not accepted": the tax service holds it;
//! * [`NAMES_UNDECIDED_EVENT`] (Info) — it is a document that waits for a person.
//!
//! They change nothing: what a place does with the reading is the place's own.

use std::collections::BTreeSet;
use std::sync::{Mutex, PoisonError};

use sqlx::SqlitePool;

use super::last_chk_probe::ProbeOutcome;
use super::tax_answer::{Answered, Reading, Subject};
use super::tax_answer_rows::read_and_record;
use crate::db::models::enums::Severity;
use crate::db::models::ids::DocumentId;
use crate::db::repositories::audit_log;
use crate::db::types::DbDocumentId;
use crate::services::write_path::types::hex_encode_lower;

/// The tax service's latest check is a document of ours a person ruled "not accepted".
pub const NAMES_RULED_OUT_EVENT: &str = "TAX_SERVICE_NAMES_RULED_OUT_DOCUMENT";
/// It is a document of ours that waits for a person in manual reconciliation.
pub const NAMES_UNDECIDED_EVENT: &str = "TAX_SERVICE_NAMES_UNDECIDED_DOCUMENT";

/// The rows this run of the gateway has written: the same question is asked every pass.
static WRITTEN: Mutex<BTreeSet<(&'static str, [u8; 16])>> = Mutex::new(BTreeSet::new());

/// What an answer says about a document of ours.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AboutDocument {
    pub(crate) reading: Reading,
    pub(crate) doc_lnd: i64,
    /// The `lnd` of the document of ours that is older than this one and came back instead of it;
    /// `None` — none did, or it is one the rows of an answer behind do not call accepted.
    pub(crate) behind_lnd: Option<i64>,
}

/// Read `answered` about the document `document_id` as it stands in the ledger now, and write the
/// rows. `asked_by` names the place in them. Short reads and appends on the pool; no transaction, no
/// network: the question was asked before.
pub(crate) async fn read_about_document(
    pool: &SqlitePool,
    fiscal_number: &str,
    document_id: DocumentId,
    answered: &Answered,
    asked_by: &'static str,
) -> sqlx::Result<AboutDocument> {
    let (doc_lnd, subject) = subject_of_document(pool, document_id).await?;
    let reading = read_and_record(pool, fiscal_number, asked_by, &subject, &answered.asked).await?;
    let named = match reading {
        Reading::OwnRuledOut { lnd } => Some((NAMES_RULED_OUT_EVENT, Severity::Error, lnd)),
        Reading::OwnUndecided { lnd } => Some((NAMES_UNDECIDED_EVENT, Severity::Info, lnd)),
        _ => None,
    };
    if let Some((event, severity, named_lnd)) = named {
        let payload = serde_json::json!({
            "fiscal_number": fiscal_number,
            "document_id": hex_encode_lower(document_id.as_bytes()),
            "doc_lnd": doc_lnd,
            "asked_by": asked_by,
            "tax_service_last": answered.check_id(),
            "named_lnd": named_lnd,
        });
        write_once(pool, document_id, event, severity, &payload).await?;
    }
    let behind_lnd = match reading {
        Reading::OwnBehind { lnd } => Some(lnd),
        // What stood before it may be a document or a code request; the number tells.
        Reading::Predecessor => {
            sqlx::query_scalar(
                "SELECT lnd FROM fiscal_documents \
                 WHERE fiscal_number = ? AND server_fiscal_no = ? AND lnd < ? \
                 ORDER BY lnd DESC LIMIT 1",
            )
            .bind(fiscal_number)
            .bind(answered.check_id())
            .bind(doc_lnd)
            .fetch_optional(pool)
            .await?
        }
        _ => None,
    };
    Ok(AboutDocument {
        reading,
        doc_lnd,
        behind_lnd,
    })
}

impl Reading {
    /// The reading's name in the rows a place writes (`answer` in their payloads).
    pub fn label(&self) -> &'static str {
        match self {
            Self::NoAnswer => "no_answer",
            Self::SaysNothing(_) => "says_nothing",
            Self::Refused { .. } => "refused",
            Self::Empty { .. } => "empty",
            Self::This => "this",
            Self::Predecessor => "predecessor",
            Self::OwnBehind { .. } => "own_behind",
            Self::OwnLater { .. } => "own_later",
            Self::OwnRequest { .. } => "own_request",
            Self::OwnRuledOut { .. } => "own_ruled_out",
            Self::OwnUndecided { .. } => "own_undecided",
            Self::OwnNeverOwed { .. } => "own_never_owed",
            Self::Foreign => "foreign",
        }
    }
}

impl Answered {
    /// The id of the check that came back; `""` — no check, or a check without one.
    pub fn check_id(&self) -> &str {
        self.answer.as_ref().map_or("", |ack| ack.id.as_str())
    }

    /// The check as `last_chk_probe::probe` gives one of another id: what
    /// `boot_phase::held_by_newer_chain_check` reads. `None` — no check came back.
    pub fn as_mismatch(&self) -> Option<ProbeOutcome> {
        let ack = self.answer.as_ref().ok()?;
        Some(ProbeOutcome::Mismatch {
            actual_id: ack.id.clone(),
            data_sign: ack.data_sign.clone(),
        })
    }
}

/// The document as [`Subject::Document`], and its `lnd`. A row whose content hash is not recorded is
/// matched by its number alone: no check has the content hash of zeros.
#[allow(clippy::type_complexity)]
async fn subject_of_document(
    pool: &SqlitePool,
    document_id: DocumentId,
) -> sqlx::Result<(i64, Subject)> {
    let (lnd, number, content, previous): (i64, Option<String>, Option<Vec<u8>>, Option<Vec<u8>>) =
        sqlx::query_as(
            "SELECT lnd, server_fiscal_no, unsigned_xml_sha256, previous_hash \
             FROM fiscal_documents WHERE document_id = ?",
        )
        .bind(DbDocumentId(document_id))
        .fetch_one(pool)
        .await?;
    let subject = Subject::Document {
        lnd,
        server_fiscal_no: number.filter(|n| !n.is_empty()),
        unsigned_xml_sha256: content.map(hash32).transpose()?.unwrap_or([0; 32]),
        previous_hash: previous.map(hash32).transpose()?,
    };
    Ok((lnd, subject))
}

async fn write_once(
    pool: &SqlitePool,
    document_id: DocumentId,
    event: &'static str,
    severity: Severity,
    payload: &serde_json::Value,
) -> sqlx::Result<()> {
    let key = (event, *document_id.as_bytes());
    let written = || WRITTEN.lock().unwrap_or_else(PoisonError::into_inner);
    if written().contains(&key) {
        return Ok(());
    }
    audit_log::append(
        pool,
        "fiscal_document",
        &hex_encode_lower(document_id.as_bytes()),
        event,
        severity,
        None,
        Some(&payload.to_string()),
    )
    .await?;
    // After the write: a row that could not be written is written by the next pass.
    written().insert(key);
    Ok(())
}

fn hash32(bytes: Vec<u8>) -> sqlx::Result<[u8; 32]> {
    let len = bytes.len();
    bytes
        .try_into()
        .map_err(|_| sqlx::Error::Decode(format!("a chain hash of {len} bytes, not 32").into()))
}
