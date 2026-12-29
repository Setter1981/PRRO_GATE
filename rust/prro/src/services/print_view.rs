//! Receipt printing, slice D — the printable view of what the ledger already holds.
//!
//! Builds the INPUT of the layout crate (`prro_print`): a [`Document`] for one stored document
//! (by id, by its printed number, by local number, the last receipt, the last Z), for the X
//! report of the open shift and for a period report, plus the register's [`RegisterPrint`]
//! (header data and print settings). Nothing is laid out or printed here and no route exposes
//! it yet — the next slice does.
//!
//! **Posture: read-only.** Pool reads only (`main` = the ledger, `secure` = the tax table),
//! never inside a write transaction; no network, no crypto, no clock (the X and period reports
//! take `now` from the caller). A view is complete or refused with a typed [`PrintViewError`]
//! — never a partial receipt, never a panic, never an invented value.
//!
//! **Which documents are printable.** A document is a receipt the customer holds once it is
//! ISSUED: online from `SENT` (the tax service's number exists; the `Sending → Sent` CAS is the
//! issuance moment) through `ACK`; offline from `OFFLINE_LOCAL_ACK` on, through the drain. That
//! is the ledger's own turnover predicate [`counted_in_turnover`], so every printable document
//! is one the Z counts and the other way round. `PREPARED` / `SIGNED` / `ENCRYPTED` /
//! `REJECTED` / `CANCELLED` / `ABORTED` are never a receipt whatever else the row carries, and
//! a `REQUIRES_MANUAL_RECONCILIATION` document is not one either (the tax service did not take
//! it; it is issued again). Refusal: [`NotPrintable::NotIssued`].
//!
//! **Numbers.** Online: the tax service's fiscal number. Offline: the offline fiscal number —
//! the code the tax service issued in advance, stamped into the signed `<MAC ID>` — also after
//! the drain (the rule of the answer to the register software, `dto::receipt_identity`). Never
//! our ordinal `offline_fiscal_no`.
//!
//! **The document's own data, not today's settings** (PRRO_GATE-y1j.7). The form of an issued
//! document shows what was issued. A receipt's items, payments (the form's name — the signed
//! `<M NM>` — and its class, `<M T>`), totals and tax rows come from the stored payload read by
//! the SIGNER's own parse with the receipt's pinned tax snapshot ([`stored_check_for_print`]):
//! the rates and tax sums are what was signed, whatever the tax table says today. A Z's figures
//! and its tax / payment rows are its own stored body (what its `<TXS>` / `<M>` were built
//! from); a service receipt's sum and a cash advance's sum and slip are their stored payload.
//! The number, the time and the hash are the document's ledger row; a Z's closing cash is its
//! shift's row, fixed once the shift is `CLOSED`. The header (name, point, address, tax numbers,
//! mode) and the tax letters are the ones the document was issued under — its header snapshot,
//! migration 056 ([`stored_document_print`]). A value the document does NOT carry is read from
//! the register's current settings only by THE list, [`FROM_CURRENT_SETTINGS`]: the tax letter
//! of a document issued before letters were recorded. The print
//! settings (paper, card-slip block, footer, copy mark) are settings of the paper, not of the
//! document: they stay current. The X report is no issued document — it is built live from
//! today's settings ([`x_report_view`]); the period report sums its Z reports' own rows
//! ([`period_report_view`]); both are printed now, about now, under today's header
//! ([`register_print`]).
//!
//! **Change** (`РЕШТА`) is the stored `rm` of the cash leg it was given from (the signed
//! `<M RM>`); that leg's line shows what was handed over (`<M SM>`).
//!
//! **Report excise.** A Z / X / period report prints an excise row per tax group whose excise
//! is not zero, with the sum the signed Z carries for the group as `DTI` / `DTO`: the stored
//! Z body holds the turnover and the rates, not the excise sum, and the signer derives it at
//! build time (`xml::z_excise`); [`PeriodTax::dti`] is that same derivation (on the period
//! report, each Z's summed).
//!
//! **Cash rounding** (`ЗАОКРУГЛЕННЯ`, and `ДО СПЛАТИ` on a sale) is the stored `smp` / `smm` of
//! that same cash leg (the signed `<M SMP>` / `<M SMM>`); a sale's `СУМА` stays the total before
//! it, a rounded return's is the sum handed out (the total before it prints as `ПРОМІЖНА СУМА`). A
//! report prints the rounding totals of its stored payment rows (the signed Z's `SMIM` / `SMIP` /
//! `SMOM` / `SMOP`), its sums being after rounding. No rows without rounding.
//!
//! **Turnover not subject to VAT** (`НЕ ОБКЛАДАЄТЬСЯ ПДВ`): derived here, for every report and
//! from the stored rows alone, the same for a Z issued before the line existed ([`section`]).
//!
//! **Not stored, therefore not printed** (`None` / empty, never invented): comments
//! above / below (the converter writes no `header_lines` / `footer_lines`); the unit of
//! measure; the X report's number and the shift's number (the gateway numbers neither); the
//! closing cash of a Z whose shift is not `CLOSED` yet (written at the `Closing → Closed` edge
//! only); the acquirer's fee on a cash advance (its payload has none).

use std::collections::BTreeMap;
use std::fmt;

use chrono::{DateTime, Datelike, NaiveDate, Utc};
use futures::TryStreamExt;
use prro_print::{
    AdvanceTotals, CashAdvance, DocNumber, Document, LayoutOptions, Line, LocalDate, LocalDateTime,
    Paper, PayClass, Payment, PeriodReport as PrintPeriodReport, Receipt, RegisterProfile,
    ReportPayment, ReportSection, ShiftReport, Slip, Stamp, TaxKind, TaxLine, TaxRate, Width, ZRef,
};
use serde::Deserialize;
use sqlx::SqlitePool;

use crate::db::models::enums::{FiscalMode, ShiftState};
use crate::db::repositories::document_header_snapshots::{self, DocumentHeader};
use crate::db::repositories::fiscal_documents::counted_in_turnover;
use crate::db::repositories::register_views::{self, DocumentView};
use crate::db::repositories::{
    fiscal_number_config as fn_cfg, node_state, print_settings, signing_config_snapshots,
    tax_groups,
};
use crate::runtime::ingress::convert::{aggregate_z_payload, ConvertError};
use crate::services::cash_ledger;
use crate::services::period_report::{
    self, PeriodCashAdvances, PeriodPayment, PeriodReportError, PeriodServiceCash, PeriodTax,
    PeriodZ, ZTotals,
};
use crate::services::write_path::stage_sign::{kyiv_local_ts_for_print, stored_check_for_print};
use crate::services::write_path::tax_summary::{taxable_sum, Levy};
use crate::services::write_path::types::hex_encode_lower;
use crate::xml::{CheckItem, CheckPayload, CheckPayment, LineAdjustmentKind};

/// The printed product name (ФКЧ-1 row 35, operator decision D3). PROVISIONAL: the operator
/// will replace it with the product's real name. Defined once, here.
pub const PRODUCT_LINE: &str = "prro_gate";

/// The name printed before an excise tax row (ФКЧ-1 row 22; the law allows abbreviations). A
/// tax group stores only the levy's RATE (`DTPR`), not its name, and the gateway's own default
/// tax table calls every `DTPR` an excise (`runtime/bootstrap.rs` `DEFAULT_TAX_GROUPS`).
pub const LEVY_NAME: &str = "АКЦ.ПОД.";

/// The name of the 7.5 % levy — the pension-fund charge, not an excise. Since the name is not
/// stored, it is told apart by its rate, as the incumbent product does (operator decision
/// 2026-12-13: print the levy names the way WebCheck prints them).
pub const PENSION_LEVY_NAME: &str = "ПФ";

/// The printed name of a levy row, from its stored rate (`DTPR`, a decimal string such as
/// `5.00` or `7.5`): `ПФ` for exactly 7.5 %, [`LEVY_NAME`] for every other rate. The rule is
/// [`Levy::of_rate`] — the one the ingress's excise guard applies to the register's tax table.
pub fn levy_name(rate: &str) -> &'static str {
    match Levy::of_rate(rate) {
        Some(Levy::PensionFund) => PENSION_LEVY_NAME,
        Some(Levy::Excise) | None => LEVY_NAME,
    }
}

/// THE list (PRRO_GATE-y1j.7; operator, 2026-12-20: an issued document is shown and printed with
/// its own data): what the form of an ISSUED document shows that the document itself does not
/// carry — the ONLY values such a form reads from the register's current settings. Everything
/// else on it is the document's own (module doc) — the header and, since they are recorded, the
/// tax letters included: the snapshot the document was minted with (migration 056,
/// [`document_register_print`], `Letters::recorded`); the print settings (paper, card-slip
/// block, footer, copy mark) are the paper's and stay current by rule; the product line is the
/// product's constant ([`PRODUCT_LINE`]). Read by `Letters` (the tax letter of a document whose
/// snapshot recorded none), nowhere else. The X report is not an issued document and reads
/// today's settings throughout ([`x_report_view`]).
///
/// `(the field on the form, why it comes from the current settings)`.
pub const FROM_CURRENT_SETTINGS: &[(&str, &str)] = &[(
    "tax letter",
    "row 11 and the tax rows — ONLY of a document issued before letters were recorded: the \
     signed `<TX>` / `<TXS>` carry the group's NUMBER, not its letter; a document minted since \
     takes its letters from its header snapshot (migration 056, every group of the table at \
     the moment of issue), but the 056 backfill recorded none — a main-database migration \
     cannot read the tax table, which is in the secure database. The tax table keeps every \
     group it ever had — removing one only deactivates it (`tax_groups::soft_delete`), \
     `tax_groups::find` still finds it — and no path rewrites a letter, so the letter read is \
     the one the group had when the document was issued",
)];

/// States that are never a receipt, whatever else the row carries — a guard on top of
/// [`counted_in_turnover`].
const NEVER_A_RECEIPT: &[&str] = &[
    "PREPARED",
    "SIGNED",
    "ENCRYPTED",
    "REJECTED",
    "CANCELLED",
    "ABORTED",
];

/// Which stored document to print.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Selector {
    /// By document id. (Named `Id`, not `DocumentId`: a second public item called
    /// `DocumentId` makes the compiler print `db::models::DocumentId` by its full path, which
    /// changes the pinned compile-fail output of `rp_r4_1b_sqlx_break_compile_fail`.)
    Id([u8; 16]),
    /// By the number printed on it: the tax service's fiscal number, or the offline number.
    Number(String),
    /// By the register's local number.
    LocalNumber(i64),
    /// The register's latest PRINTABLE sale or return.
    LastReceipt,
    /// The register's latest PRINTABLE Z report.
    LastZ,
}

/// What was not found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Missing {
    Register,
    Document,
    /// X report: the register has no open shift.
    OpenShift,
    /// Period report: no Z report of the register falls into the period.
    ZReportsInPeriod,
}

