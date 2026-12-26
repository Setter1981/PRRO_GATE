//! The audit rows about an answer of the tax service that names an unexpected document of ours, or
//! whose id and content name different things ([`super::tax_answer`]) — written the same way by every
//! place that reads such an answer.
//!
//! Each row is written ONCE per subject per run of the gateway: the places ask again every pass. The
//! rows are signs only: nothing reads them back as evidence, and no decision waits for them. They
//! are written on the pool, outside any transaction of the place.

use std::collections::BTreeSet;
use std::sync::Mutex;

use sqlx::SqlitePool;

use super::tax_answer::{ByContent, Disagreement, DisagreementKind, Reading};
use crate::db::models::enums::Severity;
use crate::db::repositories::audit_log;

/// The tax service's latest check is a document of ours a person ruled "not accepted".
pub const RULED_OUT_DOCUMENT_EVENT: &str = "TAX_SERVICE_NAMES_RULED_OUT_DOCUMENT";
/// The tax service's latest check is a document of ours that waits for a person: it took it.
pub const UNDECIDED_DOCUMENT_EVENT: &str = "TAX_SERVICE_NAMES_UNDECIDED_DOCUMENT";
/// The tax service's latest check is a document of ours that, by the ledger, was never sent.
pub const NEVER_OWED_DOCUMENT_EVENT: &str = "TAX_SERVICE_NAMES_NEVER_OWED_DOCUMENT";
/// The check's id and its content name different things; the content was believed when it is ours.
pub const DISAGREEMENT_EVENT: &str = "TAX_ANSWER_ID_CONTENT_DISAGREE";

/// The rows this run has written: `(event, what was asked about)`.
static WRITTEN: Mutex<BTreeSet<(&'static str, String)>> = Mutex::new(BTreeSet::new());

/// What was asked about, as the rows name it.
#[derive(Debug, Clone, Copy)]
pub struct About<'a> {
    pub fiscal_number: &'a str,
    /// `"fiscal_document"` / `"node_state"`.
    pub entity_type: &'static str,
    /// The document's id in hex; the register for its tip.
    pub entity_id: &'a str,
    pub lnd: Option<i64>,
    /// The number expected in the answer.
    pub server_fiscal_no: Option<&'a str>,
    /// Which place asked.
    pub asked_by: &'static str,
}

impl About<'_> {
    /// The register's tip is another subject once the number expected of it is another.
    fn key(&self) -> String {
        format!(
            "{}/{}/{}",
            self.entity_type,
            self.entity_id,
            self.server_fiscal_no.unwrap_or_default()
        )
    }
}

/// The row of a reading that names a document of ours a person ruled out, one that waits for a
/// person, or one never sent; any other reading writes nothing. `dps_last_chk_id` — the id the tax
/// service named.
pub async fn note_reading(
    pool: &SqlitePool,
    about: &About<'_>,
    reading: Reading,
    dps_last_chk_id: &str,
) -> sqlx::Result<()> {
    let (event, severity, lnd) = match reading {
        Reading::OwnRuledOut { lnd } => (RULED_OUT_DOCUMENT_EVENT, Severity::Error, lnd),
        Reading::OwnUndecided { lnd } => (UNDECIDED_DOCUMENT_EVENT, Severity::Info, lnd),
        Reading::OwnNeverOwed { lnd } => (NEVER_OWED_DOCUMENT_EVENT, Severity::Critical, lnd),
        _ => return Ok(()),
    };
    once(
        pool,
        about,
        event,
        severity,
        dps_last_chk_id,
        serde_json::json!({ "named_document_lnd": lnd }),
    )
    .await
}

/// The Warning row of a check whose id and content name different things.
pub async fn note_disagreement(
    pool: &SqlitePool,
    about: &About<'_>,
    disagreement: Option<Disagreement>,
    dps_last_chk_id: &str,
) -> sqlx::Result<()> {
    let Some(found) = disagreement else {
        return Ok(());
    };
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
    once(
        pool,
        about,
        DISAGREEMENT_EVENT,
        Severity::Warning,
        dps_last_chk_id,
        serde_json::json!({
            "kind": kind,
            "id_names_document_lnd": found.by_number,
            "content_is": by_content,
        }),
    )
    .await
}

/// `event` with the subject's fields and `detail`, unless this run has written it. Remembered only
/// after the insert: a failed one is written by the next pass.
async fn once(
    pool: &SqlitePool,
    about: &About<'_>,
    event: &'static str,
    severity: Severity,
    dps_last_chk_id: &str,
    detail: serde_json::Value,
) -> sqlx::Result<()> {
    let key = (event, about.key());
    if written().contains(&key) {
        return Ok(());
    }
    let mut payload = serde_json::json!({
        "fiscal_number": about.fiscal_number,
        "asked_by": about.asked_by,
        "lnd": about.lnd,
        "expected_server_fiscal_no": about.server_fiscal_no,
        "dps_last_chk_id": dps_last_chk_id,
    });
    if let (Some(payload), serde_json::Value::Object(detail)) = (payload.as_object_mut(), detail) {
        payload.extend(detail);
    }
    audit_log::append(
        pool,
        about.entity_type,
        about.entity_id,
        event,
        severity,
        None,
        Some(&payload.to_string()),
    )
    .await?;
    written().insert(key);
    Ok(())
}

fn written() -> std::sync::MutexGuard<'static, BTreeSet<(&'static str, String)>> {
    WRITTEN
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
