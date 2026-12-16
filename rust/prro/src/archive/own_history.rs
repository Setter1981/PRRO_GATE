//! The gateway's OWN documents as exchange records — the seed of the later slice "the
//! gateway's own history into the archive". No command uses it yet; the archive's oracle test
//! does (export a test run's ledger, import it, compare).
//!
//! [`ledger_documents`] reads a register's documents (with their signed bytes, their XML and
//! the tax service's answer) in local-number order — the chain's order; [`record_from_ledger`]
//! maps one to a record. The claims come from the LEDGER's columns (type, local number, Z
//! number, business time, fiscal number, offline code, total, hashes), so the import's
//! checks against the signed content are a real cross-check of the ledger, not a copy.
//!
//! Status, from the ledger's own issued predicate (`fiscal_documents::is_issued`):
//! * issued online (the tax service's number is stamped) → `ISSUED`, unless it awaits a
//!   person's ruling (`REQUIRES_MANUAL_RECONCILIATION`) → not settled;
//! * issued offline → `ISSUED` once delivered (`ACK`), `VOIDED` when the tax service refused
//!   it (`REJECTED`), not settled when it awaits a ruling, else `UNDELIVERED` (the import
//!   refuses such a file: the register is not ready to be archived);
//! * never issued, at rest (`REJECTED` / `ABORTED` / `CANCELLED` / ruled not accepted) and
//!   signed → `VOIDED`; still in flight → not settled; never signed → nothing to archive.
//!
//! Not covered yet (the later slice): streaming a large ledger (this reads one register at
//! once), requests for offline codes (the ledger keeps no copy of them: each one is a
//! counted gap in the chain), the anchor of an own-history file (its tip is a ledger
//! document: `import::Anchor::Ledger`).

use chrono::{DateTime, Utc};
use chrono_tz::Europe::Kiev;
use prro_archive_contract::{
    b64_encode, hex_lower, AnswerKind, Content, Header, Kind, Period, Producer, Record,
    ServerAnswer, Status, SCHEMA_VERSION,
};
use sqlx::SqlitePool;

use crate::db::repositories::fiscal_documents::is_issued;

/// The source program an own-history file names.
pub const OWN_SOURCE_PROGRAM: &str = "prro gateway";

/// One ledger document and its files.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct LedgerDocument {
    pub document_id: Vec<u8>,
    pub fiscal_number: String,
    pub lnd: i64,
    pub doc_type: String,
    pub state: String,
    pub business_ts: String,
    pub server_fiscal_no: Option<String>,
    pub offline_fiscal_no: Option<i64>,
    pub offline_dps_code: Option<String>,
    pub z_report_number: Option<i64>,
    pub total_sum_kop: Option<i64>,
    pub unsigned_xml_sha256: Option<Vec<u8>>,
    pub previous_hash: Option<Vec<u8>>,
    pub shift_id: Option<Vec<u8>>,
    pub offline_session_id: Option<Vec<u8>>,
    pub payload_xml: Option<Vec<u8>>,
    pub signed_xml: Option<Vec<u8>>,
    pub kvt1_raw: Option<Vec<u8>>,
}

/// A register's ledger documents, in local-number order. Read-only.
pub async fn ledger_documents(
    pool: &SqlitePool,
    fiscal_number: &str,
) -> sqlx::Result<Vec<LedgerDocument>> {
    sqlx::query_as(
        "SELECT d.document_id, d.fiscal_number, d.lnd, d.doc_type, d.state, d.business_ts, \
                NULLIF(d.server_fiscal_no, '') AS server_fiscal_no, d.offline_fiscal_no, \
                d.offline_dps_code, d.z_report_number, d.total_sum_kop, d.unsigned_xml_sha256, \
                d.previous_hash, d.shift_id, d.offline_session_id, \
                (SELECT content FROM document_files f \
                  WHERE f.document_id = d.document_id AND f.kind = 'PAYLOAD_XML') AS payload_xml, \
                (SELECT content FROM document_files f \
                  WHERE f.document_id = d.document_id AND f.kind = 'SIGNED_XML') AS signed_xml, \
                (SELECT content FROM document_files f \
                  WHERE f.document_id = d.document_id AND f.kind = 'KVT1_RAW') AS kvt1_raw \
         FROM fiscal_documents d WHERE d.fiscal_number = ? ORDER BY d.lnd",
    )
    .bind(fiscal_number)
    .fetch_all(pool)
    .await
}

