//! The rows about the tax service's answer ([`super::tax_answer`]) that every place writes the same
//! way, whatever it then does with the reading. ONE writer for each:
//!
//! * [`NEVER_OWED_DOCUMENT_EVENT`] (Critical) — its latest check is a document of ours that, by the
//!   ledger, was never sent ([`Reading::OwnNeverOwed`]);
//! * [`DISAGREEMENT_EVENT`] (Warning) — the check's id and its content name different things
//!   ([`tax_answer::disagreement`]); the place goes on with the reading;
//! * [`RULED_OUT_DOCUMENT_EVENT`] (Error) and [`UNDECIDED_DOCUMENT_EVENT`] (Info) — instead of the
//!   document that waits for the answer it named one a person ruled "not accepted", or one that
//!   waits for a person ([`About::waiting`]);
//! * [`QUESTION_REFUSED_EVENT`] (Error) — it answered the question itself with a definite code
//!   ([`Reading::Refused`]), where the place has no row of its own for it ([`About::own_refusal_row`]).
//!
//! Each is written ONCE per subject per run of the gateway: the places ask again every pass. The rows
//! are signs only: nothing reads them back as evidence, and no decision waits for them — one that
//! could not be written is logged, the place goes on, and the next pass writes it. They are written
//! on the pool, outside any transaction of the place.

use std::collections::BTreeSet;
use std::sync::{Mutex, PoisonError};

use sqlx::SqlitePool;

use super::tax_answer::{
    self, Asked, ByContent, Disagreement, DisagreementKind, Raw, Reading, Subject,
};
use crate::db::models::enums::Severity;
use crate::db::models::ids::DocumentId;
use crate::db::repositories::audit_log;
use crate::services::write_path::types::hex_encode_lower as hex_lower;

/// The tax service's latest check is a document of ours a person ruled "not accepted".
pub const RULED_OUT_DOCUMENT_EVENT: &str = "TAX_SERVICE_NAMES_RULED_OUT_DOCUMENT";
/// The tax service's latest check is a document of ours that waits for a person: it took it.
pub const UNDECIDED_DOCUMENT_EVENT: &str = "TAX_SERVICE_NAMES_UNDECIDED_DOCUMENT";
/// The tax service's latest check is a document of ours that, by the ledger, was never sent.
pub const NEVER_OWED_DOCUMENT_EVENT: &str = "TAX_SERVICE_NAMES_NEVER_OWED_DOCUMENT";
/// The check's id and its content name different things; the content was believed when it is ours.
pub const DISAGREEMENT_EVENT: &str = "TAX_ANSWER_ID_CONTENT_DISAGREE";
/// The tax service refused the question with a definite code.
pub const QUESTION_REFUSED_EVENT: &str = "TAX_SERVICE_REFUSED_QUESTION";

/// The rows this run has written: event, register, what was asked about.
static WRITTEN: Mutex<BTreeSet<(&'static str, String, String)>> = Mutex::new(BTreeSet::new());

/// Who asked, and which of the rows the place wants.
#[derive(Debug, Clone, Copy)]
pub(crate) struct About<'a> {
    pub(crate) fiscal_number: &'a str,
    /// Which place asked.
    pub(crate) asked_by: &'static str,
    /// The document that waits for this answer (`SENT` / `KVT1`, or the first one a drain is about
    /// to send): the rows stand on it, and one that a person ruled out, or is yet to rule on, named
    /// instead of it has its row. `None` — the place's own row names that reading.
    pub(crate) waiting: Option<DocumentId>,
    /// The place writes an Error row of its own when the question is refused.
    pub(crate) own_refusal_row: bool,
}

impl<'a> About<'a> {
    /// A question no document waits for as `SENT` / `KVT1` does: a hold, a lost code request, a
    /// person's ruling. A refused question has no row of the place's own.
    pub(crate) fn nobody_waits(fiscal_number: &'a str, asked_by: &'static str) -> Self {
        Self {
            fiscal_number,
            asked_by,
            waiting: None,
            own_refusal_row: false,
        }
    }
}

