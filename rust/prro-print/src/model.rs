//! The input: a document view per document kind and the register's profile.
//!
//! Plain data, filled by the caller (the next slice maps the ledger onto it). Every amount is
//! an integer number of kopecks and every quantity an integer number of thousandths, exactly
//! as signed — the layout prints them and never recomputes them from each other. The only
//! arithmetic the layout does is summing the payments of one payment class and the receipt's
//! `ДО СПЛАТИ` (on a return — `СУМА`) = total + rounding (see [`Receipt::rounding_kop`]).

/// A local (Kyiv) calendar date and time, the same value as the signed document's `<TS>`.
///
/// No time-zone logic lives here: the caller converts the stored UTC instant exactly as the
/// signer does, so paper and signed document can never disagree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalDateTime {
    pub year: u16,
    pub month: u8,
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
}

impl LocalDateTime {
    /// True when every field is in its calendar range (day 1..=31, no leap-second).
    pub fn is_valid(&self) -> bool {
        self.date().is_valid() && self.hour < 24 && self.minute < 60 && self.second < 60
    }

    /// The date part.
    pub fn date(&self) -> LocalDate {
        LocalDate {
            year: self.year,
            month: self.month,
            day: self.day,
        }
    }
}

/// A local calendar date (period report bounds).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalDate {
    pub year: u16,
    pub month: u8,
    pub day: u8,
}

impl LocalDate {
    /// True when month is 1..=12 and day is 1..=31 (no per-month day check: the value comes
    /// from a real stored timestamp, this only guards against a garbled mapping).
    pub fn is_valid(&self) -> bool {
        (1..=12).contains(&self.month) && (1..=31).contains(&self.day)
    }
}

/// The document's printed fiscal number.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DocNumber {
    /// Issued online: the tax service's fiscal number (`server_fiscal_no`).
    Online(String),
    /// Issued offline: the offline fiscal number built from the tax service's offline code —
    /// never the gateway's own ordinal.
    Offline(String),
}

impl DocNumber {
    /// The number as printed.
    pub fn as_str(&self) -> &str {
        match self {
            DocNumber::Online(n) | DocNumber::Offline(n) => n,
        }
    }

    /// True for a document issued offline.
    pub fn is_offline(&self) -> bool {
        matches!(self, DocNumber::Offline(_))
    }
}

/// What every issued fiscal document carries on paper.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stamp {
    pub number: DocNumber,
    /// Kyiv-local business time, the signed `<TS>`.
    pub issued_at: LocalDateTime,
    /// Lower-case hex SHA-256 of this document's own unsigned XML (`unsigned_xml_sha256`) —
    /// 64 characters. Required for an offline receipt / cash advance (it is printed as the
    /// offline control number and goes into the link as `mac`); optional otherwise.
    pub doc_hash_hex: Option<String>,
    /// The cashier's name; printed only when [`RegisterProfile::show_cashier`] is on (D5).
    pub cashier: Option<String>,
}

/// The register's profile: header data and the per-register print settings. Every field that
/// stands for an operator decision says which one and carries the proposed default.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisterProfile {
    /// Row 1: name of the business. Empty → the line is skipped.
    pub org_name: String,
    /// Row 2: name of the point of sale. Empty → skipped.
    pub point_name: String,
    /// Row 3: address of the point of sale. Empty → skipped.
    pub address: String,
    /// Row 5: tax number, printed after `ІД` when there is no VAT number. Empty → skipped.
    pub tax_number: String,
    /// Row 4: VAT number, printed after `ПН` when present — the tax number then does not print.
    pub vat_number: Option<String>,
    /// Row 34: the register's fiscal number, after `ФН ПРРО`; also `fn` in the link.
    pub fiscal_number: String,
    /// Test server or training register: `ТЕСТОВИЙ ЧЕК` replaces the fiscal title.
    pub test_mode: bool,
    /// Row 35 (D3): the printed product name, under the title. **Legally required** on a
    /// receipt, but the product name is not decided yet, so the crate has **no default**:
    /// empty → the line is not printed and the receipt lacks row 35. A production profile
    /// must set it.
    pub product_line: String,
    /// The client's own editable footer text (D3, second half), printed under the product
    /// line on a sale receipt. Empty by default.
    pub footer_lines: Vec<String>,
    /// D5: print the cashier's name on receipts. Off (operator, 2026-12-12; not a legal
    /// requisite, the incumbent does not print it).
    pub show_cashier: bool,
    /// D6: print the card-slip block (rows 12–17). On by default (operator, 2026-12-12).
    pub show_slip: bool,
}

impl RegisterProfile {
    /// D5 default (operator, 2026-12-12).
    pub const DEFAULT_SHOW_CASHIER: bool = false;
    /// D6 default (operator, 2026-12-12).
    pub const DEFAULT_SHOW_SLIP: bool = true;

