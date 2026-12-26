//! Document view → ordered print items. One function per document kind.
//!
//! The order of blocks is the incumbent's (spec 1.3–1.9) with the spec's deliberate
//! differences (5.1): proper Ukrainian `І`; no trailing `#` on free-text lines; word wrap
//! (in the renderer); titles and `СУМА` / `ДО СПЛАТИ` flagged bold; the offline hash line
//! kept; `ДО СПЛАТИ` always printed on a sale; the product line is part of the items; no
//! cashier line unless the profile turns it on (D5).
//!
//! Comments `ФКЧ-1 row N` name the legal requisite a block carries (Положення, наказ № 13).

use std::fmt;

use crate::labels as lbl;
use crate::link::check_link;
use crate::model::{
    AdvanceTotals, CashAdvance, Document, Line, LocalDateTime, PayClass, Payment, PeriodReport,
    Receipt, RegisterProfile, ReportSection, ShiftReport, Slip, Stamp, TaxKind, TaxLine, TaxRate,
};
use crate::text::{money, paper_date, paper_time, quantity, PrintItem};

/// Per-call options (the per-register settings live in [`RegisterProfile`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayoutOptions {
    /// D4: a centered `КОПІЯ` under the header. Off — no mark on a reprint (operator,
    /// 2026-12-12; the incumbent never marks one, the law has no rule).
    pub copy: bool,
    /// Paper feed at the end (0 → no `Feed` item). Default 3.
    pub feed_lines: u8,
    /// A `Cut` item at the end. Default on.
    pub cut: bool,
}

impl LayoutOptions {
    /// D4 default.
    pub const DEFAULT_COPY: bool = false;
}

impl Default for LayoutOptions {
    fn default() -> Self {
        LayoutOptions {
            copy: Self::DEFAULT_COPY,
            feed_lines: 3,
            cut: true,
        }
    }
}

/// Why a document view cannot be laid out. A caller answers with [`LayoutError::code`] and
/// prints nothing rather than a receipt missing a requisite.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayoutError {
    /// The document number is empty.
    EmptyNumber,
    /// An offline receipt / cash advance without its hash: row 32 (offline control number)
    /// and the link's `mac` cannot be printed.
    OfflineWithoutHash,
    /// The hash is not 64 lower-case hex characters.
    BadHash,
    /// A date or time field is out of range.
    BadDateTime,
}

impl LayoutError {
    /// A stable machine code.
    pub fn code(&self) -> &'static str {
        match self {
            LayoutError::EmptyNumber => "empty_number",
            LayoutError::OfflineWithoutHash => "offline_without_hash",
            LayoutError::BadHash => "bad_hash",
            LayoutError::BadDateTime => "bad_date_time",
        }
    }
}

impl fmt::Display for LayoutError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}

impl std::error::Error for LayoutError {}

/// The check link of a document that carries a QR (sale, return, cash advance); `None` for
/// every other kind.
pub fn link_for(doc: &Document, fiscal_number: &str) -> Option<String> {
    let (stamp, sum_kop) = match doc {
        Document::Sale { stamp, receipt } | Document::Return { stamp, receipt } => {
            (stamp, receipt.total_kop)
        }
        Document::CashAdvance { stamp, advance } => (stamp, advance.sum_kop),
        _ => return None,
    };
    Some(check_link(
        fiscal_number,
        &stamp.number,
        &stamp.issued_at,
        sum_kop,
        stamp.doc_hash_hex.as_deref(),
    ))
}

