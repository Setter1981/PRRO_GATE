//! Read-only projections for the local admin page (`crate::admin_ui`) that the register
//! status ([`build_status`]) does not carry: who opened the shift and when, the register's
//! journal, and the documents the tax service did not accept.
//!
//! Pool-bound reads of the MAIN database only — no transaction, no write, no lease.
//!
//! [`build_status`]: crate::runtime::ingress::server::build_status

use sqlx::SqlitePool;

use super::audit_log::{AuditEntry, MAX_LIST_LIMIT};
use super::fiscal_documents::{
    issued_sql, never_owed_sql, ruled_out_sql, UNDECIDED_WITH_NUMBER_SQL,
    UNDELIVERED_OF_DEREGISTERED_SQL,
};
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

/// Whether the document a journal row names (`entity_id` — the lower-hex `document_id`, as
/// `kvt2_confirm` writes it) was issued offline. `None` — not a document id, or no such
/// document.
pub async fn document_issued_offline(
    pool: &SqlitePool,
    entity_id: &str,
) -> sqlx::Result<Option<bool>> {
    let bytes: Option<Vec<u8>> = (entity_id.len() == 32)
        .then(|| {
            (0..16)
                .map(|i| u8::from_str_radix(entity_id.get(i * 2..i * 2 + 2)?, 16).ok())
                .collect()
        })
        .flatten();
    let Some(document_id) = bytes else {
        return Ok(None);
    };
    sqlx::query_scalar::<_, bool>(
        "SELECT offline_fiscal_no IS NOT NULL FROM fiscal_documents WHERE document_id = ?",
    )
    .bind(document_id)
    .fetch_optional(pool)
    .await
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

/// SQL expression: the OFFLINE FISCAL NUMBER of the `fiscal_documents` row aliased `fd` — the
/// code the tax service issued (`offline_codes.dps_code` of the code the document consumed;
/// the copy stamped on the document, `offline_dps_code`, when the code row has none). NULL
/// for a document without one. Never `offline_fiscal_no`: that is our ordinal of the
/// consumed code, not a number anybody outside the gateway knows.
const OFFLINE_CODE_SQL: &str = "COALESCE((SELECT oc.dps_code FROM offline_codes oc \
       WHERE oc.consumed_by_document_id = fd.document_id AND oc.dps_code IS NOT NULL LIMIT 1), \
     fd.offline_dps_code)";

/// A document issued offline that the tax service will not register — it has to be issued
/// again online: either held for manual reconciliation (the tax service did not accept it),
/// or CANCELLED by the operator's `NotAcceptedOffline` ruling together with such a held
/// document (the later offline documents of the same offline session — the customer holds
/// those receipts too).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldOfflineDocument {
    pub document_id: Vec<u8>,
    pub lnd: i64,
    /// The offline fiscal number (the tax service's code); `None` when unknown.
    pub offline_code: Option<String>,
    pub doc_type: String,
    pub business_ts: String,
    pub total_sum_kop: Option<i64>,
    /// The canonical payload the document was signed from (items, payments).
    pub payload_json: String,
    /// `true` — cancelled together with a rejected one; `false` — itself not accepted.
    pub cancelled_with_rejected: bool,
}

