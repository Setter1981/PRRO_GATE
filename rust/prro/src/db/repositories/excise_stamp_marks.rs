//! Repository for `excise_stamp_marks` (MAIN database, `migrations/055`): the ledger of excise
//! stamps sold and returned (operator decisions 2026-12-16), step S1 — record and observe only.
//!
//! - [`stamps_of_payload`] — the stamps a SALE / RETURN carries, read from its converted payload
//!   (`items[*].excise_stamps`) by the same rule the migration's backfill and the invariant scan
//!   apply in SQL ([`PAYLOAD_STAMPS_JOIN`]);
//! - [`holding_mark_tx`] — the READ RULE: who holds a stamp in a scope, if anyone;
//! - [`insert_marks_tx`] — a document's marks, in the transaction that mints it.
//!
//! Written and read only by `services::write_path::stage_acquire`, inside its one write
//! transaction (SQL only, invariant #1). Whether a mark still holds its stamp follows its
//! document's state ([`fiscal_documents::holds`]): nothing else writes here.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

use crate::db::models::enums::{DocState, DocType, FiscalMode};
use crate::db::models::ids::DocumentId;
use crate::db::repositories::fiscal_documents;
use crate::db::tx::WriteTxConn;
use crate::db::types::DbDocumentId;

/// The longest stamp the ledger keeps, in characters (the table's CHECK).
pub const MAX_STAMP_CHARS: usize = 64;

/// The markable stamps of a stored payload, as SQL: joined after `fiscal_documents fd`, the rows
/// of `s` with `s.type = 'text' AND length(s.value) BETWEEN 1 AND 64` are the stamps
/// [`stamps_of_payload`] reads (a payload that is not JSON, an `items` / `excise_stamps` that is
/// not a list, a line that is not an object yield no rows — never an error). The migration's
/// backfill spells out the same expression.
pub const PAYLOAD_STAMPS_JOIN: &str = "\
    JOIN json_each(CASE WHEN json_valid(fd.payload_json) THEN \
                       CASE WHEN json_type(fd.payload_json, '$.items') = 'array' \
                            THEN fd.payload_json END END, '$.items') AS it \
    JOIN json_each(CASE WHEN it.type = 'object' THEN \
                       CASE WHEN json_type(it.value, '$.excise_stamps') = 'array' \
                            THEN it.value END END, '$.excise_stamps') AS s";

/// The ledger's scope of a register's mode: test and production registers never see each
/// other's stamps. The literals are `fiscal_number_config.fiscal_mode`'s, mapped one by one.
pub fn scope_of(mode: FiscalMode) -> &'static str {
    match mode {
        FiscalMode::Test => "test",
        FiscalMode::Prod => "prod",
    }
}

/// The mark a document writes for each of its stamps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocumentMarkKind {
    /// A SALE: the stamp is sold (held while the sale holds).
    Sold,
    /// A RETURN: the stamp is given back (released while the return holds).
    Returned,
}

impl DocumentMarkKind {
    /// The kind a document of `doc_type` writes; `None` — it writes none.
    pub fn for_doc_type(doc_type: DocType) -> Option<Self> {
        match doc_type {
            DocType::Sell => Some(Self::Sold),
            DocType::Return => Some(Self::Returned),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sold => "SOLD",
            Self::Returned => "RETURNED",
        }
    }
}

/// The stamps of a payload: the distinct markable ones in the order given, and what could not be
/// read (empty — all of it was read).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PayloadStamps {
    pub stamps: Vec<String>,
    pub unreadable: Vec<String>,
}

/// Can this stamp be kept: text of 1 to [`MAX_STAMP_CHARS`] characters (SQLite's `length`
/// counts characters, as `chars` does).
fn markable(stamp: &str) -> bool {
    let n = stamp.chars().count();
    (1..=MAX_STAMP_CHARS).contains(&n)
}