/// Lay out one document. Same input → same items.
pub fn layout(
    doc: &Document,
    profile: &RegisterProfile,
    opts: &LayoutOptions,
) -> Result<Vec<PrintItem>, LayoutError> {
    validate(doc)?;
    // No logo in this version (operator, 2026-12-12; D8).
    let mut out: Vec<PrintItem> = Vec::new();
    header(&mut out, profile);
    if opts.copy {
        out.push(PrintItem::center(lbl::COPY));
    }
    match doc {
        Document::Sale { stamp, receipt } => receipt_doc(&mut out, doc, profile, stamp, receipt),
        Document::Return { stamp, receipt } => receipt_doc(&mut out, doc, profile, stamp, receipt),
        Document::ServiceIn { stamp, amount_kop } => {
            service_cash(&mut out, profile, stamp, lbl::SERVICE_IN, *amount_kop)
        }
        Document::ServiceOut { stamp, amount_kop } => {
            service_cash(&mut out, profile, stamp, lbl::SERVICE_OUT, *amount_kop)
        }
        Document::CashAdvance { stamp, advance } => {
            cash_advance(&mut out, doc, profile, stamp, advance)
        }
        Document::ZReport {
            stamp,
            z_number,
            report,
        } => z_report(&mut out, profile, stamp, *z_number, report),
        Document::XReport {
            at,
            x_number,
            shift_number,
            report,
        } => x_report(&mut out, profile, at, *x_number, *shift_number, report),
        Document::PeriodReport { at, report } => period_report(&mut out, profile, at, report),
        Document::ShiftOpen { stamp } => service_doc(&mut out, profile, stamp, lbl::SHIFT_OPEN),
        Document::OfflineBegin { stamp } => {
            service_doc(&mut out, profile, stamp, lbl::OFFLINE_BEGIN)
        }
        Document::OfflineEnd { stamp } => service_doc(&mut out, profile, stamp, lbl::OFFLINE_END),
    }
    if opts.feed_lines > 0 {
        out.push(PrintItem::Feed {
            lines: opts.feed_lines,
        });
    }
    if opts.cut {
        out.push(PrintItem::Cut);
    }
    Ok(out)
}

// ── validation ──────────────────────────────────────────────────────────────

fn validate(doc: &Document) -> Result<(), LayoutError> {
    match doc {
        Document::Sale { stamp, .. }
        | Document::Return { stamp, .. }
        | Document::CashAdvance { stamp, .. } => validate_stamp(stamp, true),
        Document::ServiceIn { stamp, .. }
        | Document::ServiceOut { stamp, .. }
        | Document::ZReport { stamp, .. }
        | Document::ShiftOpen { stamp }
        | Document::OfflineBegin { stamp }
        | Document::OfflineEnd { stamp } => validate_stamp(stamp, false),
        Document::XReport { at, .. } => valid_at(at),
        Document::PeriodReport { at, report } => {
            valid_at(at)?;
            if report.first.date.is_valid() && report.last.date.is_valid() {
                Ok(())
            } else {
                Err(LayoutError::BadDateTime)
            }
        }
    }
}

fn valid_at(at: &LocalDateTime) -> Result<(), LayoutError> {
    if at.is_valid() {
        Ok(())
    } else {
        Err(LayoutError::BadDateTime)
    }
}

fn validate_stamp(stamp: &Stamp, prints_offline_hash: bool) -> Result<(), LayoutError> {
    if stamp.number.as_str().trim().is_empty() {
        return Err(LayoutError::EmptyNumber);
    }
    valid_at(&stamp.issued_at)?;
    match &stamp.doc_hash_hex {
        Some(h) if !is_hash_hex(h) => Err(LayoutError::BadHash),
        None if prints_offline_hash && stamp.number.is_offline() => {
            Err(LayoutError::OfflineWithoutHash)
        }
        _ => Ok(()),
    }
}