/// What the answer said, as the places' own rows name it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Told {
    pub(crate) reading: Reading,
    /// The `lnd` of the document asked about; `None` — a code request, the register's tip.
    pub(crate) asked_lnd: Option<i64>,
    /// The `lnd` of the document of ours the check is, whatever the reading; `None` — it is a code
    /// request, a seed taken over, nothing of ours, or no check; for [`Reading::This`] not always
    /// looked up.
    pub(crate) returned_lnd: Option<i64>,
}

/// What `asked` says about `subject` ([`tax_answer::read_for`]'s rule), with the rows above written.
/// Short reads and appends on the pool; no transaction, no network: the question was asked before.
/// The caller holds the register's write lease when its decision needs the ledger not to move in
/// between.
pub(crate) async fn read_and_record(
    pool: &SqlitePool,
    about: &About<'_>,
    subject: &Subject,
    asked: &Asked,
) -> sqlx::Result<Told> {
    let ours = {
        let mut conn = pool.acquire().await?;
        tax_answer::gather(&mut conn, about.fiscal_number, subject, &asked.raw).await?
    };
    let reading = tax_answer::read(&asked.raw, subject, &ours);
    // Every question of a place goes through here: one line for each. The fuzzer's read-answers lane
    // compares the kinds by it.
    tracing::debug!(
        target: "prro::services::reconciliation::tax_answer_rows",
        fiscal_number = about.fiscal_number,
        asked_by = about.asked_by,
        reading = reading.name(),
        "the tax service's answer was read"
    );
    let row = Row {
        about,
        subject,
        newest_submitted: ours.newest_submitted.as_ref().map(|d| d.lnd),
        reading,
        dps_last_chk_id: asked.shown_id(),
    };
    let named = |lnd: i64| serde_json::json!({ "named_document_lnd": lnd });
    match reading {
        Reading::OwnNeverOwed { lnd } => {
            let event = NEVER_OWED_DOCUMENT_EVENT;
            row.write(pool, event, Severity::Critical, named(lnd)).await;
        }
        Reading::OwnRuledOut { lnd } if about.waiting.is_some() => {
            let event = RULED_OUT_DOCUMENT_EVENT;
            row.write(pool, event, Severity::Error, named(lnd)).await;
        }
        Reading::OwnUndecided { lnd } if about.waiting.is_some() => {
            let event = UNDECIDED_DOCUMENT_EVENT;
            row.write(pool, event, Severity::Info, named(lnd)).await;
        }
        _ => {}
    }
    if let Some(found) = tax_answer::disagreement(&asked.raw, &ours) {
        let what = disagreement_detail(found);
        row.write(pool, DISAGREEMENT_EVENT, Severity::Warning, what)
            .await;
    }
    if let (Raw::Refused { code }, false) = (&asked.raw, about.own_refusal_row) {
        let what = serde_json::json!({ "code": code, "answer": asked.reason() });
        row.write(pool, QUESTION_REFUSED_EVENT, Severity::Error, what)
            .await;
    }
    Ok(Told {
        reading,
        asked_lnd: match subject {
            Subject::Document { lnd, .. } => Some(*lnd),
            Subject::Request { .. } | Subject::Tip => None,
        },
        returned_lnd: ours.returned_document().map(|doc| doc.lnd),
    })
}

/// [`DISAGREEMENT_EVENT`] for a number the ledger does not have: the check came back under the number
/// a PERSON says the document has, opened, and is not that document. `subject` — the document under
/// the typed number; `told` — what the answer was read as.
pub(crate) async fn record_typed_number_disagrees(
    pool: &SqlitePool,
    about: &About<'_>,
    subject: &Subject,
    asked: &Asked,
    told: Told,
) {
    let by_content = match told.reading {
        Reading::OwnRequest { .. } => Some(ByContent::Request),
        _ => told.returned_lnd.map(|lnd| ByContent::Document { lnd }),
    };
    let found = Disagreement {
        by_number: told.asked_lnd,
        by_content,
        kind: match by_content {
            Some(_) => DisagreementKind::IdOursContentOther,
            None => DisagreementKind::IdOursContentUnknown,
        },
    };
    let row = Row {
        about,
        subject,
        newest_submitted: None,
        reading: told.reading,
        dps_last_chk_id: asked.shown_id(),
    };
    let what = disagreement_detail(found);
    row.write(pool, DISAGREEMENT_EVENT, Severity::Warning, what)
        .await;
}