/// Why a document that exists cannot be printed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotPrintable {
    /// Not issued (see the module doc): no receipt exists for the customer.
    NotIssued { state: String },
    /// A document kind the gateway never prints (`X_REPORT`, `SHIFT_CLOSE`, `CASH_WITHDRAWAL`
    /// rows are not written by the write path).
    Kind { doc_type: String },
    /// Issued, but its printed number is not held.
    NoNumber,
    /// An offline receipt / cash advance whose own hash is not held: the offline control
    /// number (row 32) and the link's `mac` cannot be printed.
    OfflineWithoutHash,
    /// A tax group whose letter (row 11) is not held: not among the letters the document's
    /// header snapshot recorded (never looked up in the current table instead), or — a document
    /// whose snapshot recorded none — a group the register's tax table has no row for. A
    /// removed group is not one of these — removal only deactivates its row.
    TaxLetterUnknown { tx: i64 },
    /// A report tax row in the short form (a receipt signed without a tax snapshot): its rate
    /// is not held.
    TaxRateNotStored { tx: i64 },
    /// A receipt-level discount / surcharge row: the gateway spreads every such adjustment over
    /// the lines, so a stored one is not of this gateway's making and has no printed form.
    ReceiptLevelAdjustment,
}

/// The detail of the [`PrintViewError::Unreadable`] refusal of a stored document that names no
/// header snapshot (`fiscal_documents.header_snapshot_id` NULL). Not a state the ledger reaches:
/// the 056 backfill gave every older document one, both places that mint a row pin one, and a
/// database restored from an older backup is migrated — backfill included — when it is opened.
/// A row without one is a broken row: refused as unreadable (the reprint route answers it as an
/// internal error and logs it), never printed under today's header instead.
pub const HEADER_NOT_STORED: &str =
    "the document names no header snapshot (fiscal_documents.header_snapshot_id is NULL)";

/// Why no printable view was built. Never a partial view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrintViewError {
    NotFound(Missing),
    NotPrintable(NotPrintable),
    /// Period report: the period ends before it starts.
    InvertedPeriod,
    /// Stored data cannot be read (a malformed payload, a broken row, a database error).
    Unreadable(String),
}

impl PrintViewError {
    /// A stable machine code for the next slice's answer.
    pub fn code(&self) -> &'static str {
        match self {
            PrintViewError::NotFound(Missing::Register) => "register_not_found",
            PrintViewError::NotFound(Missing::Document) => "document_not_found",
            PrintViewError::NotFound(Missing::OpenShift) => "no_open_shift",
            PrintViewError::NotFound(Missing::ZReportsInPeriod) => "no_z_reports_in_period",
            PrintViewError::NotPrintable(NotPrintable::NotIssued { .. }) => "not_issued",
            PrintViewError::NotPrintable(NotPrintable::Kind { .. }) => "kind_not_printable",
            PrintViewError::NotPrintable(NotPrintable::NoNumber) => "no_number",
            PrintViewError::NotPrintable(NotPrintable::OfflineWithoutHash) => {
                "offline_without_hash"
            }
            PrintViewError::NotPrintable(NotPrintable::TaxLetterUnknown { .. }) => {
                "tax_letter_unknown"
            }
            PrintViewError::NotPrintable(NotPrintable::TaxRateNotStored { .. }) => {
                "tax_rate_not_stored"
            }
            PrintViewError::NotPrintable(NotPrintable::ReceiptLevelAdjustment) => {
                "receipt_level_adjustment"
            }
            PrintViewError::InvertedPeriod => "inverted_period",
            PrintViewError::Unreadable(_) => "unreadable",
        }
    }
}

impl fmt::Display for PrintViewError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PrintViewError::NotPrintable(NotPrintable::NotIssued { state }) => {
                write!(f, "{}: {state}", self.code())
            }
            PrintViewError::NotPrintable(NotPrintable::Kind { doc_type }) => {
                write!(f, "{}: {doc_type}", self.code())
            }
            PrintViewError::NotPrintable(NotPrintable::TaxLetterUnknown { tx })
            | PrintViewError::NotPrintable(NotPrintable::TaxRateNotStored { tx }) => {
                write!(f, "{}: tax group {tx}", self.code())
            }
            PrintViewError::Unreadable(detail) => write!(f, "{}: {detail}", self.code()),
            _ => f.write_str(self.code()),
        }
    }
}

impl std::error::Error for PrintViewError {}

fn unreadable(e: impl fmt::Display) -> PrintViewError {
    PrintViewError::Unreadable(e.to_string())
}

/// A register's print settings: the paper from `print_settings` (migration 048) when stored,
/// else the operator's decided default; the rest carries the decided defaults.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrintSettings {
    /// Paper preset: 58 mm, the layout crate's default (D1).
    pub paper: Paper,
    /// Characters per line, overriding the preset when set. Unset.
    pub chars_per_line: Option<u16>,
    /// No `КОПІЯ` mark (D4), the crate's feed and cut.
    pub layout: LayoutOptions,
}

impl Default for PrintSettings {
    fn default() -> Self {
        PrintSettings {
            paper: Paper::DEFAULT,
            chars_per_line: None,
            layout: LayoutOptions::default(),
        }
    }
}

impl PrintSettings {
    /// The width the register prints with.
    pub fn width(&self) -> Width {
        Width::from_setting(self.paper, self.chars_per_line)
    }
}

/// A register's printing profile: the header data and the print settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisterPrint {
    pub profile: RegisterProfile,
    pub settings: PrintSettings,
}

/// The register's printing profile under its CURRENT header — for the forms printed now, about
/// now: the X report and the period report (a stored document is printed under its own header,
/// [`document_register_print`]). Organisation, point and address may be unset → empty (the
/// layout skips an empty header line). Product line = [`PRODUCT_LINE`]; no cashier name (D5).
/// Paper, card-slip block and footer from the register's print settings (`print_settings::get`
/// — its defaults when none are stored: 58 mm, slip on (D6), no footer).
pub async fn register_print(
    main: &SqlitePool,
    fiscal_number: &str,
) -> Result<RegisterPrint, PrintViewError> {
    let cfg = fn_cfg::get(main, fiscal_number)
        .await
        .map_err(unreadable)?
        .ok_or(PrintViewError::NotFound(Missing::Register))?;
    let header = DocumentHeader {
        org_name: cfg.org_name,
        point_name: cfg.point_name,
        address: cfg.org_address,
        vat_number: cfg.vat_payer_inn,
        tax_number: cfg.tax_number,
        test_mode: cfg.fiscal_mode == FiscalMode::Test,
        // The profile carries no letters; the reports read today's table themselves.
        letters: None,
    };
    profile_with_header(main, cfg.fiscal_number, &header).await
}

/// The printing profile of a stored document `d` of `fiscal_number`: ITS header — the snapshot
/// it was minted with (`fiscal_documents.header_snapshot_id`, migration 056), whatever the
/// register's settings say today — and the register's print settings (the paper's, current by
/// rule). No snapshot ([`HEADER_NOT_STORED`]), a snapshot of another register or one that cannot
/// be read → [`PrintViewError::Unreadable`]: never today's header instead.
pub async fn document_register_print(
    main: &SqlitePool,
    fiscal_number: &str,
    d: &DocumentView,
) -> Result<RegisterPrint, PrintViewError> {
    let id = d
        .header_snapshot_id
        .ok_or_else(|| unreadable(HEADER_NOT_STORED))?;
    let header = stored_header(main, fiscal_number, id).await?;
    profile_with_header(main, fiscal_number.to_string(), &header).await
}

/// The stored header snapshot `id` of a document of `fiscal_number`: one that cannot be read, or
/// another register's, → [`PrintViewError::Unreadable`].
async fn stored_header(
    main: &SqlitePool,
    fiscal_number: &str,
    id: i64,
) -> Result<DocumentHeader, PrintViewError> {
    let stored = document_header_snapshots::get(main, id)
        .await
        .map_err(unreadable)?;
    if stored.fiscal_number != fiscal_number {
        return Err(unreadable(format!(
            "the header snapshot {id} of a document of {fiscal_number} is register {}'s",
            stored.fiscal_number
        )));
    }
    Ok(stored.header)
}

/// The tax letters of stored document `d`: the ones its header snapshot recorded, and only them
/// ([`Letters::recorded`]); a snapshot that recorded none — a document issued before letters were
/// recorded (the 056 backfill) — or a document that names no snapshot at all → the register's
/// current tax table. (A document without a snapshot is not printed: its header refuses it,
/// [`HEADER_NOT_STORED`]; its view alone, [`document_view`] — the receipt page's check link —
/// reads as one whose snapshot recorded no letters.)
async fn document_letters<'a>(
    main: &SqlitePool,
    secure: &'a SqlitePool,
    fiscal_number: &'a str,
    d: &DocumentView,
) -> Result<Letters<'a>, PrintViewError> {
    let recorded = match d.header_snapshot_id {
        Some(id) => stored_header(main, fiscal_number, id).await?.letters,
        None => None,
    };
    Ok(Letters::recorded(secure, fiscal_number, recorded))
}

/// THE one mapping of a header to the printed profile, for every printed form (the print block
/// and the admin print page): the header as given, the product's constant, the paper's settings.
async fn profile_with_header(
    main: &SqlitePool,
    fiscal_number: String,
    header: &DocumentHeader,
) -> Result<RegisterPrint, PrintViewError> {
    let stored = print_settings::get(main, &fiscal_number)
        .await
        .map_err(unreadable)?;
    let mut profile = RegisterProfile::new(fiscal_number, header.tax_number.clone());
    profile.org_name = header.org_name.clone().unwrap_or_default();
    profile.point_name = header.point_name.clone().unwrap_or_default();
    profile.address = header.address.clone().unwrap_or_default();
    profile.vat_number = header.vat_number.clone();
    profile.test_mode = header.test_mode;
    // The product's constant, and the paper's settings (current by rule).
    profile.product_line = PRODUCT_LINE.to_string();
    profile.show_slip = stored.show_slip;
    profile.footer_lines = stored.footer_lines();
    Ok(RegisterPrint {
        profile,
        settings: PrintSettings {
            paper: stored.paper,
            ..PrintSettings::default()
        },
    })
}

/// The printable view of one stored document of `fiscal_number` (a document of another
/// register is not found).
pub async fn document_view(
    main: &SqlitePool,
    secure: &SqlitePool,
    fiscal_number: &str,
    selector: &Selector,
) -> Result<Document, PrintViewError> {
    let d = find_document(main, fiscal_number, selector).await?;
    view_of(main, secure, fiscal_number, &d).await
}

/// A stored document's view and ITS printing profile ([`document_register_print`]) — what every
/// printed form of a stored document lays out (`printable::view`: the print block and the admin
/// print page).
pub async fn stored_document_print(
    main: &SqlitePool,
    secure: &SqlitePool,
    fiscal_number: &str,
    selector: &Selector,
) -> Result<(Document, RegisterPrint), PrintViewError> {
    let d = find_document(main, fiscal_number, selector).await?;
    let doc = view_of(main, secure, fiscal_number, &d).await?;
    let rp = document_register_print(main, fiscal_number, &d).await?;
    Ok((doc, rp))
}

/// The stored document `selector` names among `fiscal_number`'s.
async fn find_document(
    main: &SqlitePool,
    fiscal_number: &str,
    selector: &Selector,
) -> Result<DocumentView, PrintViewError> {
    let found = match selector {
        Selector::Id(id) => register_views::document(main, fiscal_number, id).await,
        Selector::Number(n) => {
            register_views::document_by_printed_number(main, fiscal_number, n.trim()).await
        }
        Selector::LocalNumber(lnd) => {
            register_views::document_by_lnd(main, fiscal_number, *lnd).await
        }
        Selector::LastReceipt => last_printable(main, fiscal_number, LAST_RECEIPT_SQL).await,
        Selector::LastZ => last_printable(main, fiscal_number, LAST_Z_SQL).await,
    }
    .map_err(unreadable)?;
    found.ok_or(PrintViewError::NotFound(Missing::Document))
}