/// What one ledger document becomes.
#[derive(Debug, Clone, PartialEq)]
pub enum Mapped {
    Record(Box<Record>),
    /// Never signed: nothing to archive.
    NothingSigned,
    /// In flight, or awaiting a person's ruling: the register is not ready to be archived.
    NotSettled(&'static str),
    /// A column the record needs cannot be read.
    Unreadable(&'static str),
}

/// The archive's kind for a ledger document type.
pub fn kind_of(doc_type: &str) -> Kind {
    match doc_type {
        "SHIFT_OPEN" => Kind::ShiftOpen,
        "SELL" => Kind::Sale,
        "RETURN" => Kind::Return,
        "SERVICE_IN" | "SERVICE_OUT" => Kind::Service,
        "CASH_ADVANCE_EPZ" => Kind::CashAdvance,
        "Z_REPORT" => Kind::ZReport,
        "OFFLINE_SESSION_BEGIN" => Kind::OfflineBegin,
        "OFFLINE_SESSION_END" => Kind::OfflineEnd,
        _ => Kind::Other,
    }
}

/// The status of a ledger document in `state`, or why it has none (module docs) — the one
/// rule: the export maps by it, and the import's ledger anchor accepts a VOIDED record of a
/// file ending in this gateway's own document only when its ledger row maps to VOIDED by it.
pub fn ledger_status(
    state: &str,
    offline_fiscal_no: Option<i64>,
    server_fiscal_no: Option<&str>,
) -> Result<Status, &'static str> {
    let issued = is_issued(state, offline_fiscal_no, server_fiscal_no);
    let ruling = state == "REQUIRES_MANUAL_RECONCILIATION";
    if issued {
        if ruling {
            return Err("issued, awaiting a ruling");
        }
        if offline_fiscal_no.is_none() || state == "ACK" {
            return Ok(Status::Issued);
        }
        if state == "REJECTED" {
            return Ok(Status::Voided);
        }
        return Ok(Status::Undelivered);
    }
    match state {
        "REJECTED" | "ABORTED" | "CANCELLED" | "REQUIRES_MANUAL_RECONCILIATION" => {
            Ok(Status::Voided)
        }
        _ => Err("in flight"),
    }
}

fn status_of(doc: &LedgerDocument) -> Result<Status, Mapped> {
    ledger_status(
        &doc.state,
        doc.offline_fiscal_no,
        doc.server_fiscal_no.as_deref(),
    )
    .map_err(Mapped::NotSettled)
}

fn hex32(bytes: &Option<Vec<u8>>) -> Option<String> {
    bytes
        .as_ref()
        .filter(|b| b.len() == 32)
        .map(|b| hex_lower(b.as_slice()))
}

/// Map one ledger document (module docs).
pub fn record_from_ledger(doc: &LedgerDocument) -> Mapped {
    if doc.payload_xml.is_none() && doc.signed_xml.is_none() {
        return Mapped::NothingSigned;
    }
    let status = match status_of(doc) {
        Ok(status) => status,
        Err(mapped) => return mapped,
    };
    let Ok(utc) = doc.business_ts.parse::<DateTime<Utc>>() else {
        return Mapped::Unreadable("business_ts");
    };
    let Some(content_sha256) = hex32(&doc.unsigned_xml_sha256) else {
        return Mapped::Unreadable("unsigned_xml_sha256");
    };
    let kind = kind_of(&doc.doc_type);
    let fiscal_id = match status {
        Status::Voided => None,
        Status::Issued | Status::Undelivered => doc
            .offline_dps_code
            .clone()
            .or_else(|| doc.server_fiscal_no.clone()),
    };
    let server_answer = match (&doc.kvt1_raw, &fiscal_id) {
        (Some(raw), _) if !raw.is_empty() => Some(ServerAnswer {
            kind: AnswerKind::SignedAnswer,
            data_b64: Some(b64_encode(raw)),
        }),
        (_, Some(_)) if status == Status::Issued => Some(ServerAnswer {
            kind: AnswerKind::FiscalNumberOnly,
            data_b64: None,
        }),
        _ => None,
    };
    let local_number = if kind == Kind::ShiftOpen {
        0
    } else {
        u64::try_from(doc.lnd).unwrap_or(0)
    };
    Mapped::Record(Box::new(Record {
        register_fn: doc.fiscal_number.clone(),
        kind,
        status,
        issued_at: utc
            .with_timezone(&Kiev)
            .format("%Y-%m-%dT%H:%M:%S")
            .to_string(),
        fiscal_id,
        issued_offline: doc.offline_dps_code.is_some(),
        offline_code: doc.offline_dps_code.clone(),
        local_number: Some(local_number),
        z_number: if kind == Kind::ZReport {
            doc.z_report_number.and_then(|z| u64::try_from(z).ok())
        } else {
            None
        },
        total_kop: if matches!(kind, Kind::Sale | Kind::Return) {
            doc.total_sum_kop
        } else {
            None
        },
        content: Content {
            signed_b64: doc.signed_xml.as_deref().map(b64_encode),
            xml_b64: doc.payload_xml.as_deref().map(b64_encode),
        },
        content_sha256,
        previous_hash: hex32(&doc.previous_hash),
        server_answer,
        shift_ref: doc.shift_id.as_deref().map(hex_lower),
        offline_session_ref: doc.offline_session_id.as_deref().map(hex_lower),
        source_record_id: Some(hex_lower(&doc.document_id)),
        extras: None,
    }))
}

/// The header of an own-history file of `records` (period, counts, anchor from the records).
pub fn own_history_header(register_fn: &str, records: &[Record], created_at: &str) -> Header {
    let mut counts = std::collections::BTreeMap::new();
    for r in records {
        *counts.entry(r.kind.as_str().to_string()).or_insert(0u64) += 1;
    }
    let first = records.iter().map(|r| &r.issued_at[..10]).min();
    let last = records.iter().map(|r| &r.issued_at[..10]).max();
    Header {
        schema_version: SCHEMA_VERSION.into(),
        producer: Producer {
            name: "prro own-history export".into(),
            version: env!("CARGO_PKG_VERSION").into(),
        },
        source_program: OWN_SOURCE_PROGRAM.into(),
        register_fn: register_fn.into(),
        period: Period {
            from: first.unwrap_or("1970-01-01").into(),
            to: last.unwrap_or("1970-01-01").into(),
        },
        anchor_content_sha256: records
            .iter()
            .rev()
            .find(|r| r.status != Status::Voided)
            .map(|r| r.content_sha256.clone()),
        counts,
        created_at: Some(created_at.into()),
    }
}