fn is_hash_hex(h: &str) -> bool {
    h.len() == 64 && h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

// ── shared blocks ───────────────────────────────────────────────────────────

/// ФКЧ-1 rows 1–5 (reports: постанова № 199 п. 18). Each line centered; an empty one is
/// skipped — the paper does not invent it; the gateway says so in the register's status
/// (`HEADER_INCOMPLETE`). A VAT payer's header carries `ПН`, everybody else's `ІД`: never both.
fn header(out: &mut Vec<PrintItem>, p: &RegisterProfile) {
    for text in [&p.org_name, &p.point_name, &p.address] {
        // Rows 1, 2, 3.
        if !text.trim().is_empty() {
            out.push(PrintItem::center(text.trim()));
        }
    }
    // Row 4: VAT payers.
    if let Some(vat) = p.vat_number.as_deref().filter(|v| !v.trim().is_empty()) {
        out.push(PrintItem::center(format!(
            "{} {}",
            lbl::VAT_NUMBER,
            vat.trim()
        )));
    } else if !p.tax_number.trim().is_empty() {
        // Row 5: everybody else.
        out.push(PrintItem::center(format!(
            "{} {}",
            lbl::TAX_NUMBER,
            p.tax_number.trim()
        )));
    }
}

/// D5: the cashier's line on a receipt, only when the profile turns it on.
fn cashier(out: &mut Vec<PrintItem>, p: &RegisterProfile, stamp: &Stamp) {
    if !p.show_cashier {
        return;
    }
    if let Some(name) = stamp.cashier.as_deref().filter(|n| !n.trim().is_empty()) {
        out.push(PrintItem::split(lbl::CASHIER, name.trim()));
    }
}

/// Comment lines above the body: a separator before the first one.
fn comments_above(out: &mut Vec<PrintItem>, lines: &[String]) {
    if !lines.is_empty() {
        out.push(PrintItem::Separator);
        out.extend(lines.iter().map(PrintItem::left));
    }
}

/// Rows 12–17 (ФКЧ-4 rows 6–12), each line only when its value is present; a separator before
/// the first line of the block.
fn slip_block<'a>(out: &mut Vec<PrintItem>, slips: impl IntoIterator<Item = &'a Slip>) {
    let mut lines: Vec<String> = Vec::new();
    for s in slips {
        let mut push = |label: &str, v: &Option<String>| {
            if let Some(v) = v.as_deref().filter(|v| !v.trim().is_empty()) {
                lines.push(format!("{label}{}", v.trim()));
            }
        };
        push("", &s.merchant); // row 12
        push(lbl::SLIP_TERMINAL, &s.terminal); // row 13
        if let Some(fee) = s.fee_kop {
            // row 14
            lines.push(format!("{}{} {}", lbl::SLIP_FEE, money(fee), lbl::CURRENCY));
        }
        let mut push = |label: &str, v: &Option<String>| {
            if let Some(v) = v.as_deref().filter(|v| !v.trim().is_empty()) {
                lines.push(format!("{label}{}", v.trim()));
            }
        };
        push("", &s.operation); // row 15
        push(lbl::SLIP_CARD, &s.card); // row 16
        push(lbl::SLIP_PAYMENT_SYSTEM, &s.payment_system); // row 17
        push(lbl::SLIP_AUTH_CODE, &s.auth_code); // row 17
        push(lbl::SLIP_RRN, &s.rrn); // row 17
    }
    if !lines.is_empty() {
        out.push(PrintItem::Separator);
        out.extend(lines.into_iter().map(PrintItem::left));
    }
}

fn rate_text(rate: &TaxRate) -> String {
    match rate {
        TaxRate::Percent(p) => format!("{}%", p.trim()),
        TaxRate::NotSubject => lbl::RATE_NOT_SUBJECT.to_string(),
        TaxRate::WithoutVat => lbl::RATE_WITHOUT_VAT.to_string(),
        TaxRate::NotTaxable => lbl::RATE_NOT_TAXABLE.to_string(),
    }
}

/// Rows 21–22: `ПДВ А=20.00%`, `АКЦ.ПОД. Г=5.00%`.
fn tax_label(t: &TaxLine) -> String {
    match &t.kind {
        TaxKind::Vat => format!("{} {}={}", lbl::VAT, t.letter, rate_text(&t.rate)),
        TaxKind::Levy { name } => format!("{} {}={}", name, t.letter, rate_text(&t.rate)),
    }
}