/// The X report of the register's open shift at `now`: the shift's totals exactly as the Z
/// would aggregate them (`convert::aggregate_z_payload`, the X answer's own source) and the
/// cash on hand. No number: the gateway does not number X reports.
///
/// Not an issued document: built live, so the CURRENT settings are right here — the header is
/// today's (a name or an address may change while the shift is open; the X shows the current
/// one), and so are the letters. The tax table cannot change while the shift is open
/// (`admin_w4_z0::refuse_tax_change_with_shift_not_closed`); the payment forms' guard is being
/// added — the X's figures are its receipts' own rows (their stored `<M NM>`, their pinned
/// rates) whatever the tables say.
pub async fn x_report_view(
    main: &SqlitePool,
    secure: &SqlitePool,
    fiscal_number: &str,
    now: DateTime<Utc>,
) -> Result<Document, PrintViewError> {
    // The X answer's own guard (`handler.rs`, x-report arm): the shift is open unless
    // `node_state.shift_state` is CREATED / CLOSED / REQUIRES_MANUAL_RECONCILIATION / ERROR
    // (`current_shift_id` still names the shift a Z just closed).
    let shift_state = node_state::get(main, fiscal_number)
        .await
        .map_err(unreadable)?
        .map(|ns| ns.shift_state);
    let shift_is_open = matches!(
        shift_state,
        Some(state) if !matches!(
            state,
            ShiftState::Created
                | ShiftState::Closed
                | ShiftState::RequiresManualReconciliation
                | ShiftState::Error
        )
    );
    if !shift_is_open {
        return Err(PrintViewError::NotFound(Missing::OpenShift));
    }
    let converted = match aggregate_z_payload(main, fiscal_number).await {
        Ok(c) => c,
        Err(ConvertError::NoOpenShiftForZReport { .. }) => {
            return Err(PrintViewError::NotFound(Missing::OpenShift))
        }
        Err(e) => return Err(unreadable(e)),
    };
    let totals = period_report::z_totals(&converted.payload_json).map_err(unreadable)?;
    let cash_kop = cash_ledger::cash_on_hand_for_fn(main, fiscal_number)
        .await
        .map_err(unreadable)?;
    let mut letters = Letters::new(secure, fiscal_number);
    let report = shift_report(&totals, Some(cash_kop), &mut letters).await?;
    Ok(Document::XReport {
        at: kyiv_local(&now.to_rfc3339())?,
        x_number: None,
        shift_number: None,
        report,
    })
}

/// The period report of the days `from ..= to` at `now`: `services::period_report` (the Z
/// reports of the period, summed), laid out as the layout crate expects. It sums what each Z
/// issued — its stored rows: a tax group whose rate changed within the period is one row per
/// rate (`period_report` keys a row by the group AND its rates), a payment form renamed within
/// it one row per name (keyed by class and name) — never merged under one rate or one name.
pub async fn period_report_view(
    main: &SqlitePool,
    secure: &SqlitePool,
    fiscal_number: &str,
    from: NaiveDate,
    to: NaiveDate,
    now: DateTime<Utc>,
) -> Result<Document, PrintViewError> {
    let r = match period_report::period_report(main, fiscal_number, from, to).await {
        Ok(r) => r,
        Err(PeriodReportError::InvertedPeriod { .. }) => {
            return Err(PrintViewError::InvertedPeriod)
        }
        Err(e) => return Err(unreadable(e)),
    };
    let (Some(first), Some(last)) = (r.z_reports.first(), r.z_reports.last()) else {
        return Err(PrintViewError::NotFound(Missing::ZReportsInPeriod));
    };
    let mut letters = Letters::new(secure, fiscal_number);
    let (sales, returns) = sections(
        &r.payments,
        &r.tax_summaries,
        None,
        r.return_count,
        &mut letters,
    )
    .await?;
    Ok(Document::PeriodReport {
        at: kyiv_local(&now.to_rfc3339())?,
        report: PrintPeriodReport {
            period_label: format!("{} - {}", from.format("%d.%m.%Y"), to.format("%d.%m.%Y")),
            first: z_ref(first)?,
            last: z_ref(last)?,
            z_count: r.z_count as u64,
            sales,
            returns,
            advances: advances(r.cash_advances.as_ref())?,
        },
    })
}

// ── selection ───────────────────────────────────────────────────────────────

// ordering-justified: `ux_fd_fn_lnd(fiscal_number, lnd)` is UNIQUE and both queries are scoped
// to one `fiscal_number`, so `lnd DESC` is a total order (newest first).
const LAST_RECEIPT_SQL: &str =
    "SELECT lnd, state, offline_fiscal_no IS NOT NULL, NULLIF(server_fiscal_no, '') \
     FROM fiscal_documents WHERE fiscal_number = ? AND doc_type IN ('SELL', 'RETURN') \
     ORDER BY lnd DESC";
const LAST_Z_SQL: &str =
    "SELECT lnd, state, offline_fiscal_no IS NOT NULL, NULLIF(server_fiscal_no, '') \
     FROM fiscal_documents WHERE fiscal_number = ? AND doc_type = 'Z_REPORT' \
     ORDER BY lnd DESC";

/// The newest document of the query's kind that is printable (the predicate is applied in
/// Rust, as `convert.rs` does for the EPZ count, so it cannot drift from [`printable_state`]).
async fn last_printable(
    main: &SqlitePool,
    fiscal_number: &str,
    sql: &str,
) -> sqlx::Result<Option<DocumentView>> {
    let mut found: Option<i64> = None;
    {
        let mut rows = sqlx::query_as::<_, (i64, String, bool, Option<String>)>(sql)
            .bind(fiscal_number)
            .fetch(main);
        while let Some((lnd, state, offline_origin, sfn)) = rows.try_next().await? {
            if printable_state(&state, offline_origin, sfn.as_deref()) {
                found = Some(lnd);
                break;
            }
        }
    }
    match found {
        Some(lnd) => register_views::document_by_lnd(main, fiscal_number, lnd).await,
        None => Ok(None),
    }
}

/// Printable ⟺ issued and in turnover (module doc). `counted_in_turnover` reads only whether
/// the offline ordinal is PRESENT (`fiscal_documents::is_issued`), never its value.
fn printable_state(state: &str, offline_origin: bool, server_fiscal_no: Option<&str>) -> bool {
    !NEVER_A_RECEIPT.contains(&state)
        && counted_in_turnover(state, offline_origin.then_some(0), server_fiscal_no)
}

// ── one document ────────────────────────────────────────────────────────────

#[derive(Clone, Copy)]
enum Kind {
    Sale,
    Return,
    ServiceIn,
    ServiceOut,
    CashAdvance,
    ZReport,
    ShiftOpen,
    OfflineBegin,
    OfflineEnd,
}

fn kind_of(doc_type: &str) -> Option<Kind> {
    Some(match doc_type {
        "SELL" => Kind::Sale,
        "RETURN" => Kind::Return,
        "SERVICE_IN" => Kind::ServiceIn,
        "SERVICE_OUT" => Kind::ServiceOut,
        "CASH_ADVANCE_EPZ" => Kind::CashAdvance,
        "Z_REPORT" => Kind::ZReport,
        "SHIFT_OPEN" => Kind::ShiftOpen,
        "OFFLINE_SESSION_BEGIN" => Kind::OfflineBegin,
        "OFFLINE_SESSION_END" => Kind::OfflineEnd,
        _ => return None,
    })
}

async fn view_of(
    main: &SqlitePool,
    secure: &SqlitePool,
    fiscal_number: &str,
    d: &DocumentView,
) -> Result<Document, PrintViewError> {
    let kind = kind_of(&d.doc_type).ok_or_else(|| {
        PrintViewError::NotPrintable(NotPrintable::Kind {
            doc_type: d.doc_type.clone(),
        })
    })?;
    if !printable_state(&d.state, d.offline_origin, d.server_fiscal_no.as_deref()) {
        return Err(PrintViewError::NotPrintable(NotPrintable::NotIssued {
            state: d.state.clone(),
        }));
    }
    let stamp = stamp_of(d)?;
    // Row 32 and the link's `mac`: the documents with a QR need their own hash offline.
    if matches!(kind, Kind::Sale | Kind::Return | Kind::CashAdvance)
        && stamp.number.is_offline()
        && stamp.doc_hash_hex.is_none()
    {
        return Err(PrintViewError::NotPrintable(
            NotPrintable::OfflineWithoutHash,
        ));
    }
    Ok(match kind {
        Kind::Sale => Document::Sale {
            receipt: receipt_of(main, secure, fiscal_number, d).await?,
            stamp,
        },
        Kind::Return => Document::Return {
            receipt: receipt_of(main, secure, fiscal_number, d).await?,
            stamp,
        },
        Kind::ServiceIn => Document::ServiceIn {
            amount_kop: service_amount(d)?,
            stamp,
        },
        Kind::ServiceOut => Document::ServiceOut {
            amount_kop: service_amount(d)?,
            stamp,
        },
        Kind::CashAdvance => Document::CashAdvance {
            advance: cash_advance_of(d)?,
            stamp,
        },
        Kind::ZReport => {
            let z_number = d
                .z_report_number
                .and_then(|n| u64::try_from(n).ok())
                .ok_or_else(|| unreadable("a Z report without its number"))?;
            let totals = period_report::z_totals(&d.payload_json).map_err(unreadable)?;
            let cash_in_safe_kop = closing_cash(main, fiscal_number, d).await?;
            let mut letters = document_letters(main, secure, fiscal_number, d).await?;
            Document::ZReport {
                stamp,
                z_number,
                report: shift_report(&totals, cash_in_safe_kop, &mut letters).await?,
            }
        }
        Kind::ShiftOpen => Document::ShiftOpen { stamp },
        Kind::OfflineBegin => Document::OfflineBegin { stamp },
        Kind::OfflineEnd => Document::OfflineEnd { stamp },
    })
}

/// Number, Kyiv-local time and own hash of an issued document.
fn stamp_of(d: &DocumentView) -> Result<Stamp, PrintViewError> {
    let number = if d.offline_origin {
        d.offline_code
            .clone()
            .filter(|n| !n.trim().is_empty())
            .map(DocNumber::Offline)
    } else {
        d.server_fiscal_no
            .clone()
            .filter(|n| !n.trim().is_empty())
            .map(DocNumber::Online)
    }
    .ok_or(PrintViewError::NotPrintable(NotPrintable::NoNumber))?;
    let doc_hash_hex = match &d.unsigned_xml_sha256 {
        Some(h) if h.len() == 32 => Some(hex_encode_lower(h)),
        Some(h) => return Err(unreadable(format!("a {}-byte document hash", h.len()))),
        None => None,
    };
    Ok(Stamp {
        number,
        issued_at: kyiv_local(&d.business_ts)?,
        doc_hash_hex,
        // D5: off; the name is not read.
        cashier: None,
    })
}

/// The stored UTC instant as the signed `<TS>` carries it (the signer's own conversion).
fn kyiv_local(business_ts: &str) -> Result<LocalDateTime, PrintViewError> {
    let ts = kyiv_local_ts_for_print(business_ts).map_err(unreadable)?;
    parse_ts14(&ts).ok_or_else(|| unreadable(format!("local time {ts:?}")))
}

