//! Receipt printing, slice A — the print block: the printable form handed to the register
//! software (1C).
//!
//! ONE mapping from a document view ([`print_view`]) to a [`PrintBlock`] — [`block`], reached
//! only through [`build`] — serves every place that hands a printable form out: the answer to
//! `POST /v1/ingress/:source?print=1` (the first answer and every replay of the same key) and
//! the reprint route `GET /v1/print/:fn` (`runtime/ingress/server.rs`). The three cannot drift.
//!
//! **Posture: read-only**, exactly `print_view`'s: pool reads of committed rows, never inside a
//! write transaction, no network, no crypto; plus one read of a Z's stored unsigned XML
//! ([`z_report_xml`]). Nothing is stored: a block is computed from the ledger each time it is
//! asked for, so a replay a day later prints what the first answer printed.

use chrono::{DateTime, NaiveDate, Utc};
use prro_print::{
    layout, link_for, qr_after_line, render_text, Document, LayoutError, LocalDateTime, PrintItem,
    Stamp, Width,
};
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

use crate::db::models::ids::DocumentId;
use crate::db::repositories::document_files::{self, DocumentFileKind};
use crate::db::repositories::register_views;
use crate::services::print_view::{self, PrintViewError, RegisterPrint, Selector};

/// The block's own schema number (the `schema` field).
pub const PRINT_BLOCK_SCHEMA: u32 = 1;

/// The printable form of one document or report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrintBlock {
    /// [`PRINT_BLOCK_SCHEMA`].
    pub schema: u32,
    /// `SALE`, `RETURN`, `SERVICE_IN`, `SERVICE_OUT`, `CASH_ADVANCE`, `Z_REPORT`, `X_REPORT`,
    /// `PERIOD_REPORT`, `SHIFT_OPEN`, `OFFLINE_BEGIN`, `OFFLINE_END`.
    pub kind: String,
    /// Characters per line of [`lines`](Self::lines).
    pub width_chars: u16,
    /// The rendered text (`prro_print::render_text`): every line exactly `width_chars` long.
    pub lines: Vec<String>,
    /// How many of `lines` precede the QR code; `null` when the document carries none.
    pub qr_after_line: Option<usize>,
    /// The structured form (`prro_print::layout`), for a caller that prints bold / centred
    /// text and the QR itself.
    pub items: Vec<PrintItem>,
    /// The tax service's check link (the QR content); `null` for a document without a QR.
    pub check_link: Option<String>,
    /// The number printed on the document — online: the tax service's fiscal number; issued
    /// offline: its offline fiscal number. `null` for an X / period report (not numbered).
    pub fiscal_id: Option<String>,
    /// `true` when the document was issued offline.
    pub issued_offline: bool,
    /// Lower-case hex SHA-256 of the document's own unsigned XML; `null` when not held / for a
    /// report that is not a stored document.
    pub doc_hash: Option<String>,
    /// The time printed on it — Kyiv wall-clock time, the signed `<TS>` (for an X / period
    /// report: when it was built), ISO-8601 `YYYY-MM-DDTHH:MM:SS` WITHOUT an offset: the
    /// document holds the local time only, and one hour a year (the autumn clock change) the
    /// offset would be a guess.
    pub issued_at: String,
}

/// A Z report's figures in machine-readable form, beside its block in the reprint route's
/// answer — for a reader that compares Z reports instead of printing them (the parallel run's
/// shift reconciliation, `windows/webcheck-mirror` `reconcile`). Read-only, like the block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ZReportFigures {
    /// The Z's stored unsigned XML ([`z_report_xml`]; the ingress answer's `report_xml`): its
    /// `<TXS>`, `<M>`, `<IO>`, `<NC>`, `<EPZ>` rows in kopecks, as signed. `null` when none is
    /// stored.
    pub report_xml: Option<String>,
    /// The closing drawer of the Z's shift; `null` until the shift is `CLOSED`.
    pub cash_in_safe_kop: Option<i64>,
    /// `CARRY` / `RESET` — the mode the Z's shift was opened in (migration 052); `null` when
    /// the Z names no shift.
    pub opening_cash_mode: Option<String>,
}

