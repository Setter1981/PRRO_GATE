//! Every printed label, in one table (spec risk R12: a new legal form is one edit here).
//!
//! Row numbers are those of the Положення про форму та зміст розрахункових документів
//! (наказ Мінфіну № 13): ФКЧ-1 = фіскальний чек, ФКЧ-2 = видатковий чек, ФКЧ-4 = чек видачі
//! коштів. Report labels follow постанова КМУ № 199 where it names a requisite, otherwise the
//! incumbent's wording. Proper Ukrainian `І` throughout (the incumbent spells many labels with a
//! Latin `I`).

// ── header (ФКЧ-1 rows 1–5; reports: постанова № 199 п. 18) ──────────────────
/// ФКЧ-1 row 4: before the VAT number (a VAT payer's header).
pub const VAT_NUMBER: &str = "ПН";
/// ФКЧ-1 row 5: before the tax number (the header of a business that is not a VAT payer).
pub const TAX_NUMBER: &str = "ІД";

/// A reprint mark under the header (spec 5.7, decision D4). Not a legal requisite.
pub const COPY: &str = "КОПІЯ";
/// The cashier's line (decision D5). Not a legal requisite and the spec gives no wording.
pub const CASHIER: &str = "КАСИР";

// ── item lines (ФКЧ-1 rows 6–11, repeated per item) ─────────────────────────
/// Row 6: `<qty> x` … `<price>`.
pub const QTY_TIMES: &str = "x";
/// Row 9: before an excise stamp's value — «акцизна марка» (operator, 2026-12-12; the
/// incumbent prints the bare value). UKTZED (row 7) and the article code stay unlabelled.
pub const EXCISE_STAMP: &str = "А.М.";
/// Row 8: before an item's barcode — «штриховий код» (operator, 2026-12-13).
pub const BARCODE: &str = "ШК";
/// A line's discount.
pub const DISCOUNT: &str = "ЗНИЖКА";
/// A line's surcharge.
pub const SURCHARGE: &str = "НАЦІНКА";

// ── card slip (ФКЧ-1 rows 12–17; ФКЧ-4 rows 6–12) ───────────────────────────
/// Row 13.
pub const SLIP_TERMINAL: &str = "ТЕРМІНАЛ: ";
/// Row 14.
pub const SLIP_FEE: &str = "КОМІСІЯ: ";
/// Row 16.
pub const SLIP_CARD: &str = "ЕПЗ: ";
/// Row 17.
pub const SLIP_PAYMENT_SYSTEM: &str = "ПЛАТІЖНА СИСТЕМА:";
/// Row 17.
pub const SLIP_AUTH_CODE: &str = "КОД АВТОРИЗАЦІЇ:";
/// Row 17.
pub const SLIP_RRN: &str = "КОД ТРАНЗ.:";

// ── payments (ФКЧ-1 rows 18–19) ─────────────────────────────────────────────
pub const PAY_CASH: &str = "ГОТІВКА";
pub const PAY_CASHLESS: &str = "БЕЗГОТІВКОВА";
pub const PAY_OTHER: &str = "ІНШЕ";
/// Row 18: the currency after a payment's sum.
pub const CURRENCY: &str = "грн";
/// ФКЧ-4 row 8: the currency after the paid-out sum (upper case, as the incumbent).
pub const CURRENCY_UPPER: &str = "ГРН";

// ── totals (ФКЧ-1 rows 20–25) ───────────────────────────────────────────────
/// Row 20: before the sale's total (before rounding). ФКЧ-2 row 19: before the sum handed out
/// (after rounding).
pub const TOTAL: &str = "СУМА";
/// A rounded return: its goods' total before rounding, above row 19 — not a requisite of the
/// form, an interim calculation of the total (section I point 5).
pub const INTERIM_TOTAL: &str = "ПРОМІЖНА СУМА";
/// Row 21: before a VAT row.
pub const VAT: &str = "ПДВ";
/// Rows 21–22: tax code 8.
pub const RATE_NOT_SUBJECT: &str = "НЕОПОД.";
/// Rows 21–22: tax code 9.
pub const RATE_WITHOUT_VAT: &str = "БЕЗ ПДВ";
/// Rows 21–22: tax code 10.
pub const RATE_NOT_TAXABLE: &str = "НЕ ОПОДАТКОВУЄТЬСЯ";
/// Row 23; on a return above its row 19.
pub const ROUNDING: &str = "ЗАОКРУГЛЕННЯ";
/// Row 24 (row 23 when rounded).
pub const TO_PAY: &str = "ДО СПЛАТИ";
/// Row 25.
pub const CHANGE: &str = "РЕШТА";