/// The excise stamps of a converted SALE / RETURN payload (`items[*].excise_stamps`), by the rule
/// [`PAYLOAD_STAMPS_JOIN`] applies in SQL. Pure parsing — never fails: what cannot be read is
/// named in [`PayloadStamps::unreadable`] and skipped (the caller records it; S1 refuses nothing).
pub fn stamps_of_payload(payload_json: &str) -> PayloadStamps {
    let mut out = PayloadStamps::default();
    let payload: Value = match serde_json::from_str(payload_json) {
        Ok(v) => v,
        Err(e) => {
            out.unreadable.push(format!("the payload is not JSON: {e}"));
            return out;
        }
    };
    let Some(Value::Array(items)) = payload.get("items") else {
        return out;
    };
    let mut seen = BTreeSet::new();
    for (line, item) in items.iter().enumerate() {
        let Some(stamps) = item.get("excise_stamps") else {
            continue;
        };
        let Value::Array(stamps) = stamps else {
            out.unreadable
                .push(format!("line {line}: excise_stamps is not a list"));
            continue;
        };
        for stamp in stamps {
            match stamp {
                Value::String(s) if markable(s) => {
                    if seen.insert(s.clone()) {
                        out.stamps.push(s.clone());
                    }
                }
                other => out.unreadable.push(format!(
                    "line {line}: stamp {other} is not text of 1 to {MAX_STAMP_CHARS} characters"
                )),
            }
        }
    }
    out
}

/// The register's mode, read inside the write transaction (a primary-key lookup).
pub async fn register_mode_tx(
    tx: &mut WriteTxConn<'_>,
    fiscal_number: &str,
) -> sqlx::Result<FiscalMode> {
    let mode: String =
        sqlx::query_scalar("SELECT fiscal_mode FROM fiscal_number_config WHERE fiscal_number = ?")
            .bind(fiscal_number)
            .fetch_one(&mut **tx)
            .await?;
    FiscalMode::from_sql_str(&mode).ok_or_else(|| {
        sqlx::Error::Decode(format!("fiscal_number_config.fiscal_mode {mode:?}").into())
    })
}

/// Who holds a stamp: the mark that decides it and, for a document's mark, its document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldBy {
    pub mark_id: i64,
    /// The register that sold it (or that a history import seeded it for).
    pub fiscal_number: String,
    /// The holding document's local number, state, origin and business time; `None` for a
    /// `SEEDED` mark (no document).
    pub lnd: Option<i64>,
    pub state: Option<DocState>,
    pub offline_origin: bool,
    pub business_ts: Option<String>,
}

/// One row of a stamp's history, newest first: `(mark_id, kind, fiscal_number, lnd, state,
/// offline_fiscal_no, business_ts)` — the document's columns NULL for a mark without one.
type MarkRow = (
    i64,
    String,
    String,
    Option<i64>,
    Option<String>,
    Option<i64>,
    Option<String>,
);

/// The READ RULE over a stamp's marks, newest first: the first row that COUNTS decides —
/// `SOLD` / `SEEDED` → held by it, `RETURNED` / `RELEASED` → free. A `SOLD` / `RETURNED` row
/// counts only while its document holds ([`fiscal_documents::holds`]); `RELEASED` / `SEEDED`
/// always count. No row (or none that counts) → free.
fn decide(rows: Vec<MarkRow>) -> sqlx::Result<Option<HeldBy>> {
    for (mark_id, kind, fiscal_number, lnd, state, offline_fiscal_no, business_ts) in rows {
        match kind.as_str() {
            "RELEASED" => return Ok(None),
            "SEEDED" => {
                return Ok(Some(HeldBy {
                    mark_id,
                    fiscal_number,
                    lnd: None,
                    state: None,
                    offline_origin: false,
                    business_ts: None,
                }))
            }
            "SOLD" | "RETURNED" => {
                let state = state
                    .as_deref()
                    .and_then(DocState::from_sql_str)
                    .ok_or_else(|| {
                        sqlx::Error::Decode(
                            format!("excise mark {mark_id}: its document's state {state:?}").into(),
                        )
                    })?;
                let offline_origin = offline_fiscal_no.is_some();
                if !fiscal_documents::holds(state, offline_origin) {
                    continue;
                }
                if kind == "RETURNED" {
                    return Ok(None);
                }
                return Ok(Some(HeldBy {
                    mark_id,
                    fiscal_number,
                    lnd,
                    state: Some(state),
                    offline_origin,
                    business_ts,
                }));
            }
            other => {
                return Err(sqlx::Error::Decode(
                    format!("excise mark {mark_id}: kind {other:?}").into(),
                ))
            }
        }
    }
    Ok(None)
}

