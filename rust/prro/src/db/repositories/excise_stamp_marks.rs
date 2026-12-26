//! Repository for `excise_stamp_marks` (MAIN database, `migrations/055`): the ledger of excise
//! stamps sold and returned (operator decisions 2026-12-16), step S1 — record and observe only.
//!
//! - [`stamps_of_payload`] — the stamps a SALE / RETURN carries, read from its converted payload
//!   (`items[*].excise_stamps`) by the same rule the table's CHECK, the migration's backfill and
//!   the invariant scan apply in SQL ([`MARKABLE_STAMP_SQL`], [`PAYLOAD_STAMPS_JOIN`]);
//! - [`holding_mark_tx`] — the READ RULE: does anyone hold a stamp in a scope, and who;
//! - [`insert_marks_tx`] / [`count_document_marks_tx`] — a document's marks, in the transaction
//!   that mints it.
//!
//! Written and read only by `services::write_path::stage_acquire`, inside its one write
//! transaction (SQL only, invariant #1). Whether a mark counts follows its document's state
//! ([`document_mark_counts`]): nothing else writes here.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

use crate::db::models::enums::{DocState, DocType, FiscalMode};
use crate::db::models::ids::DocumentId;
use crate::db::repositories::fiscal_documents;
use crate::db::tx::WriteTxConn;
use crate::db::types::DbDocumentId;

/// The longest stamp the ledger keeps, in characters (the table's CHECK).
pub const MAX_STAMP_CHARS: usize = 64;

/// How much of a value from the request a ledger failure row quotes, in characters.
pub const QUOTE_CHARS: usize = 80;

/// The ledger's rule for a stamp it can keep, in SQL over a text value `s.value`: 1 to 64
/// characters, no NUL (SQLite's `length` stops at a NUL, so the NUL is looked for in the bytes),
/// no other control character (U+0001–U+001F, U+007F–U+009F — Rust's `char::is_control`). The
/// table's CHECK and the migration's backfill spell out the same expression; [`markable`] is the
/// same rule in Rust.
pub const MARKABLE_STAMP_SQL: &str = "length(s.value) BETWEEN 1 AND 64 \
     AND instr(CAST(s.value AS BLOB), x'00') = 0 \
     AND s.value NOT GLOB ('*[' || char(1) || '-' || char(31) || char(127) || '-' || char(159) || ']*')";

/// The stamps of a stored payload, as SQL: joined after `fiscal_documents fd`, the rows of `s`
/// with `s.type = 'text'` and [`MARKABLE_STAMP_SQL`] are the stamps [`stamps_of_payload`] keeps
/// (a payload that is not JSON, an `items` / `excise_stamps` that is not a list, a line that is
/// not an object yield no rows — never an error). The migration's backfill spells out the same
/// expression.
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
    /// A SALE: the stamp is sold.
    Sold,
    /// A RETURN: the stamp is given back.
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