/// Report turnover label: `ОБІГ А`, `ОБІГ АКЦ.ПОД. Г=5.00%`.
fn turnover_label(t: &TaxLine) -> String {
    match &t.kind {
        TaxKind::Vat => format!("{} {}", lbl::TURNOVER, t.letter),
        TaxKind::Levy { .. } => format!("{} {}", lbl::TURNOVER, tax_label(t)),
    }
}

fn class_label(c: PayClass) -> &'static str {
    match c {
        PayClass::Cash => lbl::PAY_CASH,
        PayClass::Cashless => lbl::PAY_CASHLESS,
        PayClass::Other => lbl::PAY_OTHER,
    }
}

/// Row 19: a payment form's name under its class, indented by one space as the incumbent
/// does, so it reads as part of the class line above.
fn form_line(name: &str) -> String {
    format!(" {}", name.trim())
}

fn with_currency(kop: i64) -> String {
    format!("{} {}", money(kop), lbl::CURRENCY)
}

/// The number line, right-aligned: `ЧЕК № <n>` on a receipt (row 26), the bare number
/// elsewhere (the incumbent's layout).
fn number_line(out: &mut Vec<PrintItem>, stamp: &Stamp, check_prefix: bool) {
    let n = stamp.number.as_str().trim();
    out.push(PrintItem::right(if check_prefix {
        format!("{} {n}", lbl::CHECK_NO)
    } else {
        n.to_string()
    }));
}

/// Row 27: `DD.MM.YYYY` … `HH-MM-SS`.
fn date_line(out: &mut Vec<PrintItem>, at: &LocalDateTime) {
    out.push(PrintItem::split(paper_date(&at.date()), paper_time(at)));
}

/// Row 31: the mode the document was created in, lower case as the law writes it.
fn mode_line(out: &mut Vec<PrintItem>, stamp: &Stamp) {
    out.push(PrintItem::right(if stamp.number.is_offline() {
        lbl::OFFLINE
    } else {
        lbl::ONLINE
    }));
}

/// Row 32: the offline control number — this document's hash, centered.
fn offline_hash_line(out: &mut Vec<PrintItem>, stamp: &Stamp) {
    if stamp.number.is_offline() {
        if let Some(h) = &stamp.doc_hash_hex {
            out.push(PrintItem::center(h.as_str()));
        }
    }
}

/// Row 34: `ФН ПРРО` … register fiscal number.
fn fn_line(out: &mut Vec<PrintItem>, p: &RegisterProfile) {
    out.push(PrintItem::split(lbl::REGISTER_FN, p.fiscal_number.trim()));
}

/// Row 35 (second half): the product name, when the operator has set it (D3).
fn product_line(out: &mut Vec<PrintItem>, p: &RegisterProfile) {
    if !p.product_line.trim().is_empty() {
        out.push(PrintItem::center(p.product_line.trim()));
    }
}

// ── sale / return (ФКЧ-1 / ФКЧ-2) ───────────────────────────────────────────