/// The [`ZReportFigures`] of the Z report of `fiscal_number` printed under `number` (its
/// [`PrintBlock::fiscal_id`]); `Ok(None)` when that number is not a Z report's. Pool reads only.
pub async fn z_report_figures(
    main: &SqlitePool,
    fiscal_number: &str,
    number: &str,
) -> Result<Option<ZReportFigures>, PrintViewError> {
    let unreadable = |e: String| PrintViewError::Unreadable(e);
    let found = register_views::document_by_printed_number(main, fiscal_number, number.trim())
        .await
        .map_err(|e| unreadable(e.to_string()))?;
    let Some(d) = found.filter(|d| d.doc_type == "Z_REPORT") else {
        return Ok(None);
    };
    let report_xml = z_report_xml(main, d.document_id)
        .await
        .map_err(unreadable)?;
    let drawer = print_view::shift_drawer(main, fiscal_number, &d).await?;
    Ok(Some(ZReportFigures {
        report_xml,
        cash_in_safe_kop: drawer.as_ref().and_then(|s| s.closing_cash_kop),
        opening_cash_mode: drawer.map(|s| s.opening_cash_mode),
    }))
}

/// What to print.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrintSource {
    /// A stored document.
    Stored(Selector),
    /// The X report of the open shift, as of now.
    XReport,
    /// The period report over the days `from ..= to`.
    Period { from: NaiveDate, to: NaiveDate },
}

/// Why no block was built. Never a partial block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrintBlockError {
    /// The view builder refused (`print_view`).
    View(PrintViewError),
    /// The layout refused the view (a missing requisite).
    Layout(LayoutError),
}

impl PrintBlockError {
    /// A stable machine code (`print_error` on the wire): the builder's or the layout's own.
    pub fn code(&self) -> &'static str {
        match self {
            PrintBlockError::View(e) => e.code(),
            PrintBlockError::Layout(e) => e.code(),
        }
    }
}

impl std::fmt::Display for PrintBlockError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PrintBlockError::View(e) => std::fmt::Display::fmt(e, f),
            PrintBlockError::Layout(e) => std::fmt::Display::fmt(e, f),
        }
    }
}

impl std::error::Error for PrintBlockError {}

/// A `width` request parameter: decimal digits only, within the layout crate's own bounds
/// ([`Width::new`]); `None` otherwise.
pub fn parse_width(raw: &str) -> Option<Width> {
    // Digits only: `u16::from_str` would also take a leading `+`. Empty / too long → the
    // parse fails.
    if !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    raw.parse::<u16>().ok().and_then(Width::new)
}

/// A document id as the answers write it (32 hex digits; either case accepted).
pub fn document_id_from_hex(s: &str) -> Option<[u8; 16]> {
    if s.len() != 32 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut out = [0u8; 16];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(out)
}

/// THE mapping: a document view, laid out for the register at `width`, as a block.
pub fn block(doc: &Document, rp: &RegisterPrint, width: Width) -> Result<PrintBlock, LayoutError> {
    let items = layout(doc, &rp.profile, &rp.settings.layout)?;
    let (kind, stamp, at) = parts(doc);
    Ok(PrintBlock {
        schema: PRINT_BLOCK_SCHEMA,
        kind: kind.to_string(),
        width_chars: width.chars(),
        lines: render_text(&items, width),
        qr_after_line: qr_after_line(&items, width),
        check_link: link_for(doc, &rp.profile.fiscal_number),
        fiscal_id: stamp.map(|s| s.number.as_str().to_string()),
        issued_offline: stamp.is_some_and(|s| s.number.is_offline()),
        doc_hash: stamp.and_then(|s| s.doc_hash_hex.clone()),
        issued_at: iso_local(&at),
        items,
    })
}

/// Build the block of `source` for the register `fiscal_number` (a document of another
/// register is not found). `width`: `None` → the register's own setting (58 mm by default).
/// `now`: when an X / period report is built.
pub async fn build(
    main: &SqlitePool,
    secure: &SqlitePool,
    fiscal_number: &str,
    source: &PrintSource,
    width: Option<Width>,
    now: DateTime<Utc>,
) -> Result<PrintBlock, PrintBlockError> {
    let (doc, rp) = view(main, secure, fiscal_number, source, now).await?;
    let width = width.unwrap_or_else(|| rp.settings.width());
    block(&doc, &rp, width).map_err(PrintBlockError::Layout)
}

/// The document view of `source` and the printing profile it is laid out with (the register's
/// stored print settings included) — what [`build`] lays out. A stored document comes with ITS
/// header (the snapshot it was issued under, `print_view::stored_document_print`); an X / period
/// report, printed now, with today's (`print_view::register_print`). The admin print page
/// (`admin_ui::print`) takes the same pair and lays it out through [`block`] with its own
/// per-call choices (paper, copy).
pub async fn view(
    main: &SqlitePool,
    secure: &SqlitePool,
    fiscal_number: &str,
    source: &PrintSource,
    now: DateTime<Utc>,
) -> Result<(Document, RegisterPrint), PrintBlockError> {
    let doc = match source {
        PrintSource::Stored(selector) => {
            return print_view::stored_document_print(main, secure, fiscal_number, selector)
                .await
                .map_err(PrintBlockError::View);
        }
        PrintSource::XReport => print_view::x_report_view(main, secure, fiscal_number, now).await,
        PrintSource::Period { from, to } => {
            print_view::period_report_view(main, secure, fiscal_number, *from, *to, now).await
        }
    }
    .map_err(PrintBlockError::View)?;
    let rp = print_view::register_print(main, fiscal_number)
        .await
        .map_err(PrintBlockError::View)?;
    Ok((doc, rp))
}