/// Does a document's mark COUNT in the read rule (operator decisions 2026-12-16)?
///
/// - a `SOLD` mark counts while its sale [`holds`](fiscal_documents::holds) — cautious: a sale on
///   its way (`PREPARED` … `SENDING`, `ERROR_RETRYABLE`) already counts;
/// - a `RETURNED` mark counts only once its return is ISSUED
///   ([`is_issued`](fiscal_documents::is_issued), the lane discriminator `offline_fiscal_no`, the
///   online lane keyed on the server's fiscal number): a return still on its way, or one that ends
///   rejected / aborted / cancelled, gives nothing back — otherwise two sales could hold one stamp
///   with nothing recording the overlap;
/// - a document the operator ruled NOT ACCEPTED, online or offline (`ruled_not_accepted`,
///   `chain_superseded_at IS NOT NULL` — see
///   [`is_ruled_out`](fiscal_documents::is_ruled_out)) counts for nothing, sale or return, like
///   the `CANCELLED` successors of an offline ruling: it is rung again (operator decision
///   2026-12-16).
pub fn document_mark_counts(
    kind: DocumentMarkKind,
    state: DocState,
    offline_fiscal_no: Option<i64>,
    server_fiscal_no: Option<&str>,
    ruled_not_accepted: bool,
) -> bool {
    match kind {
        DocumentMarkKind::Sold => {
            fiscal_documents::holds(state, offline_fiscal_no.is_some(), ruled_not_accepted)
        }
        DocumentMarkKind::Returned => {
            fiscal_documents::is_issued(state.as_str(), offline_fiscal_no, server_fiscal_no)
                && !ruled_not_accepted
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

/// Can the ledger keep this stamp — [`MARKABLE_STAMP_SQL`] in Rust: 1 to [`MAX_STAMP_CHARS`]
/// characters (SQLite's `length` counts characters, as `chars` does), none of them a control
/// character (NUL included).
pub fn markable(stamp: &str) -> bool {
    let n = stamp.chars().count();
    (1..=MAX_STAMP_CHARS).contains(&n) && !stamp.chars().any(char::is_control)
}

/// At most `max` characters of `s`, an ellipsis marking the cut.
pub fn capped(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max).collect();
        out.push('…');
        out
    }
}

/// The excise stamps of a converted SALE / RETURN payload (`items[*].excise_stamps`), by the rule
/// [`PAYLOAD_STAMPS_JOIN`] applies in SQL. Pure parsing — never fails: what cannot be kept is
/// named in [`PayloadStamps::unreadable`] (the value quoted, at most [`QUOTE_CHARS`] characters)
/// and skipped (the caller records it; S1 refuses nothing).
pub fn stamps_of_payload(payload_json: &str) -> PayloadStamps {
    let mut out = PayloadStamps::default();
    let payload: Value = match serde_json::from_str(payload_json) {
        Ok(v) => v,
        Err(e) => {
            out.unreadable.push(format!(
                "the payload is not JSON: {}",
                capped(&e.to_string(), QUOTE_CHARS)
            ));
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
                    "line {line}: stamp {} is not text of 1 to {MAX_STAMP_CHARS} characters \
                     without control characters",
                    capped(&other.to_string(), QUOTE_CHARS)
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

/// A held stamp: how many holders it has, and the NEWEST counting `SOLD` / `SEEDED` mark — the
/// holder an observation names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldBy {
    pub mark_id: i64,
    /// How many receipts hold the stamp (≥ 1): S1 lets a resale through, so there may be more.
    pub holders: i64,
    /// The register that sold it (or that a history import seeded it for).
    pub fiscal_number: String,
    /// The holding document's local number, state, origin and business time; `None` for a
    /// `SEEDED` mark (no document).
    pub lnd: Option<i64>,
    pub state: Option<DocState>,
    pub offline_origin: bool,
    pub business_ts: Option<String>,
}

/// One mark of a stamp's history: `(mark_id, kind, fiscal_number, lnd, state, offline_fiscal_no,
/// server_fiscal_no, business_ts, ruled_not_accepted)` — the document's columns NULL (and the
/// ruling `false`) for a mark without one.
pub type MarkRow = (
    i64,
    String,
    String,
    Option<i64>,
    Option<String>,
    Option<i64>,
    Option<String>,
    Option<String>,
    bool,
);

/// A stamp's history in one scope, oldest first: an index search of `(scope, stamp)` on
/// `ix_esm_scope_stamp`, already in `mark_id` order (no sort), and a primary-key lookup of each
/// mark's document — never a walk of `fiscal_documents` or of the ledger. A stamp's history is a
/// handful of rows.
pub const STAMP_HISTORY_SQL: &str = "SELECT m.mark_id, m.kind, m.fiscal_number, d.lnd, d.state, \
            d.offline_fiscal_no, d.server_fiscal_no, d.business_ts, \
            d.chain_superseded_at IS NOT NULL \
     FROM excise_stamp_marks m \
     LEFT JOIN fiscal_documents d ON d.document_id = m.document_id \
     WHERE m.scope = ? AND m.stamp = ? \
     ORDER BY m.mark_id";

/// The READ RULE over a stamp's marks, OLDEST first: a mark that counts
/// ([`document_mark_counts`]; `RELEASED` / `SEEDED` always count) moves the number of holders —
/// `SOLD` / `SEEDED` add one, `RETURNED` / `RELEASED` take one away but never below none (a return
/// of a bottle sold before the ledger existed releases nothing, so it cannot pay in advance for a
/// later sale); a mark that does not count is skipped. Held iff a holder is left; the holder named
/// is the newest counting `SOLD` / `SEEDED` mark.
pub fn walk(rows: Vec<MarkRow>) -> sqlx::Result<Option<HeldBy>> {
    let mut holders: i64 = 0;
    let mut newest: Option<HeldBy> = None;
    for (
        mark_id,
        kind,
        fiscal_number,
        lnd,
        state,
        offline_fiscal_no,
        server_fiscal_no,
        ts,
        ruled,
    ) in rows
    {
        let document_kind = match kind.as_str() {
            "SEEDED" => {
                holders += 1;
                newest = Some(HeldBy {
                    mark_id,
                    holders: 0,
                    fiscal_number,
                    lnd: None,
                    state: None,
                    offline_origin: false,
                    business_ts: None,
                });
                continue;
            }
            "RELEASED" => {
                holders = (holders - 1).max(0);
                continue;
            }
            "SOLD" => DocumentMarkKind::Sold,
            "RETURNED" => DocumentMarkKind::Returned,
            other => {
                return Err(sqlx::Error::Decode(
                    format!("excise mark {mark_id}: kind {other:?}").into(),
                ))
            }
        };
        let doc_state = state
            .as_deref()
            .and_then(DocState::from_sql_str)
            .ok_or_else(|| {
                sqlx::Error::Decode(
                    format!("excise mark {mark_id}: its document's state {state:?}").into(),
                )
            })?;
        if !document_mark_counts(
            document_kind,
            doc_state,
            offline_fiscal_no,
            server_fiscal_no.as_deref(),
            ruled,
        ) {
            continue;
        }
        match document_kind {
            DocumentMarkKind::Sold => {
                holders += 1;
                newest = Some(HeldBy {
                    mark_id,
                    holders: 0,
                    fiscal_number,
                    lnd,
                    state: Some(doc_state),
                    offline_origin: offline_fiscal_no.is_some(),
                    business_ts: ts,
                });
            }
            DocumentMarkKind::Returned => holders = (holders - 1).max(0),
        }
    }
    Ok(newest
        .filter(|_| holders > 0)
        .map(|held| HeldBy { holders, ..held }))
}

/// Who holds `stamp` in `scope` ([`walk`] over [`STAMP_HISTORY_SQL`]), read inside the write
/// transaction.
pub async fn holding_mark_tx(
    tx: &mut WriteTxConn<'_>,
    scope: FiscalMode,
    stamp: &str,
) -> sqlx::Result<Option<HeldBy>> {
    let rows: Vec<MarkRow> = sqlx::query_as(STAMP_HISTORY_SQL)
        .bind(scope_of(scope))
        .bind(stamp)
        .fetch_all(&mut **tx)
        .await?;
    walk(rows)
}

/// Write `document_id`'s marks — one per distinct markable stamp of `stamps`, of `kind` — in the
/// caller's write transaction. `admitted_over`: for a sale, the holding mark each observed stamp
/// was let past. The stamps are de-duplicated and filtered by [`markable`] here, the scope and
/// kind are the CHECK's own literals, and `INSERT OR IGNORE` absorbs a mark already there — a mark
/// skipped all the same is found by [`count_document_marks_tx`]. Returns how many marks the
/// document should have.
pub async fn insert_marks_tx(
    tx: &mut WriteTxConn<'_>,
    scope: FiscalMode,
    fiscal_number: &str,
    document_id: DocumentId,
    kind: DocumentMarkKind,
    stamps: &[String],
    admitted_over: &BTreeMap<String, i64>,
) -> sqlx::Result<i64> {
    let mut seen = BTreeSet::new();
    for stamp in stamps {
        if !markable(stamp) || !seen.insert(stamp.as_str()) {
            continue;
        }
        let over = match kind {
            DocumentMarkKind::Sold => admitted_over.get(stamp).copied(),
            DocumentMarkKind::Returned => None,
        };
        sqlx::query(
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
        .await?;
    }
    Ok(seen.len() as i64)
}

/// How many marks `document_id` has (a search of the `(document_id, stamp)` unique index).
pub async fn count_document_marks_tx(
    tx: &mut WriteTxConn<'_>,
    document_id: DocumentId,
) -> sqlx::Result<i64> {
    sqlx::query_scalar("SELECT COUNT(*) FROM excise_stamp_marks WHERE document_id = ?")
        .bind(DbDocumentId(document_id))
        .fetch_one(&mut **tx)
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(mark_id: i64, kind: &str, state: &str, offline: bool, sfn: bool) -> MarkRow {
        (
            mark_id,
            kind.into(),
            "4000000001".into(),
            Some(mark_id),
            Some(state.into()),
            offline.then_some(mark_id),
            sfn.then(|| format!("SFN-{mark_id}")),
            Some("2026-12-16T10:00:00Z".into()),
            false,
        )
    }

    /// An issued online sale / return (`ACK`, the server's number stamped).
    fn sold(mark_id: i64) -> MarkRow {
        doc(mark_id, "SOLD", "ACK", false, true)
    }

    fn returned(mark_id: i64) -> MarkRow {
        doc(mark_id, "RETURNED", "ACK", false, true)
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
            None,
            false,
        )
    }

    /// `(holder named, holders)`.
    fn held(rows: Vec<MarkRow>) -> Option<(i64, i64)> {
        walk(rows).unwrap().map(|h| (h.mark_id, h.holders))
    }

    /// The read rule: holders counted over the stamp's marks, oldest first.
    #[test]
    fn holders_are_counted_over_the_marks_in_order() {
        assert_eq!(held(vec![]), None, "no mark: free");
        assert_eq!(held(vec![sold(1)]), Some((1, 1)));
        // Sale A, sale B (a resale S1 let through), one return: B still holds it.
        assert_eq!(held(vec![sold(1), sold(2), returned(3)]), Some((2, 1)));
        // A return before any sale releases nothing: the sale after it holds.
        assert_eq!(held(vec![returned(1), sold(2)]), Some((2, 1)));
        // Sale, return, sale: held by the second sale.
        assert_eq!(held(vec![sold(1), returned(2), sold(3)]), Some((3, 1)));
        // Sale, return: free.
        assert_eq!(held(vec![sold(1), returned(2)]), None);
        // Sale, an aborted sale, a return: free (the aborted one never held).
        assert_eq!(
            held(vec![
                sold(1),
                doc(2, "SOLD", "ABORTED", false, false),
                returned(3)
            ]),
            None
        );
        // Two sales, two returns: free.
        assert_eq!(held(vec![sold(1), sold(2), returned(3), returned(4)]), None);
        // Two sales, no return: two holders, the newest named.
        assert_eq!(held(vec![sold(1), sold(2)]), Some((2, 2)));
        // A return not yet issued (online, still SENDING) gives nothing back.
        assert_eq!(
            held(vec![sold(1), doc(2, "RETURNED", "SENDING", false, false)]),
            Some((1, 1))
        );
        // An offline sale in manual reconciliation holds — until the operator rules it not
        // accepted (`chain_superseded_at` set); a return so ruled gives nothing back.
        let rmr = |id: i64, kind: &str, ruled: bool| {
            let mut row = doc(id, kind, "REQUIRES_MANUAL_RECONCILIATION", true, false);
            row.8 = ruled;
            row
        };
        assert_eq!(held(vec![rmr(1, "SOLD", false)]), Some((1, 1)));
        assert_eq!(held(vec![rmr(1, "SOLD", true)]), None);
        assert_eq!(held(vec![sold(1), rmr(2, "RETURNED", false)]), None);
        assert_eq!(held(vec![sold(1), rmr(2, "RETURNED", true)]), Some((1, 1)));
        // RELEASED / SEEDED always count.
        assert_eq!(held(vec![sold(1), bare(2, "RELEASED")]), None);
        assert_eq!(held(vec![bare(1, "SEEDED")]), Some((1, 1)));
        assert_eq!(
            held(vec![bare(1, "RELEASED"), bare(2, "SEEDED")]),
            Some((2, 1))
        );
        // An unknown kind or state is an error, never a guess.
        assert!(walk(vec![bare(1, "LOST")]).is_err());
        assert!(walk(vec![doc(1, "SOLD", "NOPE", false, false)]).is_err());
        assert!(
            walk(vec![bare(1, "SOLD")]).is_err(),
            "a SOLD mark without its document"
        );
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

    /// A NUL or any other control character makes a stamp unkeepable (the CHECK refuses it).
    #[test]
    fn a_stamp_with_a_control_character_is_not_kept() {
        for bad in [
            "AB\u{0}CD",
            "AB\tCD",
            "AB\u{1f}CD",
            "AB\u{7f}CD",
            "AB\u{85}CD",
        ] {
            assert!(!markable(bad), "{bad:?}");
        }
        for good in ["ABCD000001", "Ж", "A B", "АБВГ123456"] {
            assert!(markable(good), "{good:?}");
        }
        let p = stamps_of_payload(
            r#"{"items":[{"excise_stamps":["AB\u0000CD","AB\tCD","ABCD000001"]}]}"#,
        );
        assert_eq!(p.stamps, ["ABCD000001"]);
        assert_eq!(p.unreadable.len(), 2, "{:?}", p.unreadable);
    }

    /// What a failure row quotes from the request is capped.
    #[test]
    fn a_quoted_value_is_capped() {
        assert_eq!(capped("abc", 3), "abc");
        assert_eq!(capped("abcd", 3), "abc…");
        assert_eq!(capped("ЖЖЖЖ", 2), "ЖЖ…");
        let p = stamps_of_payload(&format!(
            r#"{{"items":[{{"excise_stamps":["{}"]}}]}}"#,
            "X".repeat(500)
        ));
        assert_eq!(p.unreadable.len(), 1);
        assert!(
            p.unreadable[0].contains(&format!("\"{}…", "X".repeat(QUOTE_CHARS - 1))),
            "{:?}",
            p.unreadable
        );
        assert!(p.unreadable[0].chars().count() < 200, "{:?}", p.unreadable);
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