fn item_lines(out: &mut Vec<PrintItem>, line: &Line) {
    // Row 6: quantity × unit price — always, also for quantity 1 (as the incumbent).
    let qty = match line.unit.as_deref().filter(|u| !u.trim().is_empty()) {
        Some(unit) => format!(
            "{} {} {}",
            quantity(line.qty_milli),
            unit.trim(),
            lbl::QTY_TIMES
        ),
        None => format!("{} {}", quantity(line.qty_milli), lbl::QTY_TIMES),
    };
    out.push(PrintItem::split(qty, money(line.price_kop)));
    // Row 7: UKTZED.
    if let Some(u) = line.uktzed.as_deref().filter(|u| !u.trim().is_empty()) {
        out.push(PrintItem::left(u.trim()));
    }
    // Row 8: the barcode, labelled, only when one was passed — right after row 7, or in its
    // place when the item has no UKTZED code (operator, 2026-12-13).
    if let Some(b) = line.barcode.as_deref().filter(|b| !b.trim().is_empty()) {
        out.push(PrintItem::left(format!("{} {}", lbl::BARCODE, b.trim())));
    }
    // The article code, unlabelled, as the incumbent prints it (not a requisite of the form):
    // after the barcode, before row 9 (operator, 2026-12-13).
    if let Some(c) = line.code.as_deref().filter(|c| !c.trim().is_empty()) {
        out.push(PrintItem::left(c.trim()));
    }
    // Row 9: excise stamps, one labelled line each.
    for stamp in line.excise_stamps.iter().filter(|s| !s.trim().is_empty()) {
        out.push(PrintItem::left(format!(
            "{} {}",
            lbl::EXCISE_STAMP,
            stamp.trim()
        )));
    }
    // Row 11: name, value, tax letter(s).
    let letters = line.tax_letters.trim();
    let value = |kop: i64| {
        if letters.is_empty() {
            money(kop)
        } else {
            format!("{} {letters}", money(kop))
        }
    };
    out.push(PrintItem::split(line.name.trim(), value(line.sum_kop)));
    // The line's discount / surcharge.
    if line.adjust_kop < 0 {
        out.push(PrintItem::split(lbl::DISCOUNT, value(line.adjust_kop)));
    } else if line.adjust_kop > 0 {
        out.push(PrintItem::split(lbl::SURCHARGE, value(line.adjust_kop)));
    }
}

/// Rows 18–19. Cash: the class total. Cashless / other: on a sale one line per payment with
/// the form's name under it (the incumbent's default `CheckPayForms = 2`); on a return the
/// class total only.
fn receipt_payments(out: &mut Vec<PrintItem>, payments: &[Payment], is_return: bool) {
    let of = |c: PayClass| payments.iter().filter(move |p| p.class == c);
    if of(PayClass::Cash).next().is_some() {
        let sum: i64 = of(PayClass::Cash).map(|p| p.sum_kop).sum();
        out.push(PrintItem::split(lbl::PAY_CASH, with_currency(sum)));
    }
    for class in [PayClass::Cashless, PayClass::Other] {
        if of(class).next().is_none() {
            continue;
        }
        if is_return {
            let sum: i64 = of(class).map(|p| p.sum_kop).sum();
            out.push(PrintItem::split(class_label(class), with_currency(sum)));
            continue;
        }
        for p in of(class) {
            out.push(PrintItem::split(
                class_label(class),
                with_currency(p.sum_kop),
            ));
            if !p.form_name.trim().is_empty() {
                out.push(PrintItem::left(form_line(&p.form_name)));
            }
        }
    }
}