/// Every offline-issued document of `fiscal_number` the tax service will not register, by
/// local number: `REQUIRES_MANUAL_RECONCILIATION` with an offline number, and the
/// `CANCELLED` cohort of a `NotAcceptedOffline` ruling. The cohort is identified exactly as
/// the ruling made it (`delivery_reservation::offline_cohort_cleanup`): a `CANCELLED`
/// offline-issued document of the SAME offline session at a HIGHER local number than a
/// document the ruling took out (`fiscal_documents::is_ruled_out`; one ruled out ONLINE is of no
/// offline session).
///
/// NOT listed: a document in manual reconciliation that nobody ruled on and that has a tax-service
/// number (`fiscal_documents::UNDECIDED_WITH_NUMBER_SQL`) — the tax service answered its send and may
/// hold it, so issued again it would be a second receipt. It waits for a person.
pub async fn held_offline_documents(
    pool: &SqlitePool,
    fiscal_number: &str,
) -> sqlx::Result<Vec<HeldOfflineDocument>> {
    let sql = format!(
        "SELECT fd.document_id, fd.lnd, {OFFLINE_CODE_SQL}, fd.doc_type, fd.business_ts, \
                fd.total_sum_kop, fd.payload_json, fd.state = 'CANCELLED' \
         FROM fiscal_documents fd \
         WHERE fd.fiscal_number = ?1 AND fd.offline_fiscal_no IS NOT NULL \
           AND ((fd.state = 'REQUIRES_MANUAL_RECONCILIATION' \
                 AND NOT {UNDECIDED_WITH_NUMBER_SQL}) \
                OR (fd.state = 'CANCELLED' AND EXISTS ( \
                      SELECT 1 FROM fiscal_documents h \
                       WHERE h.fiscal_number = fd.fiscal_number \
                         AND h.offline_session_id = fd.offline_session_id \
                         AND {held_ruled_out} \
                         AND h.lnd < fd.lnd))) \
         ORDER BY fd.lnd ASC",
        held_ruled_out = ruled_out_sql!("h."),
    );
    #[allow(clippy::type_complexity)]
    let rows: Vec<(
        Vec<u8>,
        i64,
        Option<String>,
        String,
        String,
        Option<i64>,
        String,
        bool,
    )> = sqlx::query_as(&sql)
        .bind(fiscal_number)
        .fetch_all(pool)
        .await?;
    Ok(rows
        .into_iter()
        .map(
            |(document_id, lnd, offline_code, doc_type, business_ts, total, payload, cancelled)| {
                HeldOfflineDocument {
                    document_id,
                    lnd,
                    offline_code,
                    doc_type,
                    business_ts,
                    total_sum_kop: total,
                    payload_json: payload,
                    cancelled_with_rejected: cancelled,
                }
            },
        )
        .collect())
}

/// One shift of a register, as the shifts list shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShiftSummary {
    pub shift_id: [u8; 16],
    pub state: String,
    pub opened_by_cashier_id: String,
    /// `None` = closed by the cashier who opened it (or not closed).
    pub closed_by_cashier_id: Option<String>,
    /// `business_ts` of the shift's SHIFT_OPEN document.
    pub opened_at: Option<String>,
    /// `business_ts` of the shift's Z report, else `shifts.closed_at`.
    pub closed_at: Option<String>,
    /// The number of the shift's Z report. A dead Z (refused, aborted, or taken out of the chain by
    /// a "not accepted" ruling) did not close the shift and does not hold its number: neither its
    /// number nor its time is the shift's.
    pub z_report_number: Option<i64>,
    /// Closing cash for a CLOSED shift (written at the close edge); the opening anchor
    /// otherwise (`cash_ledger`).
    pub cash_balance_kop: i64,
    /// `CARRY` / `RESET` — the mode the shift was opened in (`shifts.opening_cash_mode`,
    /// migration 052; written once, at the shift open).
    pub opening_cash_mode: String,
}

type ShiftRow = (
    Vec<u8>,
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<i64>,
    i64,
    String,
);

// ordering-justified: each `ORDER BY fd.lnd … LIMIT 1` subquery is scoped to ONE shift
// (`fd.shift_id = s.shift_id`), and a shift belongs to one register, so `lnd` is unique
// within it by `ux_fd_fn_lnd(fiscal_number, lnd)` — no tie is possible.
//
// A Z that is not dead: the complement of what `ux_fd_fn_zrn` leaves out (migrations 050 / 057),
// `ABORTED` with it.
const SHIFT_SELECT: &str = concat!(
    "SELECT s.shift_id, s.state, s.opened_by_cashier_id, s.closed_by_cashier_id, \
        (SELECT fd.business_ts FROM fiscal_documents fd WHERE fd.shift_id = s.shift_id \
           AND fd.doc_type = 'SHIFT_OPEN' ORDER BY fd.lnd ASC LIMIT 1), \
        COALESCE((SELECT fd.business_ts FROM fiscal_documents fd WHERE fd.shift_id = s.shift_id \
           AND fd.doc_type = 'Z_REPORT' \
           AND fd.state NOT IN ('REJECTED','ABORTED','CANCELLED') AND NOT ",
    ruled_out_sql!("fd."),
    " ORDER BY fd.lnd DESC LIMIT 1), s.closed_at), \
        (SELECT fd.z_report_number FROM fiscal_documents fd WHERE fd.shift_id = s.shift_id \
           AND fd.doc_type = 'Z_REPORT' \
           AND fd.state NOT IN ('REJECTED','ABORTED','CANCELLED') AND NOT ",
    ruled_out_sql!("fd."),
    " ORDER BY fd.lnd DESC LIMIT 1), \
        s.cash_balance_kop, s.opening_cash_mode \
     FROM shifts s"
);

