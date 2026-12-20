//! The header an issued document was issued under (migration 056, PRRO_GATE-y1j.7; operator
//! 2026-12-20: the name and the address as at the moment of issue): the business's name, the
//! point's name and address, both tax numbers and the test mark — what the printed form's header
//! shows and the signed bytes do not carry.
//!
//! * [`canonical_text`] — THE writer of the stored format (`payload_json`): one JSON object,
//!   keys sorted, `{"address", "org_name", "point_name", "tax_number", "test_mode", "v": 1,
//!   "vat_number"}`, each value as the register stores it (`null` when unset). The 056 backfill
//!   builds the same object in SQL; its text need not be byte-equal — a second row with the same
//!   content is harmless (deduplication is an economy, not an invariant: a document reads its own
//!   row by id).
//! * [`pin_for_new_document_tx`] — in the transaction that mints a `fiscal_documents` row: the
//!   register's settings read in THAT transaction, the text built, the row inserted or found, its
//!   id returned for the row's `header_snapshot_id`. Plain SQLite reads and writes — no network,
//!   no crypto (invariant #1). Called by the two places that mint a document row:
//!   `stage_acquire` (every ingress document, the lazy offline-session BEGIN and the never-left
//!   re-issue included) and the drain's offline-session END. A minted document keeps its id for
//!   ever: nothing re-pins it.
//! * [`get`] — the print's read of a document's header.
//!
//! The tax letters are not part of it: the tax table is in the secure database, which neither
//! the main write transaction nor a main-database migration can read
//! (`print_view::FROM_CURRENT_SETTINGS`).

use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use thiserror::Error;

use crate::db::models::enums::FiscalMode;
use crate::db::tx::WriteTxConn;

/// The version the stored text carries (`"v"`).
pub const FORMAT_VERSION: i64 = 1;

/// A document's header, as the register's settings held it when the document was minted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocumentHeader {
    /// `fiscal_number_config.org_name` — row 1.
    pub org_name: Option<String>,
    /// `fiscal_number_config.point_name` — row 2.
    pub point_name: Option<String>,
    /// `fiscal_number_config.org_address` — row 3.
    pub address: Option<String>,
    /// `fiscal_number_config.vat_payer_inn` — row 4, `ПН`.
    pub vat_number: Option<String>,
    /// `fiscal_number_config.tax_number` — row 5, `ІД`.
    pub tax_number: String,
    /// `fiscal_number_config.fiscal_mode = 'test'` — the test mark.
    pub test_mode: bool,
}

/// A stored header and the register it belongs to (`document_header_snapshots.fn`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredHeader {
    pub fiscal_number: String,
    pub header: DocumentHeader,
}

#[derive(Debug, Error)]
pub enum HeaderSnapshotError {
    /// The register to pin for has no `fiscal_number_config` row.
    #[error("document_header_snapshots: no settings of register {0}")]
    NoRegister(String),
    /// The register's settings hold a mode that is neither `test` nor `prod`.
    #[error("document_header_snapshots: register {fiscal_number} has the mode {mode:?}")]
    UnknownMode { fiscal_number: String, mode: String },
    #[error("document_header_snapshots: no row {id}")]
    NotFound { id: i64 },
    /// A stored text that is not this format.
    #[error("document_header_snapshots: row {id} cannot be read: {detail}")]
    Unreadable { id: i64, detail: String },
    #[error("document_header_snapshots: database error: {0}")]
    Db(#[from] sqlx::Error),
}

/// The stored object. Its fields are declared in key order, so serde writes the keys sorted.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Stored {
    address: Option<String>,
    org_name: Option<String>,
    point_name: Option<String>,
    tax_number: String,
    test_mode: bool,
    v: i64,
    vat_number: Option<String>,
}

/// THE text of `header` — the only writer of the stored format.
pub fn canonical_text(header: &DocumentHeader) -> String {
    serde_json::to_string(&Stored {
        address: header.address.clone(),
        org_name: header.org_name.clone(),
        point_name: header.point_name.clone(),
        tax_number: header.tax_number.clone(),
        test_mode: header.test_mode,
        v: FORMAT_VERSION,
        vat_number: header.vat_number.clone(),
    })
    .expect("a struct of strings and a bool serialises")
}

/// Read a stored text (the Rust one or the 056 backfill's): version 1, no other key.
pub fn parse(text: &str) -> Result<DocumentHeader, String> {
    let s: Stored = serde_json::from_str(text).map_err(|e| e.to_string())?;
    if s.v != FORMAT_VERSION {
        return Err(format!("format version {} (this program reads 1)", s.v));
    }
    Ok(DocumentHeader {
        org_name: s.org_name,
        point_name: s.point_name,
        address: s.address,
        vat_number: s.vat_number,
        tax_number: s.tax_number,
        test_mode: s.test_mode,
    })
}

