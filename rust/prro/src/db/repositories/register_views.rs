//! Read-only projections for the local admin page (`crate::admin_ui`) that the register
//! status ([`build_status`]) does not carry: who opened the shift and when, the register's
//! journal, and the documents the tax service did not accept.
//!
//! Pool-bound reads of the MAIN database only — no transaction, no write, no lease.
//!
//! [`build_status`]: crate::runtime::ingress::server::build_status

use sqlx::SqlitePool;

use super::audit_log::{AuditEntry, MAX_LIST_LIMIT};
use crate::db::models::enums::Severity;

/// The register's current shift: who opened it and when.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShiftOpening {
    /// `shifts.opened_by_cashier_id` — the cashier's tax number.
    pub opened_by_cashier_id: String,
    /// `business_ts` of the shift's `SHIFT_OPEN` document (`shifts.opened_at` is never
    /// stamped by the write path; the document is authoritative, as in `time_budget`).
    pub opened_at: Option<String>,
}

/// The shift `node_state.current_shift_id` names for `fiscal_number`, if any.
pub async fn current_shift_opening(
    pool: &SqlitePool,
    fiscal_number: &str,
) -> sqlx::Result<Option<ShiftOpening>> {
    let row: Option<(String, Option<String>)> = sqlx::query_as(
        // ordering-justified: `ux_fd_fn_lnd(fiscal_number, lnd)` is UNIQUE and the subquery
        // is scoped to one shift of one register, so `lnd` is unique here.
        "SELECT s.opened_by_cashier_id, \
                (SELECT fd.business_ts FROM fiscal_documents fd \
                  WHERE fd.shift_id = s.shift_id AND fd.doc_type = 'SHIFT_OPEN' \
                  ORDER BY fd.lnd ASC LIMIT 1) \
         FROM node_state ns JOIN shifts s ON s.shift_id = ns.current_shift_id \
         WHERE ns.fiscal_number = ?",
    )
    .bind(fiscal_number)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|(opened_by_cashier_id, opened_at)| ShiftOpening {
        opened_by_cashier_id,
        opened_at,
    }))
}

/// `hex` of a 16-byte BLOB column formatted as a hyphenated lowercase UUID — the form a
/// `{:?}` of an id newtype writes into `audit_log.entity_id` (`DocId(…)`).
macro_rules! hyphenated {
    ($col:literal) => {
        concat!(
            "lower(substr(hex(",
            $col,
            "),1,8)||'-'||substr(hex(",
            $col,
            "),9,4)||'-'||",
            "substr(hex(",
            $col,
            "),13,4)||'-'||substr(hex(",
            $col,
            "),17,4)||'-'||",
            "substr(hex(",
            $col,
            "),21,12))"
        )
    };
}

/// One page of the register's journal, newest first: every `audit_log` row whose entity is
/// the register itself, one of its documents, shifts or offline sessions (in either id
/// spelling the write path uses), or whose payload names the register's fiscal number.
/// `limit` is capped at [`MAX_LIST_LIMIT`].
pub async fn audit_page_for_register(
    pool: &SqlitePool,
    fiscal_number: &str,
    limit: u32,
    offset: u32,
) -> sqlx::Result<Vec<AuditEntry>> {
    let sql = concat!(
        "WITH ids(id) AS (",
        " SELECT ?1",
        " UNION SELECT lower(hex(document_id)) FROM fiscal_documents WHERE fiscal_number = ?1",
        " UNION SELECT 'DocId(' || ",
        hyphenated!("document_id"),
        " || ')' FROM fiscal_documents WHERE fiscal_number = ?1",
        " UNION SELECT lower(hex(shift_id)) FROM shifts WHERE fiscal_number = ?1",
        " UNION SELECT 'ShiftId(' || ",
        hyphenated!("shift_id"),
        " || ')' FROM shifts WHERE fiscal_number = ?1",
        " UNION SELECT lower(hex(offline_session_id)) FROM offline_sessions WHERE fiscal_number = ?1",
        ") ",
        "SELECT audit_id, entity_type, entity_id, event_type, severity, actor, ",
        "       event_payload_json, created_at ",
        "FROM audit_log ",
        "WHERE entity_id IN (SELECT id FROM ids) ",
        "   OR instr(coalesce(event_payload_json, ''), '\"' || ?1 || '\"') > 0 ",
        "ORDER BY audit_id DESC LIMIT ?2 OFFSET ?3"
    );
    #[allow(clippy::type_complexity)]
    let rows: Vec<(
        i64,
        String,
        String,
        String,
        String,
        Option<String>,
        Option<String>,
        String,
    )> = sqlx::query_as(sql)
        .bind(fiscal_number)
        .bind(i64::from(limit.min(MAX_LIST_LIMIT)))
        .bind(i64::from(offset))
        .fetch_all(pool)
        .await?;
    Ok(rows
        .into_iter()
        .map(
            |(
                audit_id,
                entity_type,
                entity_id,
                event_type,
                severity,
                actor,
                payload,
                created_at,
            )| {
                AuditEntry {
                    audit_id,
                    entity_type,
                    entity_id,
                    event_type,
                    severity: parse_severity(&severity),
                    actor,
                    event_payload_json: payload,
                    created_at,
                }
            },
        )
        .collect())
}

/// The CHECK constraint admits exactly the four values; anything else reads as `Critical`
/// (the loud side).
fn parse_severity(s: &str) -> Severity {
    match s {
        "INFO" => Severity::Info,
        "WARNING" => Severity::Warning,
        "ERROR" => Severity::Error,
        _ => Severity::Critical,
    }
}

/// A document issued offline that waits for manual reconciliation — the tax service did not
/// accept it, so it has to be issued again online.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldOfflineDocument {
    pub lnd: i64,
    pub offline_fiscal_no: i64,
    pub doc_type: String,
    pub business_ts: String,
    pub total_sum_kop: Option<i64>,
    /// The canonical payload the document was signed from (items, payments).
    pub payload_json: String,
}

/// Every `REQUIRES_MANUAL_RECONCILIATION` document of `fiscal_number` that carries an
/// offline number, by local number.
pub async fn held_offline_documents(
    pool: &SqlitePool,
    fiscal_number: &str,
) -> sqlx::Result<Vec<HeldOfflineDocument>> {
    let rows: Vec<(i64, i64, String, String, Option<i64>, String)> = sqlx::query_as(
        "SELECT lnd, offline_fiscal_no, doc_type, business_ts, total_sum_kop, payload_json \
         FROM fiscal_documents \
         WHERE fiscal_number = ? AND state = 'REQUIRES_MANUAL_RECONCILIATION' \
           AND offline_fiscal_no IS NOT NULL \
         ORDER BY lnd ASC",
    )
    .bind(fiscal_number)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(
            |(lnd, offline_fiscal_no, doc_type, business_ts, total_sum_kop, payload_json)| {
                HeldOfflineDocument {
                    lnd,
                    offline_fiscal_no,
                    doc_type,
                    business_ts,
                    total_sum_kop,
                    payload_json,
                }
            },
        )
        .collect())
}