fn shift_from_row(r: ShiftRow) -> Option<ShiftSummary> {
    Some(ShiftSummary {
        shift_id: r.0.as_slice().try_into().ok()?,
        state: r.1,
        opened_by_cashier_id: r.2,
        closed_by_cashier_id: r.3,
        opened_at: r.4,
        closed_at: r.5,
        z_report_number: r.6,
        cash_balance_kop: r.7,
        opening_cash_mode: r.8,
    })
}

/// A page of the register's shifts, newest first (`rowid` — `shifts.serial` is never written).
pub async fn shifts_page(
    pool: &SqlitePool,
    fiscal_number: &str,
    limit: u32,
    offset: u32,
) -> sqlx::Result<Vec<ShiftSummary>> {
    let sql =
        format!("{SHIFT_SELECT} WHERE s.fiscal_number = ? ORDER BY s.rowid DESC LIMIT ? OFFSET ?");
    let rows: Vec<ShiftRow> = sqlx::query_as(&sql)
        .bind(fiscal_number)
        .bind(i64::from(limit.min(MAX_LIST_LIMIT)))
        .bind(i64::from(offset))
        .fetch_all(pool)
        .await?;
    Ok(rows.into_iter().filter_map(shift_from_row).collect())
}

/// One shift of `fiscal_number`.
pub async fn shift(
    pool: &SqlitePool,
    fiscal_number: &str,
    shift_id: &[u8; 16],
) -> sqlx::Result<Option<ShiftSummary>> {
    let sql = format!("{SHIFT_SELECT} WHERE s.fiscal_number = ? AND s.shift_id = ?");
    let row: Option<ShiftRow> = sqlx::query_as(&sql)
        .bind(fiscal_number)
        .bind(&shift_id[..])
        .fetch_optional(pool)
        .await?;
    Ok(row.and_then(shift_from_row))
}

/// A fiscal document as the shift and receipt pages show it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocumentView {
    pub document_id: [u8; 16],
    pub lnd: i64,
    pub doc_type: String,
    pub state: String,
    /// A person ruled the document "not accepted" (`fiscal_documents::is_ruled_out`): nobody is
    /// waited for.
    pub ruled_out: bool,
    /// Not delivered, and never will be: the tax service no longer holds the register
    /// (`fiscal_documents::UNDELIVERED_OF_DEREGISTERED_SQL`).
    pub undelivered_for_good: bool,
    pub business_ts: String,
    pub total_sum_kop: Option<i64>,
    /// The tax service's fiscal number (online, or once an offline document is delivered).
    pub server_fiscal_no: Option<String>,
    /// The offline fiscal number (the tax service's code) of an offline-issued document.
    pub offline_code: Option<String>,
    /// Issued offline (it consumed an offline code).
    pub offline_origin: bool,
    pub payload_json: String,
    pub signing_config_snapshot_id: Option<i64>,
    pub shift_id: Option<Vec<u8>>,
    pub signed_by_cashier_id: Option<String>,
    /// SHA-256 of this document's own unsigned XML (32 bytes) — the offline control number a
    /// printed offline receipt carries and the check link's `mac` (receipt printing).
    pub unsigned_xml_sha256: Option<Vec<u8>>,
    /// The Z report's number (`None` for every other kind).
    pub z_report_number: Option<i64>,
    /// The header the document was issued under (`document_header_snapshots`, migration 056).
    pub header_snapshot_id: Option<i64>,
}

/// By column name: one column more than sqlx reads into a tuple.
#[derive(sqlx::FromRow)]
struct DocRow {
    document_id: Vec<u8>,
    lnd: i64,
    doc_type: String,
    state: String,
    ruled_out: bool,
    undelivered_for_good: bool,
    business_ts: String,
    total_sum_kop: Option<i64>,
    server_no: Option<String>,
    offline_code: Option<String>,
    offline_origin: bool,
    payload_json: String,
    signing_config_snapshot_id: Option<i64>,
    shift_id: Option<Vec<u8>>,
    signed_by_cashier_id: Option<String>,
    unsigned_xml_sha256: Option<Vec<u8>>,
    z_report_number: Option<i64>,
    header_snapshot_id: Option<i64>,
}