/// `YYYYMMDDHHMMSS` → a valid [`LocalDateTime`].
fn parse_ts14(s: &str) -> Option<LocalDateTime> {
    if s.len() != 14 || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let two = |at: usize| s[at..at + 2].parse::<u8>().ok();
    let at = LocalDateTime {
        year: s[0..4].parse().ok()?,
        month: two(4)?,
        day: two(6)?,
        hour: two(8)?,
        minute: two(10)?,
        second: two(12)?,
    };
    at.is_valid().then_some(at)
}

// ── sale / return ───────────────────────────────────────────────────────────

async fn receipt_of(
    main: &SqlitePool,
    secure: &SqlitePool,
    fiscal_number: &str,
    d: &DocumentView,
) -> Result<Receipt, PrintViewError> {
    let total_kop = d
        .total_sum_kop
        .ok_or_else(|| unreadable("a receipt without its total"))?;
    let snapshot = match d.signing_config_snapshot_id {
        Some(id) => Some(
            signing_config_snapshots::get_by_id(main, id)
                .await
                .map_err(unreadable)?,
        ),
        None => None,
    };
    let check = stored_check_for_print(&d.payload_json, total_kop, snapshot.as_ref())
        .map_err(unreadable)?;
    if !check.check_level_adjustments.is_empty() {
        return Err(PrintViewError::NotPrintable(
            NotPrintable::ReceiptLevelAdjustment,
        ));
    }
    let mut letters = document_letters(main, secure, fiscal_number, d).await?;
    let mut lines = Vec::with_capacity(check.items.len());
    for item in &check.items {
        lines.push(line_of(item, &mut letters).await?);
    }
    let taxes = receipt_taxes(&check, &mut letters).await?;
    Ok(Receipt {
        comments_above: check.header_lines.clone(),
        lines,
        comments_below: check.footer_lines.clone(),
        payments: check.payments.iter().map(payment_of).collect(),
        total_kop: check.total_sum,
        taxes,
        // The rounding the receipt was signed with (`<M SMP>` / `<M SMM>`); `total_kop` above is
        // the total before it (`<E SM>`).
        rounding_kop: rounding_of(&check.payments),
        // The change the converter derived for a sale paid above its total — the signed
        // `<M RM>` of its cash leg; that leg's line shows what was handed over (`<M SM>`).
        change_kop: change_of(&check.payments),
    })
}

/// One item: `sum_kop` is the line's value BEFORE its adjustment (quantity × price, rounded
/// half-up by the converter), the adjustment travels signed beside it — as the layout expects.
async fn line_of(item: &CheckItem, letters: &mut Letters<'_>) -> Result<Line, PrintViewError> {
    let mut tax_letters = String::new();
    for tx in [item.tax_group_1, item.tax_group_2].into_iter().flatten() {
        tax_letters.push_str(&letters.of(tx).await?);
    }
    let adjust_kop = item
        .adjustments
        .iter()
        .try_fold(0i64, |acc, a| match a.kind {
            LineAdjustmentKind::Discount => acc.checked_sub(a.sum),
            LineAdjustmentKind::Surcharge => acc.checked_add(a.sum),
        })
        .ok_or_else(|| unreadable("a line adjustment overflows"))?;
    Ok(Line {
        name: item.name.clone(),
        code: non_empty(&item.code),
        uktzed: item.uktzed.as_deref().and_then(non_empty),
        // Row 8: the barcode the signer writes as `<P CD>`.
        barcode: item.barcode.as_deref().and_then(non_empty),
        excise_stamps: item.excise_stamps.clone(),
        qty_milli: item.quantity,
        unit: None,
        price_kop: item.price,
        sum_kop: item.sum,
        adjust_kop,
        tax_letters,
    })
}

/// «РЕШТА»: Σ `RM` of the receipt's payments; `None` when there is no change.
fn change_of(payments: &[CheckPayment]) -> Option<i64> {
    let change: i64 = payments.iter().filter_map(|p| p.rm).sum();
    (change > 0).then_some(change)
}

/// «ЗАОКРУГЛЕННЯ»: what the receipt was rounded by — `SMP` up (plus), `SMM` down (minus);
/// `None` when it was not.
fn rounding_of(payments: &[CheckPayment]) -> Option<i64> {
    let rounding: i64 = payments
        .iter()
        .map(|p| p.smp.unwrap_or(0) - p.smm.unwrap_or(0))
        .sum();
    (rounding != 0).then_some(rounding)
}

fn payment_of(p: &CheckPayment) -> Payment {
    let opt = |v: &Option<String>| v.as_deref().and_then(non_empty);
    let slip = Slip {
        merchant: opt(&p.pa),
        terminal: opt(&p.pb),
        fee_kop: p.pf,
        operation: opt(&p.pc),
        card: opt(&p.pd),
        payment_system: opt(&p.psnm),
        auth_code: opt(&p.pe),
        rrn: opt(&p.rrn),
    };
    Payment {
        class: pay_class(&p.type_code),
        form_name: p.name.clone(),
        sum_kop: p.sum,
        slip: (slip != Slip::default()).then_some(slip),
    }
}

/// The payment class of `<M T>`: `0` cash, anything else non-cash (protocol 2.1.7: «не 0 –
/// безготівкові форми оплати»; the converter writes `0` / `1` only). The tax service has no
/// "other" class, so [`PayClass::Other`] is never produced.
fn pay_class(type_code: &str) -> PayClass {
    if type_code.trim() == "0" {
        PayClass::Cash
    } else {
        PayClass::Cashless
    }
}

/// The receipt's tax rows as signed (`<E><TX>`): the VAT row of every group, then the excise
/// row of every group with an excise rate.
async fn receipt_taxes(
    check: &CheckPayload,
    letters: &mut Letters<'_>,
) -> Result<Vec<TaxLine>, PrintViewError> {
    let mut vat = Vec::with_capacity(check.tax_summaries.len());
    let mut levies = Vec::new();
    for t in &check.tax_summaries {
        let letter = letters.of(t.tx).await?;
        let turnover_kop = group_turnover(&check.items, t.tx)?;
        if is_nonzero_rate(&t.dtpr) {
            levies.push(TaxLine {
                kind: TaxKind::Levy {
                    name: levy_name(&t.dtpr).to_string(),
                },
                letter: letter.clone(),
                rate: TaxRate::Percent(t.dtpr.clone()),
                turnover_kop,
                tax_kop: t.dtsm,
            });
        }
        vat.push(TaxLine {
            kind: TaxKind::Vat,
            letter,
            rate: vat_rate(t.tx, &t.txpr),
            turnover_kop,
            tax_kop: t.txsm,
        });
    }
    vat.extend(levies);
    Ok(vat)
}

/// A group's taxable turnover on one receipt — the base the signer computed its tax on.
fn group_turnover(items: &[CheckItem], tx: i64) -> Result<i64, PrintViewError> {
    items
        .iter()
        .filter(|i| i.tax_group_1 == Some(tx))
        .try_fold(0i64, |acc, i| {
            taxable_sum(i).and_then(|s| acc.checked_add(s))
        })
        .ok_or_else(|| unreadable(format!("the turnover of tax group {tx} overflows")))
}

/// The VAT rate as printed: tax codes 8 / 9 / 10 by their legal wording (as the incumbent keys
/// them on the group number), otherwise the stored percentage.
fn vat_rate(tx: i64, txpr: &str) -> TaxRate {
    match tx {
        8 => TaxRate::NotSubject,
        9 => TaxRate::WithoutVat,
        10 => TaxRate::NotTaxable,
        _ => TaxRate::Percent(txpr.to_string()),
    }
}

/// Whether a report's tax row is a turnover subject to VAT: its VAT rate (`TXPR`) is not zero.
/// Decided by the stored rate alone, never by the group's number or letter, and an excise beside
/// it changes nothing: a rate of zero means "exempt" in the default table (`Б`, `ГБ`, `ДБ`, `Е`,
/// `Ж`, `З`), and a business that is not a VAT payer sells in such a group.
fn is_subject_to_vat(t: &PeriodTax) -> bool {
    is_nonzero_rate(&t.txpr)
}

/// A rate string (`"5.00"`) that is not zero — one that is a levy ([`Levy::of_rate`]).
fn is_nonzero_rate(rate: &str) -> bool {
    Levy::of_rate(rate).is_some()
}

fn non_empty(s: &str) -> Option<String> {
    (!s.trim().is_empty()).then(|| s.to_string())
}

#[derive(Deserialize)]
struct StoredServiceCash {
    amount_kop: i64,
}

fn service_amount(d: &DocumentView) -> Result<i64, PrintViewError> {
    serde_json::from_str::<StoredServiceCash>(&d.payload_json)
        .map(|s| s.amount_kop)
        .map_err(unreadable)
}

/// The stored cash-advance payload (`convert.rs`, `EpzOut`) — the fields printed.
#[derive(Deserialize)]
struct StoredCashAdvance {
    sum_kop: i64,
    pa: String,
    pb: String,
    pc: String,
    pd: String,
    pe: String,
    psnm: String,
    rrn: String,
}

fn cash_advance_of(d: &DocumentView) -> Result<CashAdvance, PrintViewError> {
    let s: StoredCashAdvance = serde_json::from_str(&d.payload_json).map_err(unreadable)?;
    let slip = Slip {
        merchant: non_empty(&s.pa),
        terminal: non_empty(&s.pb),
        // Not stored for a cash advance.
        fee_kop: None,
        operation: non_empty(&s.pc),
        card: non_empty(&s.pd),
        payment_system: non_empty(&s.psnm),
        auth_code: non_empty(&s.pe),
        rrn: non_empty(&s.rrn),
    };
    Ok(CashAdvance {
        comments_above: Vec::new(),
        sum_kop: s.sum_kop,
        slip: (slip != Slip::default()).then_some(slip),
        comments_below: Vec::new(),
    })
}

// ── reports ─────────────────────────────────────────────────────────────────

/// The closing cash of the Z's shift — known only once the shift is `CLOSED` (it is written at
/// the `Closing → Closed` edge; before that the row holds the opening anchor).
async fn closing_cash(
    main: &SqlitePool,
    fiscal_number: &str,
    d: &DocumentView,
) -> Result<Option<i64>, PrintViewError> {
    Ok(shift_drawer(main, fiscal_number, d)
        .await?
        .and_then(|drawer| drawer.closing_cash_kop))
}

/// The drawer of a document's shift, as a Z states it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShiftDrawer {
    /// The closing cash — `None` until the shift is `CLOSED` ([`closing_cash`]'s rule).
    pub closing_cash_kop: Option<i64>,
    /// `CARRY` / `RESET`: the mode the shift was opened in (migration 052).
    pub opening_cash_mode: String,
}

/// The [`ShiftDrawer`] of `d`'s shift; `None` when `d` names no shift of `fiscal_number`.
/// One pool read.
pub async fn shift_drawer(
    main: &SqlitePool,
    fiscal_number: &str,
    d: &DocumentView,
) -> Result<Option<ShiftDrawer>, PrintViewError> {
    let Some(shift_id) = d
        .shift_id
        .as_deref()
        .and_then(|s| <[u8; 16]>::try_from(s).ok())
    else {
        return Ok(None);
    };
    let shift = register_views::shift(main, fiscal_number, &shift_id)
        .await
        .map_err(unreadable)?;
    Ok(shift.map(|s| ShiftDrawer {
        closing_cash_kop: (s.state == "CLOSED").then_some(s.cash_balance_kop),
        opening_cash_mode: s.opening_cash_mode,
    }))
}