    /// A profile with the given register numbers, empty header texts and the proposed
    /// defaults for every operator decision.
    pub fn new(fiscal_number: impl Into<String>, tax_number: impl Into<String>) -> Self {
        RegisterProfile {
            org_name: String::new(),
            point_name: String::new(),
            address: String::new(),
            tax_number: tax_number.into(),
            vat_number: None,
            fiscal_number: fiscal_number.into(),
            test_mode: false,
            product_line: String::new(),
            footer_lines: Vec::new(),
            show_cashier: Self::DEFAULT_SHOW_CASHIER,
            show_slip: Self::DEFAULT_SHOW_SLIP,
        }
    }
}

/// One document, by kind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Document {
    /// Фіскальний чек (ФКЧ-1).
    Sale { stamp: Stamp, receipt: Receipt },
    /// Видатковий чек (ФКЧ-2).
    Return { stamp: Stamp, receipt: Receipt },
    /// Службове внесення.
    ServiceIn { stamp: Stamp, amount_kop: i64 },
    /// Службова видача.
    ServiceOut { stamp: Stamp, amount_kop: i64 },
    /// Чек видачі коштів держателю ЕПЗ (ФКЧ-4).
    CashAdvance { stamp: Stamp, advance: CashAdvance },
    /// Z report (fiscal, zeroes the day registers).
    ZReport {
        stamp: Stamp,
        z_number: u64,
        report: ShiftReport,
    },
    /// X report: not a fiscal document — no number, no online/offline mark.
    XReport {
        at: LocalDateTime,
        /// Printed after `X ЗВІТ #` when present.
        x_number: Option<u64>,
        /// Printed as `ЗМІНА № <n>` when present.
        shift_number: Option<u64>,
        report: ShiftReport,
    },
    /// Periodic report over a range of Z reports: a service document.
    PeriodReport {
        at: LocalDateTime,
        report: PeriodReport,
    },
    /// Відкриття зміни.
    ShiftOpen { stamp: Stamp },
    /// Початок переведення ПРРО в режим офлайн.
    OfflineBegin { stamp: Stamp },
    /// Завершення режиму офлайн.
    OfflineEnd { stamp: Stamp },
}

/// The body of a sale or a return.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Receipt {
    /// Comment lines above the items (incumbent `up1..up50`). The gateway cannot supply them
    /// yet (spec M5).
    pub comments_above: Vec<String>,
    pub lines: Vec<Line>,
    /// Comment lines below the items (incumbent `dn1..dn50`).
    pub comments_below: Vec<String>,
    pub payments: Vec<Payment>,
    /// Row 20: the receipt total after line adjustments, before rounding (`<E><SM>`). On a
    /// rounded return it prints as `ПРОМІЖНА СУМА`.
    pub total_kop: i64,
    /// Rows 21–22: one per tax row.
    pub taxes: Vec<TaxLine>,
    /// Row 23: the rounding, signed — added to the total to give `ДО СПЛАТИ`, on a return `СУМА`
    /// (negative when rounded down). `None` → no rounding row (a receipt that was not rounded).
    pub rounding_kop: Option<i64>,
    /// Row 25: change handed back for a cash payment. `None` → no row (spec M3).
    pub change_kop: Option<i64>,
}

/// One item line of a receipt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    /// Row 11: the item's name.
    pub name: String,
    /// The article code (the incumbent prints it where row 8 allows a barcode).
    pub code: Option<String>,
    /// Row 7: UKTZED code.
    pub uktzed: Option<String>,
    /// Row 8: the item's barcode (the signed `<P CD>`), printed after `ШК` when one was passed
    /// (operator, 2026-12-13). `None` → no line.
    pub barcode: Option<String>,
    /// Row 9: excise stamps, one printed line each.
    pub excise_stamps: Vec<String>,
    /// Row 6: quantity in thousandths (`1000` = 1).
    pub qty_milli: i64,
    /// Unit of measure, printed after the quantity when present (spec M4: not a requisite,
    /// not held today).
    pub unit: Option<String>,
    /// Row 6: unit price.
    pub price_kop: i64,
    /// Row 11: the line's value before its adjustment (quantity × price as signed).
    pub sum_kop: i64,
    /// Signed adjustment of the line: negative = discount (`ЗНИЖКА`), positive = surcharge
    /// (`НАЦІНКА`), zero = no row.
    pub adjust_kop: i64,
    /// Row 11: the tax letters printed after the line value, e.g. `А` or `БГ`.
    pub tax_letters: String,
}

/// The three payment classes of row 18.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PayClass {
    /// `ГОТІВКА`
    Cash,
    /// `БЕЗГОТІВКОВА`
    Cashless,
    /// `ІНШЕ`
    Other,
}

/// One payment of a receipt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Payment {
    pub class: PayClass,
    /// Row 19: the payment form's name (printed under a cashless / other payment of a sale).
    pub form_name: String,
    pub sum_kop: i64,
    /// Rows 12–17 for a card paid through a connected terminal.
    pub slip: Option<Slip>,
}

