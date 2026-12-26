//! The journal rows every place writes about the tax service's answer, whatever it then does with
//! the reading ([`super::tax_answer`]):
//!
//! * [`NEVER_OWED_EVENT`] (Critical) — it holds a document of ours that, by the ledger, was never
//!   owed to it ([`Reading::OwnNeverOwed`]);
//! * [`DISAGREE_EVENT`] (Warning) — the check's id and its content name different things
//!   ([`tax_answer::disagreement`]); the place goes on with the reading;
//! * [`QUESTION_REFUSED_EVENT`] (Error) — it answered the question itself with a definite code
//!   ([`Reading::Refused`]).
//!
//! Each once per subject per run of the gateway: a hold is asked about every ten seconds. The rows
//! are signs only — a row that could not be written is logged, and the place goes on.

use std::collections::BTreeSet;
use std::sync::{Mutex, PoisonError};

use sqlx::SqlitePool;

use super::tax_answer::{self, Asked, Raw, Reading, Subject};
use crate::db::models::enums::Severity;
use crate::db::repositories::audit_log;
use crate::services::write_path::types::hex_encode_lower as hex_lower;

/// The tax service holds a document of ours the ledger calls never sent.
pub const NEVER_OWED_EVENT: &str = "TAX_SERVICE_NAMES_NEVER_OWED_DOCUMENT";
/// The id and the content of its latest check name different things.
pub const DISAGREE_EVENT: &str = "TAX_ANSWER_ID_CONTENT_DISAGREE";
/// It refused the question with a definite code.
pub const QUESTION_REFUSED_EVENT: &str = "TAX_SERVICE_REFUSED_QUESTION";

/// The rows this run has written: event, register, subject.
static WRITTEN: Mutex<BTreeSet<(&'static str, String, String)>> = Mutex::new(BTreeSet::new());

/// What the answer says about `subject` ([`tax_answer::read_for`]), with the rows above written for
/// it. `asked_by` names the place. Reads and short appends on the pool, no transaction: the caller
/// holds the register's write lease when its decision needs the ledger not to move in between.
pub(crate) async fn read_and_record(
    pool: &SqlitePool,
    fiscal_number: &str,
    asked_by: &'static str,
    subject: &Subject,
    asked: &Asked,
) -> sqlx::Result<Reading> {
    let ours = {
        let mut conn = pool.acquire().await?;
        tax_answer::gather(&mut conn, fiscal_number, subject, &asked.raw).await?
    };
    let reading = tax_answer::read(&asked.raw, subject, &ours);
    let named = |event, severity, what: serde_json::Value| Row {
        fiscal_number,
        asked_by,
        subject,
        reading,
        shown: asked.shown_id(),
        event,
        severity,
        what,
    };
    if let Reading::OwnNeverOwed { lnd } = reading {
        let what = serde_json::json!({ "never_owed_lnd": lnd });
        named(NEVER_OWED_EVENT, Severity::Critical, what)
            .write(pool)
            .await;
    }
    if let Some(d) = tax_answer::disagreement(&asked.raw, &ours) {
        let what = serde_json::json!({
            "kind": format!("{:?}", d.kind),
            "by_number": d.by_number,
            "by_content": d.by_content.map(|c| format!("{c:?}")),
        });
        named(DISAGREE_EVENT, Severity::Warning, what)
            .write(pool)
            .await;
    }
    if let Raw::Refused { code } = &asked.raw {
        let what = serde_json::json!({ "code": code, "answer": asked.reason() });
        named(QUESTION_REFUSED_EVENT, Severity::Error, what)
            .write(pool)
            .await;
    }
    Ok(reading)
}

struct Row<'a> {
    fiscal_number: &'a str,
    asked_by: &'static str,
    subject: &'a Subject,
    reading: Reading,
    shown: Option<&'a str>,
    event: &'static str,
    severity: Severity,
    what: serde_json::Value,
}

impl Row<'_> {
    async fn write(self, pool: &SqlitePool) {
        let (lnd, subject) = match self.subject {
            Subject::Document { lnd, .. } => (Some(*lnd), format!("document {lnd}")),
            Subject::Request { sha256, .. } => (None, format!("request {}", hex_lower(sha256))),
            Subject::Tip => (None, "tip".to_string()),
        };
        let key = (self.event, self.fiscal_number.to_string(), subject.clone());
        let written = || WRITTEN.lock().unwrap_or_else(PoisonError::into_inner);
        if written().contains(&key) {
            return;
        }
        let mut payload = serde_json::json!({
            "fiscal_number": self.fiscal_number,
            "asked_by": self.asked_by,
            "subject": subject,
            "subject_lnd": lnd,
            "reading": format!("{:?}", self.reading),
            "tax_service_last": self.shown,
        });
        if let (Some(row), serde_json::Value::Object(what)) = (payload.as_object_mut(), self.what) {
            row.extend(what);
        }
        match audit_log::append(
            pool,
            "node_state",
            self.fiscal_number,
            self.event,
            self.severity,
            None,
            Some(&payload.to_string()),
        )
        .await
        {
            Ok(_) => {
                written().insert(key);
            }
            Err(error) => tracing::warn!(
                target: "prro::services::reconciliation::tax_answer_rows",
                fiscal_number = self.fiscal_number,
                event = self.event,
                %error,
                "the row about the tax service's answer could not be written"
            ),
        }
    }
}