/// The register's header as its settings hold it now, read inside the caller's transaction.
pub async fn current_header_tx(
    tx: &mut WriteTxConn<'_>,
    fiscal_number: &str,
) -> Result<DocumentHeader, HeaderSnapshotError> {
    type Row = (
        String,
        Option<String>,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    let row: Option<Row> = sqlx::query_as(
        "SELECT tax_number, vat_payer_inn, fiscal_mode, org_name, point_name, org_address \
         FROM fiscal_number_config WHERE fiscal_number = ?",
    )
    .bind(fiscal_number)
    .fetch_optional(&mut **tx)
    .await?;
    let (tax_number, vat_number, mode, org_name, point_name, address) =
        row.ok_or_else(|| HeaderSnapshotError::NoRegister(fiscal_number.to_string()))?;
    let test_mode = match FiscalMode::from_sql_str(&mode) {
        Some(m) => m == FiscalMode::Test,
        None => {
            return Err(HeaderSnapshotError::UnknownMode {
                fiscal_number: fiscal_number.to_string(),
                mode,
            })
        }
    };
    Ok(DocumentHeader {
        org_name,
        point_name,
        address,
        vat_number,
        tax_number,
        test_mode,
    })
}

/// The id of the snapshot of `fiscal_number`'s CURRENT header — inserted, or found when the
/// register already has this text — for the document row the caller mints in this same
/// transaction. Both statements are keyed by the register: two registers of one shop with the
/// same header each get their own row.
pub async fn pin_for_new_document_tx(
    tx: &mut WriteTxConn<'_>,
    fiscal_number: &str,
) -> Result<i64, HeaderSnapshotError> {
    let header = current_header_tx(tx, fiscal_number).await?;
    let text = canonical_text(&header);
    sqlx::query("INSERT OR IGNORE INTO document_header_snapshots (fn, payload_json) VALUES (?, ?)")
        .bind(fiscal_number)
        .bind(&text)
        .execute(&mut **tx)
        .await?;
    let id: i64 = sqlx::query_scalar(
        "SELECT id FROM document_header_snapshots WHERE fn = ? AND payload_json = ?",
    )
    .bind(fiscal_number)
    .bind(&text)
    .fetch_one(&mut **tx)
    .await?;
    Ok(id)
}

/// The stored header `id` and its register.
pub async fn get(pool: &SqlitePool, id: i64) -> Result<StoredHeader, HeaderSnapshotError> {
    let row: Option<(String, String)> =
        sqlx::query_as("SELECT fn, payload_json FROM document_header_snapshots WHERE id = ?")
            .bind(id)
            .fetch_optional(pool)
            .await?;
    let (fiscal_number, text) = row.ok_or(HeaderSnapshotError::NotFound { id })?;
    let header = parse(&text).map_err(|detail| HeaderSnapshotError::Unreadable { id, detail })?;
    Ok(StoredHeader {
        fiscal_number,
        header,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header() -> DocumentHeader {
        DocumentHeader {
            org_name: Some("ТОВ «ВИГАДАНА»".into()),
            point_name: None,
            address: Some("м. Умовне, вул. \"Лапки\", 1".into()),
            vat_number: None,
            tax_number: "12345678".into(),
            test_mode: true,
        }
    }

    /// The stored format, byte for byte: keys sorted, unset values `null`, text as is.
    #[test]
    fn the_canonical_text_is_one_object_with_its_keys_sorted() {
        assert_eq!(
            canonical_text(&header()),
            r#"{"address":"м. Умовне, вул. \"Лапки\", 1","org_name":"ТОВ «ВИГАДАНА»","point_name":null,"tax_number":"12345678","test_mode":true,"v":1,"vat_number":null}"#
        );
        assert_eq!(parse(&canonical_text(&header())), Ok(header()));
    }

    #[test]
    fn a_text_of_another_version_or_with_another_key_is_not_read() {
        let other_version = canonical_text(&header()).replace("\"v\":1", "\"v\":2");
        assert!(parse(&other_version).unwrap_err().contains("version 2"));
        let extra = canonical_text(&header()).replace("\"v\":1", "\"v\":1,\"letters\":{}");
        assert!(parse(&extra).is_err());
        assert!(parse("not json").is_err());
    }
}