fn receipt_doc(
    out: &mut Vec<PrintItem>,
    doc: &Document,
    p: &RegisterProfile,
    stamp: &Stamp,
    r: &Receipt,
) {
    let is_return = matches!(doc, Document::Return { .. });
    cashier(out, p, stamp);
    comments_above(out, &r.comments_above);
    out.push(PrintItem::Separator);
    // Rows 6–11, per item.
    for line in &r.lines {
        item_lines(out, line);
    }
    // Rows 12–17 (connected terminal), when the profile prints the slip (D6).
    if p.show_slip {
        slip_block(out, r.payments.iter().filter_map(|pay| pay.slip.as_ref()));
    }
    out.extend(r.comments_below.iter().map(PrintItem::left));
    out.push(PrintItem::Separator);
    // Rows 18–19.
    receipt_payments(out, &r.payments, is_return);
    out.push(PrintItem::Separator);
    let after_rounding = r.total_kop + r.rounding_kop.unwrap_or(0);
    // Row 20: a sale's total before rounding. ФКЧ-2 row 19: what a return hands out — after
    // rounding, the goods' total and the rounding standing above it as its interim calculation
    // (section I point 5; the form has no row for them).
    let total = if is_return {
        if let Some(rnd) = r.rounding_kop {
            out.push(PrintItem::split(
                lbl::INTERIM_TOTAL,
                with_currency(r.total_kop),
            ));
            out.push(PrintItem::split(lbl::ROUNDING, money(rnd)));
        }
        after_rounding
    } else {
        r.total_kop
    };
    out.push(PrintItem::split_bold(lbl::TOTAL, with_currency(total)));
    // Rows 21–22.
    for t in &r.taxes {
        out.push(PrintItem::split(tax_label(t), money(t.tax_kop)));
    }
    // Rows 23 (when the view carries a rounding) and 24 (always): a sale only.
    if !is_return {
        if let Some(rnd) = r.rounding_kop {
            out.push(PrintItem::split(lbl::ROUNDING, money(rnd)));
        }
        out.push(PrintItem::split_bold(
            lbl::TO_PAY,
            with_currency(after_rounding),
        ));
    }
    // Row 25: change for a cash payment, when the view carries it.
    if let Some(change) = r.change_kop {
        out.push(PrintItem::split(lbl::CHANGE, with_currency(change)));
    }
    number_line(out, stamp, true); // row 26 (ФКЧ-2 row 22)
    date_line(out, &stamp.issued_at); // row 27 (ФКЧ-2 row 23)
    if let Some(link) = link_for(doc, &p.fiscal_number) {
        out.push(PrintItem::Qr { content: link }); // row 29 (ФКЧ-2 row 25)
    }
    mode_line(out, stamp); // row 31 (ФКЧ-2 row 27)
    offline_hash_line(out, stamp); // row 32 (ФКЧ-2 row 28)
    fn_line(out, p); // row 34 (ФКЧ-2 row 30)
    if is_return {
        out.push(PrintItem::center_bold(lbl::TITLE_RETURN)); // ФКЧ-2 row 31
    }
    if p.test_mode {
        out.push(PrintItem::center_bold(lbl::TITLE_TEST));
    } else if !is_return {
        out.push(PrintItem::center_bold(lbl::TITLE_SALE)); // row 35
    }
    product_line(out, p); // row 35 (ФКЧ-2 row 31): the producer's name
    if !is_return {
        out.extend(p.footer_lines.iter().map(PrintItem::center));
    }
}

// ── service cash in / out (Порядок ПРРО IV.9; the incumbent's layout) ───────

fn service_cash(
    out: &mut Vec<PrintItem>,
    p: &RegisterProfile,
    stamp: &Stamp,
    label: &str,
    amount_kop: i64,
) {
    out.push(PrintItem::Separator);
    out.push(PrintItem::split(label, money(amount_kop)));
    number_line(out, stamp, false);
    date_line(out, &stamp.issued_at);
    mode_line(out, stamp);
    fn_line(out, p);
    out.push(PrintItem::center_bold(lbl::TITLE_SERVICE));
    out.push(PrintItem::center_bold(if p.test_mode {
        lbl::TITLE_TEST
    } else {
        lbl::TITLE_SALE
    }));
    product_line(out, p);
}

// ── cash advance to a cardholder (ФКЧ-4) ────────────────────────────────────

fn cash_advance(
    out: &mut Vec<PrintItem>,
    doc: &Document,
    p: &RegisterProfile,
    stamp: &Stamp,
    a: &CashAdvance,
) {
    cashier(out, p, stamp);
    comments_above(out, &a.comments_above);
    out.push(PrintItem::Separator);
    // ФКЧ-4 row 8.
    out.push(PrintItem::split(
        lbl::CASH_ADVANCE_OPERATION,
        format!("{} {}", money(a.sum_kop), lbl::CURRENCY_UPPER),
    ));
    // ФКЧ-4 rows 6, 7, 9–12 — under the same switch as on a receipt (the incumbent's).
    if p.show_slip {
        slip_block(out, a.slip.iter());
    }
    out.extend(a.comments_below.iter().map(PrintItem::left));
    out.push(PrintItem::Separator);
    number_line(out, stamp, false); // ФКЧ-4 row 13
    date_line(out, &stamp.issued_at); // ФКЧ-4 row 13
    if let Some(link) = link_for(doc, &p.fiscal_number) {
        out.push(PrintItem::Qr { content: link }); // ФКЧ-4 row 14
    }
    mode_line(out, stamp);
    offline_hash_line(out, stamp);
    fn_line(out, p); // ФКЧ-4 row 16
    out.push(PrintItem::center_bold(if p.test_mode {
        lbl::TITLE_TEST
    } else {
        lbl::TITLE_CASH_ADVANCE // ФКЧ-4 row 17
    }));
    product_line(out, p);
}