/// Who holds `stamp` in `scope` ([`decide`]), read inside the write transaction: an index probe
/// on `(scope, stamp)` (`ix_esm_scope_stamp`, newest first) plus a primary-key lookup of each
/// mark's document — never a walk of `fiscal_documents`.
pub async fn holding_mark_tx(
    tx: &mut WriteTxConn<'_>,
    scope: FiscalMode,
    stamp: &str,
) -> sqlx::Result<Option<HeldBy>> {
    let rows: Vec<MarkRow> = sqlx::query_as(
        "SELECT m.mark_id, m.kind, m.fiscal_number, d.lnd, d.state, d.offline_fiscal_no, \
                d.business_ts \
         FROM excise_stamp_marks m \
         LEFT JOIN fiscal_documents d ON d.document_id = m.document_id \
         WHERE m.scope = ? AND m.stamp = ? \
         ORDER BY m.mark_id DESC",
    )
    .bind(scope_of(scope))
    .bind(stamp)
    .fetch_all(&mut **tx)
    .await?;
    decide(rows)
}

/// Write `document_id`'s marks — one per distinct markable stamp of `stamps`, of `kind` — in the
/// caller's write transaction. `admitted_over`: for a sale, the holding mark each observed stamp
/// was let past. Error-free by construction for well-formed input: the stamps are de-duplicated
/// and length-filtered here, the scope and kind are the CHECK's own literals, and `INSERT OR
/// IGNORE` absorbs a mark already there. Returns the number of marks written.
pub async fn insert_marks_tx(
    tx: &mut WriteTxConn<'_>,
    scope: FiscalMode,
    fiscal_number: &str,
    document_id: DocumentId,
    kind: DocumentMarkKind,
    stamps: &[String],
    admitted_over: &BTreeMap<String, i64>,
) -> sqlx::Result<u64> {
    let mut seen = BTreeSet::new();
    let mut written = 0;
    for stamp in stamps {
        if !markable(stamp) || !seen.insert(stamp.as_str()) {
            continue;
        }
        let over = match kind {
            DocumentMarkKind::Sold => admitted_over.get(stamp).copied(),
            DocumentMarkKind::Returned => None,
        };
        written += sqlx::query(
            "INSERT OR IGNORE INTO excise_stamp_marks \
             (scope, stamp, kind, document_id, fiscal_number, admitted_over_mark_id) \
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(scope_of(scope))
        .bind(stamp)
        .bind(kind.as_str())
        .bind(DbDocumentId(document_id))
        .bind(fiscal_number)
        .bind(over)
        .execute(&mut **tx)
        .await?
        .rows_affected();
    }
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sold(mark_id: i64, state: &str, offline: bool) -> MarkRow {
        (
            mark_id,
            "SOLD".into(),
            "4000000001".into(),
            Some(mark_id),
            Some(state.into()),
            offline.then_some(mark_id),
            Some("2026-12-16T10:00:00Z".into()),
        )
    }

    fn returned(mark_id: i64, state: &str) -> MarkRow {
        let mut r = sold(mark_id, state, false);
        r.1 = "RETURNED".into();
        r
    }

    fn bare(mark_id: i64, kind: &str) -> MarkRow {
        (
            mark_id,
            kind.into(),
            "4000000001".into(),
            None,
            None,
            None,
            None,
        )
    }

    fn held_by(rows: Vec<MarkRow>) -> Option<i64> {
        decide(rows).unwrap().map(|h| h.mark_id)
    }

    /// The read rule: the newest row that COUNTS decides.
    #[test]
    fn the_first_row_that_counts_decides() {
        assert_eq!(held_by(vec![]), None, "no row: free");
        assert_eq!(held_by(vec![sold(1, "ACK", false)]), Some(1));
        // A newer aborted sale does not hide an older holding one …
        assert_eq!(
            held_by(vec![sold(2, "ABORTED", false), sold(1, "ACK", false)]),
            Some(1)
        );
        // … nor makes a freed stamp look held.
        assert_eq!(
            held_by(vec![
                sold(3, "ABORTED", false),
                returned(2, "ACK"),
                sold(1, "ACK", false)
            ]),
            None
        );
        // A return that never was one (aborted) releases nothing.
        assert_eq!(
            held_by(vec![returned(2, "ABORTED"), sold(1, "ACK", false)]),
            Some(1)
        );
        // A sale after the return holds again.
        assert_eq!(
            held_by(vec![
                sold(3, "ACK", false),
                returned(2, "ACK"),
                sold(1, "ACK", false)
            ]),
            Some(3)
        );
        // An offline-origin rejected sale holds, an online one does not.
        assert_eq!(held_by(vec![sold(1, "REJECTED", true)]), Some(1));
        assert_eq!(held_by(vec![sold(1, "REJECTED", false)]), None);
        // RELEASED / SEEDED always count.
        assert_eq!(
            held_by(vec![bare(2, "RELEASED"), sold(1, "ACK", false)]),
            None
        );
        assert_eq!(
            held_by(vec![bare(2, "SEEDED"), returned(1, "ACK")]),
            Some(2)
        );
        // An unknown kind or state is an error, never a guess.
        assert!(decide(vec![bare(1, "LOST")]).is_err());
        assert!(decide(vec![sold(1, "NOPE", false)]).is_err());
    }

    #[test]
    fn the_payload_stamps_are_read_once_each_and_what_cannot_be_read_is_named() {
        let p = stamps_of_payload(
            r#"{"items":[{"excise_stamps":["ABCD000001","ABCD000002","ABCD000001"]},
                         {"name":"bread"},
                         {"excise_stamps":["ABCD000002","ABCD000003"]}]}"#,
        );
        assert_eq!(p.stamps, ["ABCD000001", "ABCD000002", "ABCD000003"]);
        assert!(p.unreadable.is_empty(), "{:?}", p.unreadable);

        let long = "A".repeat(MAX_STAMP_CHARS + 1);
        let edge = "Ж".repeat(MAX_STAMP_CHARS);
        let p = stamps_of_payload(&format!(
            r#"{{"items":[{{"excise_stamps":["{long}","",7,"{edge}"]}},{{"excise_stamps":"ABCD000009"}}]}}"#
        ));
        assert_eq!(
            p.stamps,
            [edge],
            "64 characters is kept, whatever their bytes"
        );
        assert_eq!(p.unreadable.len(), 4, "{:?}", p.unreadable);

        let p = stamps_of_payload("not json");
        assert!(p.stamps.is_empty());
        assert_eq!(p.unreadable.len(), 1);
        assert_eq!(
            stamps_of_payload(r#"{"opening_sum_kop":0}"#),
            PayloadStamps::default()
        );
    }

    #[test]
    fn a_scope_is_the_registers_mode_literal() {
        assert_eq!(scope_of(FiscalMode::Test), FiscalMode::Test.as_str());
        assert_eq!(scope_of(FiscalMode::Prod), FiscalMode::Prod.as_str());
        assert_ne!(scope_of(FiscalMode::Test), scope_of(FiscalMode::Prod));
    }

    #[test]
    fn only_a_sale_and_a_return_write_marks() {
        assert_eq!(
            DocumentMarkKind::for_doc_type(DocType::Sell),
            Some(DocumentMarkKind::Sold)
        );
        assert_eq!(
            DocumentMarkKind::for_doc_type(DocType::Return),
            Some(DocumentMarkKind::Returned)
        );
        for t in [
            DocType::ShiftOpen,
            DocType::ShiftClose,
            DocType::ZReport,
            DocType::ServiceIn,
            DocType::ServiceOut,
            DocType::CashAdvanceEpz,
        ] {
            assert_eq!(DocumentMarkKind::for_doc_type(t), None, "{t:?}");
        }
        assert_eq!(DocumentMarkKind::Sold.as_str(), "SOLD");
        assert_eq!(DocumentMarkKind::Returned.as_str(), "RETURNED");
    }
}