/// The card-slip data of rows 12–17 (incumbent `PA PB PF PC PD PSNM PE RRN`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Slip {
    /// Row 12: acquirer / merchant id, printed raw.
    pub merchant: Option<String>,
    /// Row 13: payment device id.
    pub terminal: Option<String>,
    /// Row 14: acquirer's fee.
    pub fee_kop: Option<i64>,
    /// Row 15: operation type, printed raw.
    pub operation: Option<String>,
    /// Row 16: the (masked) card.
    pub card: Option<String>,
    /// Row 17: payment system name.
    pub payment_system: Option<String>,
    /// Row 17: authorisation code.
    pub auth_code: Option<String>,
    /// Row 17: transaction code (RRN).
    pub rrn: Option<String>,
}

/// What kind of tax a tax row is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaxKind {
    /// Row 21: VAT, printed `ПДВ <letter>=<rate>`.
    Vat,
    /// Row 22: excise or another levy, printed `<name> <letter>=<rate>` — e.g. name `АКЦ.ПОД.`
    /// (the incumbent's abbreviation; the law allows abbreviations).
    Levy { name: String },
}

/// A tax rate as printed after `=`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaxRate {
    /// A percentage as configured, printed with a `%` suffix (e.g. `20.00` → `20.00%`).
    Percent(String),
    /// Tax code 8: `НЕОПОД.`
    NotSubject,
    /// Tax code 9: `БЕЗ ПДВ`
    WithoutVat,
    /// Tax code 10: `НЕ ОПОДАТКОВУЄТЬСЯ`
    NotTaxable,
}

/// One tax row: a receipt's tax line, or a report's turnover + tax per group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaxLine {
    pub kind: TaxKind,
    pub letter: String,
    pub rate: TaxRate,
    /// The taxed turnover (printed on reports as `ОБІГ <letter>`).
    pub turnover_kop: i64,
    /// The tax.
    pub tax_kop: i64,
}

/// The body of a cash advance to a cardholder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CashAdvance {
    pub comments_above: Vec<String>,
    /// ФКЧ-4 row 8: the sum paid out.
    pub sum_kop: i64,
    /// ФКЧ-4 rows 6–12.
    pub slip: Option<Slip>,
    pub comments_below: Vec<String>,
}

/// One payment form's total on a report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportPayment {
    pub class: PayClass,
    pub form_name: String,
    pub sum_kop: i64,
}

/// The totals of one direction (sales, or returns) on a Z / X / period report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportSection {
    /// `ЧЕКІВ ПРОДАЖУ` / `ЧЕКІВ ПОВЕРНЕННЯ` — the number of the direction's receipts. `None` →
    /// no row (the period report has none).
    pub receipt_count: Option<u64>,
    /// Per payment form; the layout groups them by class and prints each class's sum.
    pub payments: Vec<ReportPayment>,
    /// Per tax group: `ОБІГ <letter>` (turnover) and the tax row.
    pub taxes: Vec<TaxLine>,
    /// `ОБІГ` and `ЗАГ. СУМА` — the total (the incumbent prints the same value twice).
    pub total_kop: i64,
    /// `НЕ ОБКЛАДАЄТЬСЯ ПДВ` — the turnover of the lines that are not subject to VAT. Always
    /// printed, 0.00 too.
    pub not_subject_to_vat_kop: i64,
    /// `ПОДАТОК` — the total of the taxes.
    pub tax_total_kop: i64,
    /// `ЗАОК. В МЕНШИЙ БІК` when present.
    pub rounding_down_kop: Option<i64>,
    /// `ЗАОК. В БІЛЬШИЙ БІК` when present.
    pub rounding_up_kop: Option<i64>,
}

/// Cash advances to cardholders over the shift / period.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdvanceTotals {
    pub count: u64,
    pub sum_kop: i64,
}

/// The body of a Z or an X report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShiftReport {
    pub sales: ReportSection,
    /// `ПОВЕРНЕНІ` — `None` when there were no returns (the law asks for it only when
    /// non-zero).
    pub returns: Option<ReportSection>,
    pub service_in_kop: i64,
    pub service_out_kop: i64,
    /// `ГОТІВКА У СЕЙФІ` when known.
    pub cash_in_safe_kop: Option<i64>,
    /// Cash-advance lines, when there were any.
    pub advances: Option<AdvanceTotals>,
}

/// One end of a period report's range of Z reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ZRef {
    pub z_number: u64,
    pub date: LocalDate,
}

/// The body of a periodic report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeriodReport {
    /// The centered line under the title, e.g. `01.12.2026 - 11.12.2026`, as the caller words
    /// it.
    pub period_label: String,
    pub first: ZRef,
    pub last: ZRef,
    pub z_count: u64,
    pub sales: ReportSection,
    /// `ПОВЕРНЕНІ` — `None` when there were no returns; this report then prints the heading
    /// and a zero total.
    pub returns: Option<ReportSection>,
    pub advances: Option<AdvanceTotals>,
}