// ── document stamp (ФКЧ-1 rows 26–35) ───────────────────────────────────────
/// Row 26 (ФКЧ-2 row 22): before the receipt's fiscal number.
pub const CHECK_NO: &str = "ЧЕК №";
/// Row 31 (ФКЧ-2 row 27): the mode a software register worked in.
pub const ONLINE: &str = "онлайн";
pub const OFFLINE: &str = "офлайн";
/// Row 34 (ФКЧ-2 row 30).
pub const REGISTER_FN: &str = "ФН ПРРО";
/// Row 35.
pub const TITLE_SALE: &str = "ФІСКАЛЬНИЙ ЧЕК";
/// ФКЧ-2 row 31.
pub const TITLE_RETURN: &str = "ВИДАТКОВИЙ ЧЕК";
/// ФКЧ-4 row 17.
pub const TITLE_CASH_ADVANCE: &str = "ЧЕК ВИДАЧІ КОШТІВ";
/// The incumbent's own mark for the test server / training register (no legal rule).
pub const TITLE_TEST: &str = "ТЕСТОВИЙ ЧЕК";
/// The incumbent's mark under service documents.
pub const TITLE_SERVICE: &str = "С Л У Ж Б О В И Й   Ч Е К";
/// The incumbent's mark under the period report.
pub const TITLE_SERVICE_PERIOD: &str = "СЛУЖБОВИЙ ЧЕК";

// ── service cash (Порядок ПРРО розділ IV п. 9; layout is the incumbent's) ───
pub const SERVICE_IN: &str = "СЛУЖБОВЕ ВНЕСЕННЯ";
pub const SERVICE_OUT: &str = "СЛУЖБОВА ВИДАЧА";

// ── cash advance (ФКЧ-4) ────────────────────────────────────────────────────
/// ФКЧ-4 row 8.
pub const CASH_ADVANCE_OPERATION: &str = "ОПЕРАЦІЯ З ВИДАЧІ ГОТІВКОВИХ КОШТІВ ДЕРЖАТЕЛЯМ ЕПЗ";

// ── service documents (incumbent wording) ───────────────────────────────────
pub const SHIFT_OPEN: &str = "ВІДКРИТТЯ ЗМІНИ ПРРО";
pub const OFFLINE_BEGIN: &str = "ПОЧАТОК ПЕРЕВЕДЕННЯ ПРРО В РЕЖИМ ОФЛАЙН";
pub const OFFLINE_END: &str = "ЗАВЕРШЕННЯ РЕЖИМУ ОФЛАЙН";

// ── reports (постанова № 199 п. 15, 17, 18; wording of the incumbent) ───────
pub const Z_TITLE: &str = "Z ЗВІТ #";
pub const X_TITLE: &str = "X ЗВІТ";
/// The number of sale receipts, in the sales section.
pub const SALE_RECEIPT_COUNT: &str = "ЧЕКІВ ПРОДАЖУ";
/// The number of return receipts, inside `ПОВЕРНЕНІ`.
pub const RETURN_RECEIPT_COUNT: &str = "ЧЕКІВ ПОВЕРНЕННЯ";
pub const TURNOVER: &str = "ОБІГ";
/// The turnover that is not subject to VAT — always printed, 0.00 too.
pub const NOT_SUBJECT_TO_VAT: &str = "НЕ ОБКЛАДАЄТЬСЯ ПДВ";
pub const TAX_TOTAL: &str = "ПОДАТОК";
pub const GRAND_TOTAL: &str = "ЗАГ. СУМА";
pub const ROUND_DOWN: &str = "ЗАОК. В МЕНШИЙ БІК";
pub const ROUND_UP: &str = "ЗАОК. В БІЛЬШИЙ БІК";
pub const RETURNS: &str = "ПОВЕРНЕНІ";
pub const CASH_IN_SAFE: &str = "ГОТІВКА У СЕЙФІ";
/// The incumbent's wording with its double space removed (operator, 2026-12-12).
pub const ADVANCES_SUM: &str = "СУМА ПО ВИДАЧІ КОШТІВ ЕПЗ";
/// The incumbent's wording corrected: `ОПЕРАЦІЙ` (genitive plural), single spaces
/// (operator, 2026-12-12).
pub const ADVANCES_COUNT: &str = "КІЛЬКІСТЬ ОПЕРАЦІЙ З ВИДАЧІ КОШТІВ ЕПЗ";
/// Z: постанова № 199 п. 17 — the report's validity and the zeroing of the day registers.
pub const Z_VALID: &str = "ФІСКАЛЬНИЙ ЗВІТ ДІЙСНИЙ";
pub const Z_ZEROED_1: &str = "РЕГІСТРИ ДЕННИХ";
pub const Z_ZEROED_2: &str = "ПІДСУМКІВ ОБНУЛЕНІ";
/// X: the shift line.
pub const SHIFT_NO: &str = "ЗМІНА №";
pub const PERIOD_TITLE: &str = "ПЕРІОДИЧНИЙ ЗВІТ";
pub const PERIOD_FROM: &str = "З №";
pub const PERIOD_TO: &str = "ДО №";
pub const PERIOD_Z_COUNT: &str = "ВСЬОГО Z ЗВІТІВ";