/// [`read_and_record`] about the document `document_id` of ours that waits for the answer, as it
/// stands in the ledger now.
pub(crate) async fn read_about_document(
    pool: &SqlitePool,
    fiscal_number: &str,
    document_id: DocumentId,
    asked: &Asked,
    asked_by: &'static str,
) -> sqlx::Result<Told> {
    let about = About {
        fiscal_number,
        asked_by,
        waiting: Some(document_id),
        own_refusal_row: false,
    };
    let subject = Subject::of_document(pool, document_id).await?;
    read_and_record(pool, &about, &subject, asked).await
}

fn disagreement_detail(found: Disagreement) -> serde_json::Value {
    let by_content = match found.by_content {
        Some(ByContent::Document { lnd }) => serde_json::json!({ "document_lnd": lnd }),
        Some(ByContent::Request) => serde_json::json!("code_request"),
        None => serde_json::Value::Null,
    };
    let kind = match found.kind {
        DisagreementKind::IdOursContentOther => "ID_OURS_CONTENT_OTHER",
        DisagreementKind::IdUnknownContentOurs => "ID_UNKNOWN_CONTENT_OURS",
        DisagreementKind::IdOursContentUnknown => "ID_OURS_CONTENT_UNKNOWN",
    };
    serde_json::json!({
        "kind": kind,
        "id_names_document_lnd": found.by_number,
        "content_is": by_content,
    })
}

struct Row<'a> {
    about: &'a About<'a>,
    subject: &'a Subject,
    /// The tip is another subject once another document is the newest one.
    newest_submitted: Option<i64>,
    reading: Reading,
    dps_last_chk_id: Option<&'a str>,
}

impl Row<'_> {
    /// `event` with the subject's fields and `detail`, unless this run has written it. Remembered
    /// only after the insert.
    async fn write(
        &self,
        pool: &SqlitePool,
        event: &'static str,
        severity: Severity,
        detail: serde_json::Value,
    ) {
        let About {
            fiscal_number,
            asked_by,
            waiting,
            ..
        } = *self.about;
        let (lnd, number, subject) = match self.subject {
            Subject::Document {
                lnd,
                server_fiscal_no,
                unsigned_xml_sha256,
                ..
            } => (
                Some(*lnd),
                server_fiscal_no.as_deref(),
                format!("document {}", hex_lower(unsigned_xml_sha256)),
            ),
            Subject::Request { sha256, .. } => {
                (None, None, format!("request {}", hex_lower(sha256)))
            }
            Subject::Tip => (None, None, format!("tip {:?}", self.newest_submitted)),
        };
        let document = waiting.map(|id| hex_lower(id.as_bytes()));
        let key = (
            event,
            fiscal_number.to_string(),
            document.clone().unwrap_or(subject),
        );
        let written = || WRITTEN.lock().unwrap_or_else(PoisonError::into_inner);
        if written().contains(&key) {
            return;
        }
        let mut payload = serde_json::json!({
            "fiscal_number": fiscal_number,
            "asked_by": asked_by,
            "subject": match self.subject {
                Subject::Document { .. } => "document",
                Subject::Request { .. } => "code_request",
                Subject::Tip => "tip",
            },
            "lnd": lnd,
            "expected_server_fiscal_no": number,
            "reading": self.reading.name(),
            "dps_last_chk_id": self.dps_last_chk_id,
        });
        if let (Some(payload), serde_json::Value::Object(detail)) =
            (payload.as_object_mut(), detail)
        {
            payload.extend(detail);
        }
        let (entity_type, entity_id) = match &document {
            Some(document) => ("fiscal_document", document.as_str()),
            None => ("node_state", fiscal_number),
        };
        let payload = payload.to_string();
        match audit_log::append(
            pool,
            entity_type,
            entity_id,
            event,
            severity,
            None,
            Some(&payload),
        )
        .await
        {
            Ok(_) => {
                written().insert(key);
            }
            Err(error) => tracing::warn!(
                target: "prro::services::reconciliation::tax_answer_rows",
                fiscal_number,
                event,
                %error,
                "the row about the tax service's answer could not be written"
            ),
        }
    }
}