// ── reports (постанова № 199 п. 15, 17, 18) ─────────────────────────────────

/// One direction's totals: receipt count (under the direction's own label), payments by class
/// with their forms, turnover and tax per group, the turnover not subject to VAT, totals,
/// rounding.
fn report_section(out: &mut Vec<PrintItem>, s: &ReportSection, count_label: &str) {
    if let Some(n) = s.receipt_count {
        out.push(PrintItem::split(count_label, n.to_string()));
    }
    for class in [PayClass::Cash, PayClass::Cashless, PayClass::Other] {
        let forms: Vec<_> = s.payments.iter().filter(|p| p.class == class).collect();
        if forms.is_empty() {
            continue;
        }
        let sum: i64 = forms.iter().map(|p| p.sum_kop).sum();
        out.push(PrintItem::split(class_label(class), money(sum)));
        for f in forms {
            out.push(PrintItem::split(form_line(&f.form_name), money(f.sum_kop)));
        }
    }
    out.push(PrintItem::Separator);
    for t in &s.taxes {
        out.push(PrintItem::split(turnover_label(t), money(t.turnover_kop)));
    }
    out.push(PrintItem::split(lbl::TURNOVER, money(s.total_kop)));
    for t in &s.taxes {
        out.push(PrintItem::split(tax_label(t), money(t.tax_kop)));
    }
    // A requisite of the report whatever its value: 0.00 prints too.
    out.push(PrintItem::split(
        lbl::NOT_SUBJECT_TO_VAT,
        money(s.not_subject_to_vat_kop),
    ));
    out.push(PrintItem::split(lbl::TAX_TOTAL, money(s.tax_total_kop)));
    out.push(PrintItem::split(lbl::GRAND_TOTAL, money(s.total_kop)));
    if let Some(v) = s.rounding_down_kop {
        out.push(PrintItem::split(lbl::ROUND_DOWN, money(v)));
    }
    if let Some(v) = s.rounding_up_kop {
        out.push(PrintItem::split(lbl::ROUND_UP, money(v)));
    }
}

fn returns_block(out: &mut Vec<PrintItem>, returns: Option<&ReportSection>) {
    if let Some(r) = returns {
        out.push(PrintItem::center(lbl::RETURNS));
        report_section(out, r, lbl::RETURN_RECEIPT_COUNT);
        out.push(PrintItem::Separator);
    }
}

fn advances_block(out: &mut Vec<PrintItem>, advances: Option<&AdvanceTotals>) {
    if let Some(a) = advances {
        out.push(PrintItem::split(lbl::ADVANCES_SUM, money(a.sum_kop)));
        out.push(PrintItem::split(lbl::ADVANCES_COUNT, a.count.to_string()));
        out.push(PrintItem::Separator);
    }
}

/// The common body of Z and X.
fn shift_body(out: &mut Vec<PrintItem>, r: &ShiftReport) {
    report_section(out, &r.sales, lbl::SALE_RECEIPT_COUNT);
    out.push(PrintItem::Separator);
    returns_block(out, r.returns.as_ref());
    out.push(PrintItem::split(lbl::SERVICE_IN, money(r.service_in_kop)));
    out.push(PrintItem::split(lbl::SERVICE_OUT, money(r.service_out_kop)));
    if let Some(safe) = r.cash_in_safe_kop {
        out.push(PrintItem::split(lbl::CASH_IN_SAFE, money(safe)));
    }
    out.push(PrintItem::Separator);
    advances_block(out, r.advances.as_ref());
}