/// A Z / X report body from one Z body's totals.
async fn shift_report(
    t: &ZTotals,
    cash_in_safe_kop: Option<i64>,
    letters: &mut Letters<'_>,
) -> Result<ShiftReport, PrintViewError> {
    let (sales, returns) = sections(
        &t.payments,
        &t.tax_summaries,
        Some((t.sell_count, t.return_count)),
        t.return_count,
        letters,
    )
    .await?;
    let (service_in_kop, service_out_kop) = service_totals(&t.service_cash)?;
    Ok(ShiftReport {
        sales,
        returns,
        service_in_kop,
        service_out_kop,
        cash_in_safe_kop,
        advances: advances(t.cash_advances.as_ref())?,
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Direction {
    Sales,
    Returns,
}

/// The sales section and — when there were returns — the returns section. `counts` = the
/// receipt counts to print (`None` on the period report, which prints none).
async fn sections(
    payments: &[PeriodPayment],
    taxes: &[PeriodTax],
    counts: Option<(u64, u64)>,
    return_count: u64,
    letters: &mut Letters<'_>,
) -> Result<(ReportSection, Option<ReportSection>), PrintViewError> {
    let sales = section(
        payments,
        taxes,
        Direction::Sales,
        counts.map(|c| c.0),
        letters,
    )
    .await?;
    let had_returns = return_count > 0
        || payments.iter().any(|p| p.sum_out_kop != 0)
        || taxes.iter().any(|t| t.smo != 0 || t.txo != 0);
    let returns = if had_returns {
        Some(
            section(
                payments,
                taxes,
                Direction::Returns,
                counts.map(|c| c.1),
                letters,
            )
            .await?,
        )
    } else {
        None
    };
    Ok((sales, returns))
}

/// One direction of a report. `ОБІГ` / `ЗАГ. СУМА` = the sum over the payment forms (what the
/// Z reports per form). Tax rows as on a receipt ([`receipt_taxes`]): the VAT row of every
/// group with turnover, then the excise row of every such group whose excise ([`PeriodTax::dti`]
/// / `dto` — the signed Z's `DTI` / `DTO`) is not zero, under the receipt's levy name.
/// `ПОДАТОК` = the sum of all the tax rows printed, the excise included (the layout crate's
/// "total of the taxes").
///
/// `НЕ ОБКЛАДАЄТЬСЯ ПДВ` = the whole turnover less the turnover of the rows subject to VAT
/// ([`is_subject_to_vat`]), never below zero — so a line with no tax row at all is in it. The
/// whole turnover here is the goods' total BEFORE the cash rounding: the payments' total is
/// after it, a tax row's turnover before it, and a shift rounded up would otherwise show the
/// rounding as a turnover without VAT. Every value it needs is in a stored Z's own body, however
/// old.
async fn section(
    payments: &[PeriodPayment],
    taxes: &[PeriodTax],
    dir: Direction,
    receipt_count: Option<u64>,
    letters: &mut Letters<'_>,
) -> Result<ReportSection, PrintViewError> {
    let overflow = || unreadable("a report total overflows");
    let pick = |p: &PeriodPayment| match dir {
        Direction::Sales => p.sum_in_kop,
        Direction::Returns => p.sum_out_kop,
    };
    let report_payments: Vec<ReportPayment> = payments
        .iter()
        .filter(|p| pick(p) != 0)
        .map(|p| ReportPayment {
            class: pay_class(&p.type_code),
            form_name: p.name.clone(),
            sum_kop: pick(p),
        })
        .collect();
    let total_kop = report_payments
        .iter()
        .try_fold(0i64, |acc, p| acc.checked_add(p.sum_kop))
        .ok_or_else(overflow)?;
    let mut lines = Vec::new();
    let mut levies = Vec::new();
    let mut tax_total_kop = 0i64;
    let mut subject_to_vat_kop = 0i64;
    for t in taxes {
        let (turnover_kop, tax_kop, excise_kop) = match dir {
            Direction::Sales => (t.smi, t.txi, t.dti),
            Direction::Returns => (t.smo, t.txo, t.dto),
        };
        if turnover_kop == 0 && tax_kop == 0 {
            continue;
        }
        if is_subject_to_vat(t) {
            subject_to_vat_kop = subject_to_vat_kop
                .checked_add(turnover_kop)
                .ok_or_else(overflow)?;
        }
        if t.tx_short_form && !matches!(t.tx, 8..=10) {
            return Err(PrintViewError::NotPrintable(
                NotPrintable::TaxRateNotStored { tx: t.tx },
            ));
        }
        let letter = letters.of(t.tx).await?;
        let excise_kop = excise_kop.ok_or_else(|| {
            unreadable(format!(
                "the excise of tax group {} cannot be computed from its rates",
                t.tx
            ))
        })?;
        if excise_kop != 0 {
            levies.push(TaxLine {
                kind: TaxKind::Levy {
                    name: levy_name(&t.dtpr).to_string(),
                },
                letter: letter.clone(),
                rate: TaxRate::Percent(t.dtpr.clone()),
                turnover_kop,
                tax_kop: excise_kop,
            });
            tax_total_kop = tax_total_kop.checked_add(excise_kop).ok_or_else(overflow)?;
        }
        lines.push(TaxLine {
            kind: TaxKind::Vat,
            letter,
            rate: vat_rate(t.tx, &t.txpr),
            turnover_kop,
            tax_kop,
        });
        tax_total_kop = tax_total_kop.checked_add(tax_kop).ok_or_else(overflow)?;
    }
    lines.extend(levies);
    // The cash rounding of the direction's receipts, over the forms; no row when zero.
    let (mut down_kop, mut up_kop) = (0i64, 0i64);
    for p in payments {
        let (down, up) = match dir {
            Direction::Sales => (p.smim, p.smip),
            Direction::Returns => (p.smom, p.smop),
        };
        down_kop = down_kop.checked_add(down).ok_or_else(overflow)?;
        up_kop = up_kop.checked_add(up).ok_or_else(overflow)?;
    }
    let not_subject_to_vat_kop = total_kop
        .checked_add(down_kop)
        .and_then(|v| v.checked_sub(up_kop))
        .and_then(|v| v.checked_sub(subject_to_vat_kop))
        .ok_or_else(overflow)?
        .max(0);
    Ok(ReportSection {
        receipt_count,
        payments: report_payments,
        taxes: lines,
        total_kop,
        not_subject_to_vat_kop,
        tax_total_kop,
        rounding_down_kop: (down_kop != 0).then_some(down_kop),
        rounding_up_kop: (up_kop != 0).then_some(up_kop),
    })
}

/// (service cash in, service cash out) over the stored rows.
fn service_totals(rows: &[PeriodServiceCash]) -> Result<(i64, i64), PrintViewError> {
    rows.iter()
        .try_fold((0i64, 0i64), |(i, o), r| {
            Some((i.checked_add(r.sum_in_kop)?, o.checked_add(r.sum_out_kop)?))
        })
        .ok_or_else(|| unreadable("a service cash total overflows"))
}

fn advances(a: Option<&PeriodCashAdvances>) -> Result<Option<AdvanceTotals>, PrintViewError> {
    a.map(|a| {
        Ok(AdvanceTotals {
            count: u64::try_from(a.count).map_err(|_| unreadable("a negative advance count"))?,
            sum_kop: a.sum_kop,
        })
    })
    .transpose()
}

fn z_ref(z: &PeriodZ) -> Result<ZRef, PrintViewError> {
    let z_number = z
        .z_report_number
        .and_then(|n| u64::try_from(n).ok())
        .ok_or_else(|| unreadable(format!("Z report lnd {} has no number", z.local_number)))?;
    let day = NaiveDate::parse_from_str(&z.date, "%Y-%m-%d").map_err(unreadable)?;
    Ok(ZRef {
        z_number,
        date: LocalDate {
            year: u16::try_from(day.year()).map_err(unreadable)?,
            month: day.month() as u8,
            day: day.day() as u8,
        },
    })
}

// ── tax letters ─────────────────────────────────────────────────────────────

/// The tax letters by group number of one view — the signed document names the group, not its
/// letter. A stored document whose header snapshot recorded the register's letters (migration
/// 056) reads them from there, and ONLY there ([`Letters::recorded`]); everything else — the X
/// and the period report, a stored document whose snapshot recorded none (issued before letters
/// were recorded: the 056 backfill) — reads the register's current tax table ([`Letters::new`],
/// the one entry of [`FROM_CURRENT_SETTINGS`]), once per group per view.
struct Letters<'a> {
    secure: &'a SqlitePool,
    fiscal_number: &'a str,
    /// The letters the document recorded; `None` = the current table.
    recorded: Option<BTreeMap<i64, String>>,
    known: BTreeMap<i64, String>,
}

impl<'a> Letters<'a> {
    /// The register's current tax table.
    fn new(secure: &'a SqlitePool, fiscal_number: &'a str) -> Self {
        Letters {
            secure,
            fiscal_number,
            recorded: None,
            known: BTreeMap::new(),
        }
    }

    /// The letters a stored document recorded (`Some`), or — none recorded — the current table.
    fn recorded(
        secure: &'a SqlitePool,
        fiscal_number: &'a str,
        recorded: Option<BTreeMap<i64, String>>,
    ) -> Self {
        Letters {
            recorded,
            ..Letters::new(secure, fiscal_number)
        }
    }

    /// The letter of group `tx`. Recorded letters: the group's letter there, or — a group the
    /// document's snapshot does not hold — refused, never looked up in the current table.
    /// Current table: `tax_groups::find` returns a deactivated ("deleted") group as well, and
    /// nothing rewrites a letter, so an old receipt keeps its letter; only a group the table never
    /// held (no path of the product deletes a row) has none: refused. Never printed without its
    /// letter.
    async fn of(&mut self, tx: i64) -> Result<String, PrintViewError> {
        if let Some(recorded) = &self.recorded {
            return recorded
                .get(&tx)
                .map(|l| l.trim().to_string())
                .filter(|l| !l.is_empty())
                .ok_or(PrintViewError::NotPrintable(
                    NotPrintable::TaxLetterUnknown { tx },
                ));
        }
        if let Some(letter) = self.known.get(&tx) {
            return Ok(letter.clone());
        }
        let letter = tax_groups::find(self.secure, self.fiscal_number, tx)
            .await
            .map_err(unreadable)?
            .map(|g| g.letter.trim().to_string())
            .filter(|l| !l.is_empty())
            .ok_or(PrintViewError::NotPrintable(
                NotPrintable::TaxLetterUnknown { tx },
            ))?;
        self.known.insert(tx, letter.clone());
        Ok(letter)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signed_ts_parses_into_its_local_fields() {
        assert_eq!(
            parse_ts14("20261213093005"),
            Some(LocalDateTime {
                year: 2026,
                month: 12,
                day: 13,
                hour: 9,
                minute: 30,
                second: 5,
            })
        );
        for bad in [
            "2026121309300",
            "202612130930050",
            "2026121309300x",
            "20261313093005",
        ] {
            assert_eq!(parse_ts14(bad), None, "{bad}");
        }
    }

    #[test]
    fn the_signed_time_is_kyiv_local_across_daylight_saving() {
        // Winter: UTC+2; summer: UTC+3 — the signer's conversion, not a fixed offset.
        let winter = kyiv_local("2026-12-13T07:30:05Z").unwrap();
        assert_eq!((winter.day, winter.hour, winter.minute), (13, 9, 30));
        let summer = kyiv_local("2026-07-01T21:15:00Z").unwrap();
        assert_eq!((summer.day, summer.hour), (2, 0));
        assert!(kyiv_local("yesterday").is_err());
    }

    #[test]
    fn payment_class_is_cash_only_for_code_zero() {
        assert_eq!(pay_class("0"), PayClass::Cash);
        assert_eq!(pay_class("1"), PayClass::Cashless);
        assert_eq!(pay_class("3"), PayClass::Cashless);
    }

    #[test]
    fn tax_codes_8_9_10_print_their_wording_others_the_stored_rate() {
        assert_eq!(vat_rate(8, "0.00"), TaxRate::NotSubject);
        assert_eq!(vat_rate(9, "0.00"), TaxRate::WithoutVat);
        assert_eq!(vat_rate(10, "0.00"), TaxRate::NotTaxable);
        assert_eq!(vat_rate(1, "20.00"), TaxRate::Percent("20.00".into()));
        assert_eq!(vat_rate(11, "14.00"), TaxRate::Percent("14.00".into()));
    }

    /// An unreadable stored document says what could not be read, after its code — the
    /// detail is what the log line and the caller's `print_error` trail are read for.
    #[test]
    fn an_unreadable_refusal_names_what_could_not_be_read() {
        let e = unreadable("a Z report without its number");
        assert_eq!(e.to_string(), "unreadable: a Z report without its number");
        assert_eq!(
            PrintViewError::InvertedPeriod.to_string(),
            PrintViewError::InvertedPeriod.code(),
            "a refusal without a detail is its code alone"
        );
    }

    #[test]
    fn the_levy_at_seven_and_a_half_percent_is_the_pension_fund_every_other_an_excise() {
        for rate in ["7.5", "7.50", "07.500", " 7.5 "] {
            assert_eq!(levy_name(rate), "ПФ", "{rate:?}");
        }
        for rate in [
            "5.00", "5", "7", "7.05", "7.51", "17.5", "75", "0.75", "", "7.5.0",
        ] {
            assert_eq!(levy_name(rate), "АКЦ.ПОД.", "{rate:?}");
        }
    }

    #[test]
    fn a_rate_is_nonzero_when_any_digit_is() {
        assert!(!is_nonzero_rate("0.00"));
        assert!(!is_nonzero_rate(""));
        assert!(is_nonzero_rate("5.00"));
        assert!(is_nonzero_rate("0.75"));
    }

    /// Operator decision 2026-12-16: the ingress refuses a sale in an EXCISE group on a register
    /// not allowed to sell excisable goods. The guard judges the tax table's REAL rate; the paper
    /// prints the rate the signer wrote into `<TX DTPR>`. For 5 %, 7.5 %, 0 and an odd rate the
    /// two agree: the guard calls a group an excise exactly when its receipt prints an `АКЦ.ПОД.`
    /// row (the 7.5 % levy prints `ПФ` and needs no permission; a zero rate prints no levy row).
    #[test]
    fn the_excise_guard_and_the_printed_levy_row_agree_on_every_rate() {
        use crate::services::write_path::tax_summary::{
            derive_check_tax_summaries, ResolvedTaxGroup,
        };
        for (dtpr, is_excise) in [(5.0, true), (7.5, false), (0.0, false), (12.34, true)] {
            let groups = std::collections::HashMap::from([(
                4,
                ResolvedTaxGroup {
                    tx: 4,
                    txpr: 20.0,
                    dtpr,
                    txal: 2,
                    txty: 0,
                },
            )]);
            let item = CheckItem {
                code: "1".into(),
                name: "Товар".into(),
                price: 10_000,
                quantity: 1_000,
                sum: 10_000,
                tax_group_1: Some(4),
                ..CheckItem::default()
            };
            let signed = derive_check_tax_summaries(&[item], &groups).expect("the signer's rows");
            let printed_rate = &signed[0].dtpr;
            let prints_an_excise_row =
                is_nonzero_rate(printed_rate) && levy_name(printed_rate) == LEVY_NAME;
            assert_eq!(
                Levy::of_table_rate(dtpr) == Some(Levy::Excise),
                is_excise,
                "the guard on {dtpr}"
            );
            assert_eq!(
                prints_an_excise_row, is_excise,
                "the paper of {dtpr} (signed {printed_rate:?})"
            );
        }
        assert_eq!(Levy::of_table_rate(7.5), Some(Levy::PensionFund));
        assert_eq!(Levy::of_table_rate(0.0), None);
    }

    #[test]
    fn the_never_a_receipt_states_refuse_even_with_a_number() {
        for state in NEVER_A_RECEIPT {
            assert!(!printable_state(state, false, Some("123")), "{state}");
            assert!(!printable_state(state, true, Some("123")), "{state}");
        }
        assert!(printable_state("SENT", false, Some("123")));
        assert!(printable_state("ACK", false, Some("123")));
        assert!(!printable_state("SENDING", false, None));
        assert!(printable_state("OFFLINE_LOCAL_ACK", true, None));
        assert!(printable_state("SENDING", true, None));
        assert!(!printable_state(
            "REQUIRES_MANUAL_RECONCILIATION",
            true,
            None
        ));
        assert!(!printable_state(
            "REQUIRES_MANUAL_RECONCILIATION",
            false,
            Some("1")
        ));
    }

    #[test]
    fn error_codes_are_stable() {
        assert_eq!(
            PrintViewError::NotFound(Missing::Document).code(),
            "document_not_found"
        );
        assert_eq!(
            PrintViewError::NotPrintable(NotPrintable::NotIssued {
                state: "REJECTED".into()
            })
            .to_string(),
            "not_issued: REJECTED"
        );
    }

    /// Every field of the printed header is the document's own, the paper's, the product's — or
    /// an entry of THE list, [`FROM_CURRENT_SETTINGS`]. Exhaustive: a field added to
    /// `RegisterProfile` does not compile here until it is placed. Since migration 056 the
    /// header rows are the document's own (its header snapshot); the list holds the tax letter
    /// alone.
    #[test]
    fn every_header_field_is_the_documents_the_papers_or_on_the_list() {
        let RegisterProfile {
            org_name: _,      // the document's own: its header snapshot
            point_name: _,    // the document's own: its header snapshot
            address: _,       // the document's own: its header snapshot
            vat_number: _,    // the document's own: its header snapshot
            tax_number: _,    // the document's own: its header snapshot
            test_mode: _,     // the document's own: its header snapshot
            fiscal_number: _, // the document's own: `<DAT FN>`, the register it is found under
            product_line: _,  // the product's constant, PRODUCT_LINE
            footer_lines: _,  // the paper's (print settings)
            show_slip: _,     // the paper's (print settings)
            show_cashier: _,  // the paper's (D5: off)
        } = RegisterProfile::new("4000000055", "12345678");
        let listed: Vec<&str> = FROM_CURRENT_SETTINGS.iter().map(|(f, _)| *f).collect();
        assert_eq!(listed, ["tax letter"]);
        assert!(
            FROM_CURRENT_SETTINGS
                .iter()
                .all(|(_, why)| why.trim().len() > 10),
            "every entry says why"
        );
    }

    /// The refusals that carry a detail say it after their code: the document kind, the tax
    /// group.
    #[test]
    fn a_kind_or_tax_group_refusal_names_the_kind_or_the_group() {
        assert_eq!(
            PrintViewError::NotPrintable(NotPrintable::Kind {
                doc_type: "X_REPORT".into()
            })
            .to_string(),
            "kind_not_printable: X_REPORT"
        );
        assert_eq!(
            PrintViewError::NotPrintable(NotPrintable::TaxLetterUnknown { tx: 4 }).to_string(),
            "tax_letter_unknown: tax group 4"
        );
        assert_eq!(
            PrintViewError::NotPrintable(NotPrintable::TaxRateNotStored { tx: 5 }).to_string(),
            "tax_rate_not_stored: tax group 5"
        );
    }

    fn stored(hash: Option<Vec<u8>>) -> DocumentView {
        DocumentView {
            document_id: [1; 16],
            lnd: 7,
            doc_type: "SELL".into(),
            state: "ACK".into(),
            ruled_out: false,
            undelivered_for_good: false,
            business_ts: "2026-12-13T07:30:05Z".into(),
            total_sum_kop: Some(100),
            server_fiscal_no: Some("7000000001".into()),
            offline_code: None,
            offline_origin: false,
            payload_json: "{}".into(),
            signing_config_snapshot_id: None,
            shift_id: None,
            signed_by_cashier_id: None,
            unsigned_xml_sha256: hash,
            z_report_number: None,
            header_snapshot_id: None,
        }
    }

    /// The document's own hash is printed (offline control number, `mac`) only as the 32 bytes
    /// a SHA-256 is; any other length is a damaged row — refused as unreadable, never printed.
    /// (The schema's CHECK keeps such a row out of the ledger; this is the builder's own guard.)
    #[test]
    fn a_stored_hash_of_another_length_is_refused_not_printed() {
        assert_eq!(
            stamp_of(&stored(Some(vec![0xAB; 31]))),
            Err(PrintViewError::Unreadable("a 31-byte document hash".into()))
        );
        assert_eq!(
            stamp_of(&stored(Some(vec![0xAB; 33]))),
            Err(PrintViewError::Unreadable("a 33-byte document hash".into()))
        );
        let ok = stamp_of(&stored(Some(vec![0xAB; 32]))).expect("a 32-byte hash prints");
        assert_eq!(ok.doc_hash_hex, Some("ab".repeat(32)));
        assert_eq!(stamp_of(&stored(None)).unwrap().doc_hash_hex, None);
    }

    /// A one-connection in-memory secure database with the register's tax letters.
    async fn tax_table() -> SqlitePool {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .idle_timeout(None)
            .max_lifetime(None)
            .connect("sqlite::memory:")
            .await
            .expect("in-memory pool");
        sqlx::query(
            "CREATE TABLE tax_groups (fn TEXT, tx_num INTEGER, letter TEXT, dtpr REAL, \
             txpr REAL, txal INTEGER, txty INTEGER, is_active INTEGER, created_at TEXT)",
        )
        .execute(&pool)
        .await
        .expect("tax table");
        sqlx::query(
            "INSERT INTO tax_groups VALUES \
             ('4000000055', 1, 'А', 0.0, 20.0, 0, 0, 1, '2026-12-01'), \
             ('4000000055', 2, 'Б', 0.0, 0.0, 0, 0, 1, '2026-12-01'), \
             ('4000000055', 5, 'ГБ', 5.0, 0.0, 2, 0, 1, '2026-12-01'), \
             ('4000000055', 7, 'ДБ', 7.5, 0.0, 2, 0, 1, '2026-12-01'), \
             ('4000000055', 9, 'Ж', 0.0, 0.0, 0, 0, 1, '2026-12-01')",
        )
        .execute(&pool)
        .await
        .expect("tax letters");
        pool
    }

    /// A document's recorded letters are its only source: a group in them prints its recorded
    /// letter whatever the table says now; a group not in them is refused even when the table
    /// has it. None recorded → the table.
    #[tokio::test]
    async fn recorded_letters_are_the_only_source_of_a_document_that_has_them() {
        let pool = tax_table().await;
        let recorded = BTreeMap::from([(1, "Л".to_string()), (5, " ГБ ".to_string())]);
        let mut letters = Letters::recorded(&pool, "4000000055", Some(recorded));
        assert_eq!(
            letters.of(1).await,
            Ok("Л".to_string()),
            "not the table's А"
        );
        assert_eq!(
            letters.of(5).await,
            Ok("ГБ".to_string()),
            "trimmed as the table's"
        );
        assert_eq!(
            letters.of(7).await,
            Err(PrintViewError::NotPrintable(
                NotPrintable::TaxLetterUnknown { tx: 7 }
            )),
            "the table has group 7; the document did not record it"
        );
        let mut none_recorded = Letters::recorded(&pool, "4000000055", None);
        assert_eq!(none_recorded.of(1).await, Ok("А".to_string()));
        assert_eq!(none_recorded.of(7).await, Ok("ДБ".to_string()));
    }

    fn tax_row(tx: i64, short: bool, smi: i64, txi: i64, smo: i64, txo: i64) -> PeriodTax {
        PeriodTax {
            tx,
            tx_short_form: short,
            txpr: if short { String::new() } else { "20.00".into() },
            dtpr: if short { String::new() } else { "0.00".into() },
            txal: 0,
            txty: 0,
            smi,
            smo,
            txi,
            txo,
            // No excise: the short form writes none, and the full form here has no excise rate.
            dti: Some(0),
            dto: Some(0),
        }
    }

    fn cash(sum_in: i64, sum_out: i64) -> PeriodPayment {
        PeriodPayment {
            type_code: "0".into(),
            name: "Готівка".into(),
            sum_in_kop: sum_in,
            sum_out_kop: sum_out,
            ..Default::default()
        }
    }

    /// A STORED document's excise stamps are printed as stored, whatever their shape: documents
    /// issued before the ingress's stamp rule, and imported history, keep legacy stamps (Cyrillic
    /// look-alikes, odd lengths). Only the ingress and the cash console judge a stamp (operator
    /// ruling 2026-12-16); printing does not.
    #[tokio::test]
    async fn a_stored_stamp_of_any_shape_is_printed_as_stored() {
        let pool = tax_table().await;
        let mut letters = Letters::new(&pool, "4000000055");
        let stamps = vec!["АБВГ123456".to_string(), "ab 12".to_string()];
        let item = CheckItem {
            code: "1".into(),
            name: "Вино".into(),
            price: 10_000,
            quantity: 1_000,
            sum: 10_000,
            tax_group_1: Some(5),
            excise_stamps: stamps.clone(),
            ..CheckItem::default()
        };
        let line = line_of(&item, &mut letters).await.expect("a stored line");
        assert_eq!(line.excise_stamps, stamps);
        assert!(
            stamps
                .iter()
                .all(|s| !crate::runtime::ingress::convert::excise_stamp_is_well_formed(s)),
            "the ingress would refuse both today"
        );
    }

    /// A counted return opens the returns section by itself, even when it moved no money and
    /// no turnover (a return whose lines are discounted to nothing and that declares no
    /// payment): the count is printed, nothing is hidden.
    #[tokio::test]
    async fn a_counted_return_alone_opens_the_returns_section() {
        let pool = tax_table().await;
        let mut letters = Letters::new(&pool, "4000000055");
        let (sales, returns) = sections(
            &[cash(1000, 0)],
            &[tax_row(1, false, 1000, 167, 0, 0)],
            Some((1, 1)),
            1,
            &mut letters,
        )
        .await
        .expect("sections");
        assert_eq!((sales.total_kop, sales.taxes.len()), (1000, 1));
        let returns = returns.expect("a counted return opens the section");
        assert_eq!(returns.receipt_count, Some(1));
        assert!(returns.payments.is_empty() && returns.taxes.is_empty());
        assert_eq!((returns.total_kop, returns.tax_total_kop), (0, 0));
    }

    /// A tax row stored in the short form (signed without a tax snapshot) has no rate: refused,
    /// unless its code is 8 / 9 / 10, whose printed wording needs no rate.
    #[tokio::test]
    async fn a_short_form_tax_row_is_refused_unless_its_code_needs_no_rate() {
        let pool = tax_table().await;
        let mut letters = Letters::new(&pool, "4000000055");
        let refused = section(
            &[cash(1000, 0)],
            &[tax_row(5, true, 1000, 0, 0, 0)],
            Direction::Sales,
            Some(1),
            &mut letters,
        )
        .await;
        assert_eq!(
            refused,
            Err(PrintViewError::NotPrintable(
                NotPrintable::TaxRateNotStored { tx: 5 }
            ))
        );
        let printed = section(
            &[cash(1000, 0)],
            &[tax_row(9, true, 1000, 0, 0, 0)],
            Direction::Sales,
            Some(1),
            &mut letters,
        )
        .await
        .expect("code 9 needs no rate");
        assert_eq!(
            printed
                .taxes
                .iter()
                .map(|t| (t.letter.as_str(), &t.rate, t.turnover_kop))
                .collect::<Vec<_>>(),
            vec![("Ж", &TaxRate::WithoutVat, 1000)]
        );
    }

    // ── report excise ───────────────────────────────────────────────────────

    /// A Z body as the converter stores it, cash only, VAT zero in every group: the tax rows
    /// `(tx, txpr, dtpr, txal, smi, smo)`.
    fn z_body(rows: &[(i64, &str, &str, i64, i64, i64)]) -> String {
        let sum_in: i64 = rows.iter().map(|r| r.4).sum();
        let sum_out: i64 = rows.iter().map(|r| r.5).sum();
        let taxes: Vec<serde_json::Value> = rows
            .iter()
            .map(|&(tx, txpr, dtpr, txal, smi, smo)| {
                serde_json::json!({"tx": tx, "tx_short_form": false, "txpr": txpr, "txal": txal,
                                   "txty": 0, "dtpr": dtpr, "smi": smi, "smo": smo,
                                   "txi": 0, "txo": 0})
            })
            .collect();
        serde_json::json!({
            "payments": [{"name": "Готівка", "sum_in_kop": sum_in, "sum_out_kop": sum_out,
                          "type_code": "0"}],
            "tax_summaries": taxes,
            "sell_count": 2,
            "return_count": u32::from(sum_out != 0),
        })
        .to_string()
    }

    /// «ГБ» (group 5: VAT 0 %, excise 5 % inside the price) sold for 2.00 and returned for 1.00;
    /// «Ж» (group 9: no excise) sold for 3.00 — the shift of the 2026-12-15 rehearsal.
    fn excise_z_body() -> String {
        z_body(&[
            (5, "0.00", "5.00", 2, 200, 100),
            (9, "0.00", "0.00", 0, 300, 0),
        ])
    }

    /// `attr` of the `<TXS TX="tx">` row of the Z the SIGNER builds from `body` (its own parse
    /// and builder, `z_report_xml_from_json_for_testing`); `None` when the row does not carry it.
    fn signed_txs(body: &str, tx: i64, attr: &str) -> Option<i64> {
        let xml = crate::services::write_path::stage_sign::z_report_xml_from_json_for_testing(
            crate::xml::DocumentHeader::with_defaults(
                "4000000055",
                "12345678",
                1,
                "20261215100000",
                "",
            ),
            1,
            body,
        )
        .expect("the signer builds the Z");
        let xml: String = xml.iter().map(|&b| b as char).collect();
        let row = xml
            .split("<TXS ")
            .skip(1)
            .map(|s| s.split('>').next().unwrap_or_default())
            .find(|attrs| attrs.contains(&format!(" TX=\"{tx}\"")))
            .expect("the group's <TXS> row");
        let prefix = format!("{attr}=\"");
        row.split(' ')
            .find_map(|a| a.strip_prefix(prefix.as_str()))
            .map(|v| v.trim_end_matches('"').parse().expect("a number"))
    }

    type Row<'a> = (TaxKind, &'a str, TaxRate, i64, i64);

    /// `(kind, letter, rate, turnover, tax)` of every tax row of a report section, in order.
    fn rows(section: &ReportSection) -> Vec<Row<'_>> {
        section
            .taxes
            .iter()
            .map(|t| {
                (
                    t.kind.clone(),
                    t.letter.as_str(),
                    t.rate.clone(),
                    t.turnover_kop,
                    t.tax_kop,
                )
            })
            .collect()
    }

    fn levy(name: &str) -> TaxKind {
        TaxKind::Levy { name: name.into() }
    }

    fn pct(rate: &str) -> TaxRate {
        TaxRate::Percent(rate.into())
    }

    /// The X / Z report prints, per group with an excise, the excise row the signed Z carries —
    /// on sales its `DTI`, on returns its `DTO`, of the Z the signer builds from the SAME body.
    /// VAT rows first, then the excise rows (a receipt's order), under the receipt's levy name
    /// and rate; «Ж», with no excise rate, has none; `ПОДАТОК` counts the excise.
    #[tokio::test]
    async fn a_report_prints_the_excise_rows_the_signed_z_carries() {
        let pool = tax_table().await;
        let mut letters = Letters::new(&pool, "4000000055");
        let body = excise_z_body();
        let dti = signed_txs(&body, 5, "DTI").expect("the signed Z carries the sales excise");
        let dto = signed_txs(&body, 5, "DTO").expect("the signed Z carries the returns excise");
        assert_eq!(
            (dti, dto),
            (10, 5),
            "the fixture: 5 % inside 2.00 and inside 1.00"
        );
        assert_eq!(
            (signed_txs(&body, 9, "DTI"), signed_txs(&body, 9, "DTO")),
            (None, None),
            "no excise for «Ж» in the signed Z"
        );

        let totals = period_report::z_totals(&body).expect("the body reads");
        let report = shift_report(&totals, None, &mut letters)
            .await
            .expect("the report");
        assert_eq!(
            rows(&report.sales),
            vec![
                (TaxKind::Vat, "ГБ", pct("0.00"), 200, 0),
                (TaxKind::Vat, "Ж", TaxRate::WithoutVat, 300, 0),
                (levy("АКЦ.ПОД."), "ГБ", pct("5.00"), 200, dti),
            ]
        );
        let returns = report.returns.as_ref().expect("the shift had a return");
        assert_eq!(
            rows(returns),
            vec![
                (TaxKind::Vat, "ГБ", pct("0.00"), 100, 0),
                (levy("АКЦ.ПОД."), "ГБ", pct("5.00"), 100, dto),
            ]
        );
        assert_eq!(
            (report.sales.tax_total_kop, returns.tax_total_kop),
            (dti, dto),
            "ПОДАТОК = VAT 0 + the excise"
        );
    }

    /// The same report on paper (80 mm, 48 characters): the excise turnover row, the excise row
    /// with the signed Z's sum, and `ПОДАТОК` with the excise in it — sales and returns.
    #[tokio::test]
    async fn the_printed_report_shows_the_excise_and_counts_it_in_the_tax_total() {
        let pool = tax_table().await;
        let mut letters = Letters::new(&pool, "4000000055");
        let totals = period_report::z_totals(&excise_z_body()).expect("the body reads");
        let report = shift_report(&totals, None, &mut letters)
            .await
            .expect("the report");
        let doc = Document::XReport {
            at: parse_ts14("20261215120000").expect("a time"),
            x_number: None,
            shift_number: None,
            report,
        };
        let items = prro_print::layout(
            &doc,
            &RegisterProfile::new("4000000055", "12345678"),
            &LayoutOptions::default(),
        )
        .expect("the layout takes the view");
        let lines = prro_print::render_text(&items, Width::new(48).expect("a width"));
        let split = |label: &str, value: &str| {
            let pad = 48 - label.chars().count() - value.chars().count();
            format!("{label}{}{value}", " ".repeat(pad))
        };
        let block = |from: usize| {
            let at = from
                + lines[from..]
                    .iter()
                    .position(|l| l.starts_with("ОБІГ ГБ"))
                    .expect("a tax block");
            (
                at,
                lines[at..]
                    .iter()
                    .take_while(|l| !l.starts_with("ЗАГ. СУМА")),
            )
        };
        let (sales_at, sales) = block(0);
        assert_eq!(
            sales.cloned().collect::<Vec<_>>(),
            [
                split("ОБІГ ГБ", "2.00"),
                split("ОБІГ Ж", "3.00"),
                split("ОБІГ АКЦ.ПОД. ГБ=5.00%", "2.00"),
                split("ОБІГ", "5.00"),
                split("ПДВ ГБ=0.00%", "0.00"),
                split("ПДВ Ж=БЕЗ ПДВ", "0.00"),
                split("АКЦ.ПОД. ГБ=5.00%", "0.10"),
                split("НЕ ОБКЛАДАЄТЬСЯ ПДВ", "5.00"),
                split("ПОДАТОК", "0.10"),
            ]
        );
        let (_, returns) = block(sales_at + 1);
        assert_eq!(
            returns.cloned().collect::<Vec<_>>(),
            [
                split("ОБІГ ГБ", "1.00"),
                split("ОБІГ АКЦ.ПОД. ГБ=5.00%", "1.00"),
                split("ОБІГ", "1.00"),
                split("ПДВ ГБ=0.00%", "0.00"),
                split("АКЦ.ПОД. ГБ=5.00%", "0.05"),
                split("НЕ ОБКЛАДАЄТЬСЯ ПДВ", "1.00"),
                split("ПОДАТОК", "0.05"),
            ]
        );
    }

    // ── turnover not subject to VAT ─────────────────────────────────────────

    /// The turnover not subject to VAT of the sales and the returns of a stored Z body.
    async fn not_subject_to_vat(body: &str) -> (i64, Option<i64>) {
        let pool = tax_table().await;
        let mut letters = Letters::new(&pool, "4000000055");
        let totals = period_report::z_totals(body).expect("the body reads");
        let report = shift_report(&totals, None, &mut letters)
            .await
            .expect("the report");
        (
            report.sales.not_subject_to_vat_kop,
            report.returns.map(|r| r.not_subject_to_vat_kop),
        )
    }

    /// What is in the line and what is not, by the stored VAT rate alone: goods with a rate are
    /// not (an excise beside it or not), goods of a zero rate are — «Б», an excise only, a
    /// "without VAT" code, a register's own group — whatever the group's number; sales and
    /// returns each on their own turnover. The bodies are what any stored Z holds: one issued
    /// before the line existed gives the same figure.
    #[tokio::test]
    async fn the_turnover_not_subject_to_vat_leaves_out_every_group_with_a_vat_rate() {
        for (rows, want, what) in [
            (
                vec![(1, "20.00", "0.00", 0, 500, 100)],
                (0, Some(0)),
                "VAT goods only",
            ),
            (
                vec![(2, "0.00", "0.00", 0, 500, 100)],
                (500, Some(100)),
                "«Б» only: the whole turnover",
            ),
            (
                vec![
                    (1, "20.00", "0.00", 0, 500, 100),
                    (2, "0.00", "0.00", 0, 70, 30),
                ],
                (70, Some(30)),
                "«А» and «Б»: the part of «Б»",
            ),
            (
                vec![(1, "0.00", "0.00", 0, 500, 100)],
                (500, Some(100)),
                "a register's own zero rate, under any number",
            ),
            (
                vec![(9, "20.00", "0.00", 0, 500, 100)],
                (0, Some(0)),
                "a register's own rate, under any number",
            ),
            (
                vec![(1, "20.00", "5.00", 2, 500, 100)],
                (0, Some(0)),
                "VAT and an excise on one line",
            ),
            (
                vec![(5, "0.00", "5.00", 2, 500, 100)],
                (500, Some(100)),
                "an excise only",
            ),
            (
                vec![(9, "0.00", "0.00", 0, 500, 100)],
                (500, Some(100)),
                "a group without VAT",
            ),
            (
                vec![
                    (1, "20.00", "5.00", 2, 1000, 40),
                    (5, "0.00", "5.00", 2, 200, 7),
                    (9, "0.00", "0.00", 0, 30, 0),
                ],
                (230, Some(7)),
                "all of them in one shift",
            ),
        ] {
            assert_eq!(not_subject_to_vat(&z_body(&rows)).await, want, "{what}");
        }
    }

    /// A line with no tax group has no tax row in a Z: its turnover is in the payments only, and
    /// is not subject to VAT. (The ingress demands a group and the signer refuses one the
    /// register's table does not hold: such a body does not come from the gateway's own sales.)
    #[tokio::test]
    async fn a_turnover_with_no_tax_row_is_not_subject_to_vat() {
        let mut body: serde_json::Value =
            serde_json::from_str(&z_body(&[(1, "20.00", "0.00", 0, 500, 0)])).expect("json");
        body["payments"][0]["sum_in_kop"] = 750.into();
        assert_eq!(not_subject_to_vat(&body.to_string()).await, (250, None));
        body["tax_summaries"] = serde_json::json!([]);
        assert_eq!(not_subject_to_vat(&body.to_string()).await, (750, None));
        // Never below zero, whatever a body says.
        let mut less: serde_json::Value =
            serde_json::from_str(&z_body(&[(1, "20.00", "0.00", 0, 500, 0)])).expect("json");
        less["payments"][0]["sum_in_kop"] = 499.into();
        assert_eq!(not_subject_to_vat(&less.to_string()).await, (0, None));
    }

    /// The cash rounding is no turnover: a shift of VAT goods rounded up (or down) shows 0.00,
    /// and the goods without VAT their own total — on sales and on returns.
    #[tokio::test]
    async fn the_cash_rounding_is_not_a_turnover_without_vat() {
        let mut body: serde_json::Value = serde_json::from_str(&z_body(&[
            (1, "20.00", "0.00", 0, 5058, 2054),
            (9, "0.00", "0.00", 0, 300, 103),
        ]))
        .expect("json");
        let p = &mut body["payments"][0];
        // Sales: goods 53.58, up 0.05, down 0.03. Returns: goods 21.57, up 0.01, down 0.08.
        p["sum_in_kop"] = 5360.into();
        p["smip"] = 5.into();
        p["smim"] = 3.into();
        p["sum_out_kop"] = 2150.into();
        p["smop"] = 1.into();
        p["smom"] = 8.into();
        assert_eq!(
            not_subject_to_vat(&body.to_string()).await,
            (300, Some(103))
        );
    }

    /// An excise that comes to nothing (5 % inside 0.01) prints no row: the signed Z writes no
    /// `DTI` for it either. The group's VAT row stays.
    #[tokio::test]
    async fn an_excise_of_nothing_prints_no_row_as_the_signed_z_writes_none() {
        let pool = tax_table().await;
        let mut letters = Letters::new(&pool, "4000000055");
        let body = z_body(&[(5, "0.00", "5.00", 2, 1, 0)]);
        assert_eq!(
            signed_txs(&body, 5, "DTI"),
            None,
            "the signed Z writes none"
        );
        let totals = period_report::z_totals(&body).expect("the body reads");
        let report = shift_report(&totals, None, &mut letters)
            .await
            .expect("the report");
        assert_eq!(
            rows(&report.sales),
            vec![(TaxKind::Vat, "ГБ", pct("0.00"), 1, 0)]
        );
        assert_eq!(report.sales.tax_total_kop, 0);
    }

    /// The 7.5 % levy is the pension-fund charge on a report as on a receipt (`ПФ`, not
    /// `АКЦ.ПОД.`), with the sum the signed Z carries.
    #[tokio::test]
    async fn the_seven_and_a_half_percent_levy_prints_as_the_pension_fund_on_a_report() {
        let pool = tax_table().await;
        let mut letters = Letters::new(&pool, "4000000055");
        let body = z_body(&[(7, "0.00", "7.50", 2, 1075, 0)]);
        let dti = signed_txs(&body, 7, "DTI").expect("the signed Z carries the levy");
        assert_eq!(dti, 75, "the fixture: 7.5 % inside 10.75");
        let totals = period_report::z_totals(&body).expect("the body reads");
        let report = shift_report(&totals, None, &mut letters)
            .await
            .expect("the report");
        assert_eq!(
            rows(&report.sales),
            vec![
                (TaxKind::Vat, "ДБ", pct("0.00"), 1075, 0),
                (levy("ПФ"), "ДБ", pct("7.50"), 1075, dti),
            ]
        );
    }

    /// A row whose excise cannot be computed from its rates (only a hand-made body: the signer
    /// could not have built that Z) refuses the report — never an excise of 0 in its place.
    #[tokio::test]
    async fn a_row_whose_excise_cannot_be_computed_refuses_the_report() {
        let pool = tax_table().await;
        let mut letters = Letters::new(&pool, "4000000055");
        let totals = period_report::z_totals(&z_body(&[(5, "0.00", "", 2, 200, 0)]))
            .expect("the body reads");
        assert_eq!(totals.tax_summaries[0].dti, None);
        assert_eq!(
            shift_report(&totals, None, &mut letters).await,
            Err(PrintViewError::Unreadable(
                "the excise of tax group 5 cannot be computed from its rates".into()
            ))
        );
    }

    /// A short-form row (signed without a tax snapshot) has no excise — the signed Z writes
    /// none — so a code-9 row still prints its VAT wording, and no excise row.
    #[tokio::test]
    async fn a_short_form_row_has_no_excise_and_still_prints() {
        let pool = tax_table().await;
        let mut letters = Letters::new(&pool, "4000000055");
        let body = serde_json::json!({
            "payments": [{"name": "Готівка", "sum_in_kop": 300, "sum_out_kop": 0, "type_code": "0"}],
            "tax_summaries": [{"tx": 9, "tx_short_form": true, "txpr": "", "txal": 0, "txty": 0,
                               "dtpr": "", "smi": 300, "smo": 0, "txi": 0, "txo": 0}],
            "sell_count": 1,
            "return_count": 0,
        })
        .to_string();
        assert_eq!(signed_txs(&body, 9, "DTI"), None);
        let totals = period_report::z_totals(&body).expect("the body reads");
        let t = &totals.tax_summaries[0];
        assert_eq!((t.dti, t.dto), (Some(0), Some(0)));
        let report = shift_report(&totals, None, &mut letters)
            .await
            .expect("the report");
        assert_eq!(
            rows(&report.sales),
            vec![(TaxKind::Vat, "Ж", TaxRate::WithoutVat, 300, 0)]
        );
    }
}