fn doc_select() -> String {
    format!(
        "SELECT fd.document_id, fd.lnd, fd.doc_type, fd.state, {ruled_out} AS ruled_out, \
                EXISTS (SELECT 1 FROM fiscal_documents \
                        WHERE document_id = fd.document_id \
                          AND {UNDELIVERED_OF_DEREGISTERED_SQL}) AS undelivered_for_good, \
                fd.business_ts, fd.total_sum_kop, \
                NULLIF(fd.server_fiscal_no, '') AS server_no, {OFFLINE_CODE_SQL} AS offline_code, \
                fd.offline_fiscal_no IS NOT NULL AS offline_origin, fd.payload_json, \
                fd.signing_config_snapshot_id, fd.shift_id, fd.signed_by_cashier_id, \
                fd.unsigned_xml_sha256, fd.z_report_number, fd.header_snapshot_id \
         FROM fiscal_documents fd",
        ruled_out = ruled_out_sql!("fd."),
    )
}

fn doc_from_row(r: DocRow) -> Option<DocumentView> {
    Some(DocumentView {
        document_id: r.document_id.as_slice().try_into().ok()?,
        lnd: r.lnd,
        doc_type: r.doc_type,
        state: r.state,
        ruled_out: r.ruled_out,
        undelivered_for_good: r.undelivered_for_good,
        business_ts: r.business_ts,
        total_sum_kop: r.total_sum_kop,
        server_fiscal_no: r.server_no,
        offline_code: r.offline_code,
        offline_origin: r.offline_origin,
        payload_json: r.payload_json,
        signing_config_snapshot_id: r.signing_config_snapshot_id,
        shift_id: r.shift_id,
        signed_by_cashier_id: r.signed_by_cashier_id,
        unsigned_xml_sha256: r.unsigned_xml_sha256,
        z_report_number: r.z_report_number,
        header_snapshot_id: r.header_snapshot_id,
    })
}

/// Every document of one shift, by local number.
pub async fn shift_documents(
    pool: &SqlitePool,
    fiscal_number: &str,
    shift_id: &[u8; 16],
) -> sqlx::Result<Vec<DocumentView>> {
    let sql = format!(
        "{} WHERE fd.fiscal_number = ? AND fd.shift_id = ? ORDER BY fd.lnd ASC",
        doc_select()
    );
    let rows: Vec<DocRow> = sqlx::query_as(&sql)
        .bind(fiscal_number)
        .bind(&shift_id[..])
        .fetch_all(pool)
        .await?;
    Ok(rows.into_iter().filter_map(doc_from_row).collect())
}

/// One document of `fiscal_number`, by id.
pub async fn document(
    pool: &SqlitePool,
    fiscal_number: &str,
    document_id: &[u8; 16],
) -> sqlx::Result<Option<DocumentView>> {
    let sql = format!(
        "{} WHERE fd.fiscal_number = ? AND fd.document_id = ?",
        doc_select()
    );
    let row: Option<DocRow> = sqlx::query_as(&sql)
        .bind(fiscal_number)
        .bind(&document_id[..])
        .fetch_optional(pool)
        .await?;
    Ok(row.and_then(doc_from_row))
}

/// The kinds of the files stored for a document of `fiscal_number` (`document_files.kind`:
/// `PAYLOAD_XML`, `SIGNED_XML`, `KVT1_RAW`, …), sorted.
pub async fn document_file_kinds(
    pool: &SqlitePool,
    fiscal_number: &str,
    document_id: &[u8; 16],
) -> sqlx::Result<Vec<String>> {
    sqlx::query_scalar(
        "SELECT df.kind FROM document_files df \
         JOIN fiscal_documents fd ON fd.document_id = df.document_id \
         WHERE fd.fiscal_number = ? AND df.document_id = ? ORDER BY df.kind",
    )
    .bind(fiscal_number)
    .bind(&document_id[..])
    .fetch_all(pool)
    .await
}

/// One stored file (`kind`) of a document of `fiscal_number`, if held.
pub async fn document_file(
    pool: &SqlitePool,
    fiscal_number: &str,
    document_id: &[u8; 16],
    kind: &str,
) -> sqlx::Result<Option<Vec<u8>>> {
    sqlx::query_scalar(
        "SELECT df.content FROM document_files df \
         JOIN fiscal_documents fd ON fd.document_id = df.document_id \
         WHERE fd.fiscal_number = ? AND df.document_id = ? AND df.kind = ?",
    )
    .bind(fiscal_number)
    .bind(&document_id[..])
    .bind(kind)
    .fetch_optional(pool)
    .await
}