fn z_report(
    out: &mut Vec<PrintItem>,
    p: &RegisterProfile,
    stamp: &Stamp,
    z_number: u64,
    r: &ShiftReport,
) {
    out.push(PrintItem::center_bold(format!(
        "{}{z_number}",
        lbl::Z_TITLE
    )));
    shift_body(out, r);
    number_line(out, stamp, false); // п. 17: number, date and time of the report
    date_line(out, &stamp.issued_at);
    mode_line(out, stamp);
    fn_line(out, p); // п. 18: `ФН`
    out.push(PrintItem::center_bold(lbl::Z_VALID)); // п. 17: validity
    if p.test_mode {
        out.push(PrintItem::center_bold(lbl::TITLE_TEST));
    } else {
        out.push(PrintItem::center_bold(lbl::TITLE_SALE));
        out.push(PrintItem::center(lbl::Z_ZEROED_1)); // п. 17: registers zeroed
        out.push(PrintItem::center(lbl::Z_ZEROED_2));
    }
    product_line(out, p);
}

fn x_report(
    out: &mut Vec<PrintItem>,
    p: &RegisterProfile,
    at: &LocalDateTime,
    x_number: Option<u64>,
    shift_number: Option<u64>,
    r: &ShiftReport,
) {
    out.push(PrintItem::center_bold(match x_number {
        Some(n) => format!("{} #{n}", lbl::X_TITLE),
        None => lbl::X_TITLE.to_string(),
    }));
    shift_body(out, r);
    date_line(out, at); // п. 15: date and time
    fn_line(out, p);
    if let Some(n) = shift_number {
        out.push(PrintItem::center(format!("{} {n}", lbl::SHIFT_NO)));
    }
    product_line(out, p);
}

fn period_report(
    out: &mut Vec<PrintItem>,
    p: &RegisterProfile,
    at: &LocalDateTime,
    r: &PeriodReport,
) {
    out.push(PrintItem::center_bold(lbl::PERIOD_TITLE));
    if !r.period_label.trim().is_empty() {
        out.push(PrintItem::center(r.period_label.trim()));
    }
    out.push(PrintItem::split(
        format!("{} {}", lbl::PERIOD_FROM, r.first.z_number),
        paper_date(&r.first.date),
    ));
    out.push(PrintItem::split(
        format!("{} {}", lbl::PERIOD_TO, r.last.z_number),
        paper_date(&r.last.date),
    ));
    out.push(PrintItem::split(lbl::PERIOD_Z_COUNT, r.z_count.to_string()));
    out.push(PrintItem::Separator);
    report_section(out, &r.sales, lbl::SALE_RECEIPT_COUNT);
    out.push(PrintItem::Separator);
    if r.returns.is_none() {
        // The total of the returns is a requisite of THIS report whatever its value (Z and X
        // carry it only when there were returns).
        out.push(PrintItem::center(lbl::RETURNS));
        out.push(PrintItem::split(lbl::GRAND_TOTAL, money(0)));
        out.push(PrintItem::Separator);
    }
    returns_block(out, r.returns.as_ref());
    advances_block(out, r.advances.as_ref());
    date_line(out, at);
    fn_line(out, p);
    out.push(PrintItem::center_bold(lbl::TITLE_SERVICE_PERIOD));
    product_line(out, p);
}

// ── other service documents (the incumbent's layout) ────────────────────────

fn service_doc(out: &mut Vec<PrintItem>, p: &RegisterProfile, stamp: &Stamp, title: &str) {
    out.push(PrintItem::Separator);
    out.push(PrintItem::center_bold(title));
    number_line(out, stamp, false);
    date_line(out, &stamp.issued_at);
    mode_line(out, stamp);
    fn_line(out, p);
    out.push(PrintItem::center_bold(lbl::TITLE_SERVICE));
    product_line(out, p);
}