/// The stored unsigned XML of a Z report (`document_files`, `PAYLOAD_XML`) as text — what
/// the register software shows after a Z. `Ok(None)` when no XML is stored for the document;
/// `Err` when it cannot be read or is not cp1251 text.
pub async fn z_report_xml(
    main: &SqlitePool,
    document_id: [u8; 16],
) -> Result<Option<String>, String> {
    let bytes = document_files::get(
        main,
        DocumentId::from_bytes(document_id),
        DocumentFileKind::PayloadXml,
    )
    .await
    .map_err(|e| e.to_string())?;
    match bytes {
        None => Ok(None),
        Some(b) => crate::xml::cp1251::decode(&b)
            .map(Some)
            .ok_or_else(|| "the stored XML is not cp1251 text".to_string()),
    }
}

fn parts(doc: &Document) -> (&'static str, Option<&Stamp>, LocalDateTime) {
    match doc {
        Document::Sale { stamp, .. } => ("SALE", Some(stamp), stamp.issued_at),
        Document::Return { stamp, .. } => ("RETURN", Some(stamp), stamp.issued_at),
        Document::ServiceIn { stamp, .. } => ("SERVICE_IN", Some(stamp), stamp.issued_at),
        Document::ServiceOut { stamp, .. } => ("SERVICE_OUT", Some(stamp), stamp.issued_at),
        Document::CashAdvance { stamp, .. } => ("CASH_ADVANCE", Some(stamp), stamp.issued_at),
        Document::ZReport { stamp, .. } => ("Z_REPORT", Some(stamp), stamp.issued_at),
        Document::ShiftOpen { stamp } => ("SHIFT_OPEN", Some(stamp), stamp.issued_at),
        Document::OfflineBegin { stamp } => ("OFFLINE_BEGIN", Some(stamp), stamp.issued_at),
        Document::OfflineEnd { stamp } => ("OFFLINE_END", Some(stamp), stamp.issued_at),
        Document::XReport { at, .. } => ("X_REPORT", None, *at),
        Document::PeriodReport { at, .. } => ("PERIOD_REPORT", None, *at),
    }
}

fn iso_local(t: &LocalDateTime) -> String {
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
        t.year, t.month, t.day, t.hour, t.minute, t.second
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn width_parameter_takes_digits_within_the_crate_bounds_only() {
        assert_eq!(parse_width("29"), Width::new(29));
        assert_eq!(parse_width(&Width::MIN.to_string()), Width::new(Width::MIN));
        assert_eq!(parse_width(&Width::MAX.to_string()), Width::new(Width::MAX));
        for bad in [
            "",
            "0",
            "-29",
            "+29",
            " 29",
            "29 ",
            "2x",
            "999999",
            &(Width::MIN - 1).to_string(),
            &(Width::MAX + 1).to_string(),
        ] {
            assert_eq!(parse_width(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn document_id_hex_round_trips_and_refuses_anything_else() {
        let id = [0xA5u8; 16];
        let hex: String = id.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(document_id_from_hex(&hex), Some(id));
        assert_eq!(document_id_from_hex(&hex.to_uppercase()), Some(id));
        assert_eq!(document_id_from_hex(&hex[..30]), None);
        assert_eq!(document_id_from_hex(&format!("{}zz", &hex[..30])), None);
        assert_eq!(document_id_from_hex(&format!("{}0", hex)), None);
        assert_eq!(document_id_from_hex(&format!("+f{}", &hex[2..])), None);
    }

    #[test]
    fn an_error_reads_as_its_code() {
        let view = PrintBlockError::View(PrintViewError::InvertedPeriod);
        assert_eq!(view.code(), "inverted_period");
        assert_eq!(view.to_string(), "inverted_period");
        let layout = PrintBlockError::Layout(LayoutError::BadHash);
        assert_eq!(layout.code(), "bad_hash");
        assert_eq!(layout.to_string(), "bad_hash");
    }

    #[test]
    fn local_time_is_written_without_an_offset() {
        let t = LocalDateTime {
            year: 2026,
            month: 3,
            day: 9,
            hour: 7,
            minute: 5,
            second: 0,
        };
        assert_eq!(iso_local(&t), "2026-03-09T07:05:00");
    }
}