/// One document of `fiscal_number`, by local number.
pub async fn document_by_lnd(
    pool: &SqlitePool,
    fiscal_number: &str,
    lnd: i64,
) -> sqlx::Result<Option<DocumentView>> {
    let sql = format!("{} WHERE fd.fiscal_number = ? AND fd.lnd = ?", doc_select());
    let row: Option<DocRow> = sqlx::query_as(&sql)
        .bind(fiscal_number)
        .bind(lnd)
        .fetch_optional(pool)
        .await?;
    Ok(row.and_then(doc_from_row))
}

/// The document `fd` is a receipt a customer may bring back: issued (`fiscal_documents::is_issued`,
/// wherever its delivery stands) and not dead since — not ruled out by a person, not never owed
/// (the table at `fiscal_documents::is_ruled_out`). One in manual reconciliation nobody ruled on
/// yet is issued, so it counts.
const ISSUED_AND_NOT_DEAD: &str = concat!(
    issued_sql!("fd."),
    " AND NOT ",
    ruled_out_sql!("fd."),
    " AND NOT ",
    never_owed_sql!("fd.")
);

/// An issued sale ([`ISSUED_AND_NOT_DEAD`]) of `fiscal_number` by the number printed on
/// it: the tax service's fiscal number, or — issued offline — its offline code. The cash
/// console's "return by receipt number" looks the original up with it.
pub async fn issued_sale_by_number(
    pool: &SqlitePool,
    fiscal_number: &str,
    number: &str,
) -> sqlx::Result<Option<DocumentView>> {
    // ordering-justified: `ux_fd_fn_lnd(fiscal_number, lnd)` is UNIQUE and this query is
    // scoped to a single `fiscal_number`, so `lnd` breaks every tie (the latest sale wins
    // should a number ever match two documents).
    let sql = format!(
        "{} WHERE fd.fiscal_number = ?1 AND fd.doc_type = 'SELL' \
           AND {ISSUED_AND_NOT_DEAD} \
           AND (NULLIF(fd.server_fiscal_no, '') = ?2 OR {OFFLINE_CODE_SQL} = ?2) \
         ORDER BY fd.lnd DESC LIMIT 1",
        doc_select()
    );
    let row: Option<DocRow> = sqlx::query_as(&sql)
        .bind(fiscal_number)
        .bind(number)
        .fetch_optional(pool)
        .await?;
    Ok(row.and_then(doc_from_row))
}

/// A document of `fiscal_number` of ANY kind and in ANY state by the number printed on it: the
/// tax service's fiscal number, or — issued offline — its offline code (the same match as
/// [`issued_sale_by_number`]). Receipt printing looks a reprint up with it and decides itself
/// whether the document is printable.
pub async fn document_by_printed_number(
    pool: &SqlitePool,
    fiscal_number: &str,
    number: &str,
) -> sqlx::Result<Option<DocumentView>> {
    // ordering-justified: `ux_fd_fn_lnd(fiscal_number, lnd)` is UNIQUE and this query is
    // scoped to a single `fiscal_number`, so `lnd` breaks every tie (the latest document wins
    // should a number ever match two).
    let sql = format!(
        "{} WHERE fd.fiscal_number = ?1 \
           AND (NULLIF(fd.server_fiscal_no, '') = ?2 OR {OFFLINE_CODE_SQL} = ?2) \
         ORDER BY fd.lnd DESC LIMIT 1",
        doc_select()
    );
    let row: Option<DocRow> = sqlx::query_as(&sql)
        .bind(fiscal_number)
        .bind(number)
        .fetch_optional(pool)
        .await?;
    Ok(row.and_then(doc_from_row))
}

/// The stored payloads of the latest issued sales ([`ISSUED_AND_NOT_DEAD`]) of `fiscal_number`,
/// newest first — the cash console suggests the goods sold recently from them.
pub async fn recent_sale_payloads(
    pool: &SqlitePool,
    fiscal_number: &str,
    limit: i64,
) -> sqlx::Result<Vec<String>> {
    sqlx::query_scalar(&format!(
        "SELECT fd.payload_json FROM fiscal_documents fd \
         WHERE fd.fiscal_number = ? AND fd.doc_type = 'SELL' AND {ISSUED_AND_NOT_DEAD} \
         ORDER BY fd.lnd DESC LIMIT ?",
    ))
    .bind(fiscal_number)
    .bind(limit)
    .fetch_all(pool)
    .await
}
