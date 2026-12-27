//! RS-2 piece-2a — wire→signer payload conversion.
//!
//! Closes the `dto.rs` "Known scope gap": [`to_canonical_fiscal_command`]
//! populates `payload_json` with the **wire** `ReceiptPayload` shape, but
//! `services/write_path/stage_sign::parse_payload` (`deny_unknown_fields`)
//! expects a DIFFERENT internal shape (`CheckJson`/`ShiftOpenJson`/
//! `ZReportJson`).  This module produces the signer-ready shape and
//! recomputes `payload_sha256_canonical` over the CONVERTED payload
//! (RS-2 §0.4 H5 — `stage_acquire`/`stage_sign`/drift-checks all consume
//! the converted JSON, so the persisted hash must be over it).
//!
//! Field mapping is operator-locked (2026-06-05, see plan §0.4 / the
//! `project-rs2-convert-mapping` note):
//!   - `code` ← `article_code`: a number's decimal text, a text as it is
//!     ([`article_code_text`]); `None` → typed error (no line-index
//!     fallback — that substitutes the product code).
//!   - `sum_kop` = `price_kopecks * quantity_milli / 1000` via **checked**
//!     arithmetic; a non-/1000-divisible product is a typed error (NO
//!     silent floor — rounding policy is deferred).
//!   - `quantity_thousandths` ← `quantity_milli` (1:1).
//!   - `tax_group_1` ← raw wire `u8` (faithful pass-through; `stage_sign`
//!     does the driver→canonical TX translation; `0` = звільнено valid).
//!   - `tax_group_2` (secondary `TX1=`) ← 3-way FAIL-CLOSED matrix:
//!     dual-tax active → emit raw; no dual + `0` → omit; no dual +
//!     non-zero → typed `SecondaryTaxRequiresDualTaxMode` (NOT a silent
//!     drop). Do NOT revert to an unconditional pass-through.
//!   - payments: kind → `pay_index` (D1 frozen slots Cash=1, Cashless1=2,
//!     …; `FORM` + `form_index` names any form of the register's open
//!     list); `type_code` = the form's CLASS (cash "0", non-cash "1");
//!     `name` from the per-FN `payment_methods` row; missing / inactive /
//!     a named kind's `iscash` mismatch → typed error (no fallback).
//!   - `discount` → at most one `adjustment` (zero/absent omitted).
//!   - `ShiftOpenJson.opening_sum_kop` = 0 (no wire source).
//!
//! `ShiftClose` / `ZReport` (piece-2b) derive their summary from the
//! ledger: [`aggregate_zreport`] over the current shift's issued
//! (`ACK` / `OFFLINE_LOCAL_ACK`) `SELL` / `RETURN` receipts read from
//! `main_pool` (`fiscal_documents` + `node_state.current_shift_id`),
//! grouped by `(type_code, name)` — SELL→`sum_in_kop`, RETURN→`sum_out_kop`.
//!
//! [`to_canonical_fiscal_command`]: super::dto::to_canonical_fiscal_command

use super::dto::{
    canonical_json_bytes, ArticleCode, CanonicalCommand, CanonicalPayment, CommandType, Discount,
    DiscountDirection, FiscalLine, PaymentKind,
};
use crate::db::models::enums::DocType;
use crate::db::models::ids::{DriverId, ShiftId};
use crate::db::repositories::{
    excise_sale_settings, fiscal_documents, ingress_inbox, node_state, payment_methods,
    signing_config_snapshots, tax_groups,
};
use crate::db::types::DbShiftId;
use crate::runtime::tax_snapshot::driver_mapping_of;
use crate::services::write_path::tax_summary::{
    register_tax_group, DriverNumberMapping, Levy, ResolvedTaxGroup, TaxResolutionSnapshot,
};
use crate::xml::cp1251::{document_text, TextFault, TextKind};
use crate::xml::{calc_tax, CalcTaxError};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use thiserror::Error;

/// The signer-ready payload + its canonical hash (over the CONVERTED
/// shape, §0.4 H5).  Replaces the wire-shape `payload_json` /
/// `payload_sha256_canonical` that `to_canonical_fiscal_command`
/// produced, before the inbox insert.
///
/// **Idempotency note (review MEDIUM-2, DECIDED — convert→insert is wired
/// at piece-5a `handler.rs`):** the hash is over the CONVERTED payload, and
/// `CheckPaymentJson.name` is sourced from the editable `payment_methods`
/// row, so the inbox replay/conflict key depends on that name.  An operator
/// renaming a payment slot between a POS submit and its retry flips a
/// legitimate retry from `Replay` to `Conflict`.  Accepted decision: keep
/// the honest converted-payload hash (the drift checks in
/// `stage_acquire`/`boot_phase` require the hash to be over what was
/// persisted), label such a conflict `config_drift: true`, and audit it —
/// the client re-submits under a fresh idempotency_key.  Freezing the slot
/// *name* under the D1 admin-guard was NOT chosen (the D1 guard freezes slot
/// KIND, not name — name churn is benign for the pilot).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConvertedPayload {
    pub payload_json: String,
    pub payload_sha256_canonical: [u8; 32],
}

/// The sum a rounding refusal is about: the goods, what the receipt's other payments take of
/// them (named only when there are any), the rounding, and what that leaves to pay in cash.
fn rounded_cash_text(goods: &i64, other: &i64, rounding: &i64, cash: &i64) -> String {
    if *other == 0 {
        format!("товари {goods} коп., заокруглення {rounding} коп.: до сплати {cash} коп.")
    } else {
        format!(
            "товари {goods} коп., інші оплати {other} коп., заокруглення {rounding} коп.: \
             до сплати готівкою {cash} коп."
        )
    }
}

#[derive(Debug, Error)]
pub enum ConvertError {
    /// `article_code` absent — the signer's `code` is required and we do
    /// NOT fabricate one (operator decision: no line-index fallback).
    #[error("item {item_name:?}: missing article_code (signer 'code' is required; no fallback)")]
    MissingItemCode { item_name: String },

    /// A text `article_code` that cannot stand in `<P C="…">` ([`article_code_text`]).
    /// Fail-closed pre-inbox (row-less, HTTP 422).
    #[error("товар {item_name:?}: код товару — {reason}")]
    ArticleCodeInvalid { item_name: String, reason: String },

    /// A text of the request, or the name of the register's payment form it names, that may not go
    /// into a document ([`document_text`]; operator decision 2026-12-16: a character outside
    /// windows-1251 is refused in plain words, not an internal error). Fail-closed pre-inbox:
    /// nothing is minted.
    #[error("{field} — {fault}")]
    DocumentTextInvalid { field: String, fault: TextFault },

    /// A SELL/RETURN with no goods — a fiscal receipt must have ≥1 item.
    #[error("SELL/RETURN with empty goods — a fiscal receipt must carry at least one item")]
    EmptyGoods,

    /// A line with `quantity_milli == 0` — fiscally meaningless; fail
    /// closed rather than sign a zero-quantity line.
    #[error("item {item_name:?}: quantity_milli is 0 (zero-quantity line is not fiscalizable)")]
    ZeroQuantityLine { item_name: String },

    /// The wire carries non-empty `raw_frames` on a Signable command.
    /// `raw_frames` is the M5 carrier for check-level discounts / header
    /// & footer text / service-movement amounts that the structured DTO
    /// does not capture (spec `2026-05-26-w4-z1-dps-xml-wire-shape.md`).
    /// Until that mapping lands we FAIL CLOSED rather than silently sign
    /// away the frames (which would also collapse frame-distinct wire
    /// payloads to one hash).
    #[error(
        "Signable command carries {count} raw_frame(s); the raw_frames→signer mapping is not yet \
         implemented (M5) — fail-closed, not silently dropped"
    )]
    RawFramesNotSupported { count: usize },

    /// The wire carries a non-zero secondary tax group on an item but
    /// `dual_tax_mode` is absent — fail-closed rather than silently drop
    /// the secondary tax (which would sign a single-tax payload).
    #[error(
        "item {item_name:?}: secondary tax_group_2 {tax_group_2} present without dual_tax_mode — \
         secondary tax requires dual-tax mode (fail-closed, not dropped)"
    )]
    SecondaryTaxRequiresDualTaxMode { item_name: String, tax_group_2: u8 },

    /// A `u64` wire amount overflows the signer's `i64` field.
    #[error("value {value} overflows i64 (context: {context})")]
    ValueOverflow { value: u64, context: &'static str },

    /// The payment's `form_index` does not fit its `type`: missing or zero on a `FORM`
    /// payment, or contradicting one of the four named types.
    #[error("payment form: {reason}")]
    PaymentFormIndexInvalid { reason: &'static str },

    /// A line is taxed by a group this gateway refuses to fiscalize: `ДБ`
    /// (excise 7.5% with no VAT).  Operator ruling 2026-12-07 ("ДБ пока
    /// запрещаем"); the reference register software refuses the same group by
    /// its letter.  Fail-closed pre-inbox: nothing is minted.
    #[error(
        "item {item_name:?}: tax group {tax_group} is {letter:?} on this register — receipts \
         in group {letter:?} are not accepted"
    )]
    TaxGroupNotAllowed {
        item_name: String,
        /// The register's group, not the cash program's number of it.
        tax_group: i64,
        letter: String,
    },

    /// The register's tax table (or the listener's mapping to it) could not be read.
    #[error("tax table read failed: {0}")]
    TaxTableRead(String),

    /// A SALE with a line in an excise tax group on a register without the "sale of excisable
    /// goods is allowed" setting (operator decision 2026-12-16; `excise_sale_settings`, no row =
    /// not allowed). Fail-closed pre-inbox: nothing is minted.
    #[error(
        "item {item_name:?}: tax group {tax_group} ({letter:?}) is an excise group and this \
         register is not allowed to sell excisable goods — the sale is not accepted"
    )]
    ExciseSaleNotAllowed {
        item_name: String,
        tax_group: i64,
        letter: String,
    },

    /// A line in an excise tax group without a УКТ ЗЕД code (`uktzed`), on a SALE or a RETURN
    /// (operator decision 2026-12-16). Fail-closed pre-inbox: nothing is minted.
    #[error(
        "item {item_name:?}: tax group {tax_group} ({letter:?}) is an excise group — the line \
         needs its УКТ ЗЕД code (uktzed)"
    )]
    ExciseUktzedRequired {
        item_name: String,
        tax_group: i64,
        letter: String,
    },

    /// An excise stamp of a line (`excise_stamps`) is not well formed — not exactly 4 Latin capital
    /// letters and 6 digits as given ([`excise_stamp_is_well_formed`]). Every register, a SALE or
    /// a RETURN, whatever the line's group (operator ruling 2026-12-16). Fail-closed pre-inbox:
    /// nothing is minted.
    #[error("item {item_name:?}: excise stamp {stamp:?} is not a stamp ({reason})")]
    ExciseStampInvalid {
        item_name: String,
        stamp: String,
        reason: &'static str,
    },

    /// The same excise stamp twice in one receipt — in one line (a double scan) or in two lines;
    /// every register: a stamp is scanned once (operator rulings 2026-12-16). Fail-closed
    /// pre-inbox: nothing is minted.
    #[error("item {item_name:?}: excise stamp {stamp:?} is given twice")]
    ExciseStampRepeated { item_name: String, stamp: String },

    /// On a register that sells by whole bottles only (a shop selling by the piece: the quantity
    /// is bottles): a line with excise stamps whose quantity is not a whole number of units, or
    /// whose number of stamps is not that number (operator rulings 2026-12-16). Fail-closed
    /// pre-inbox: nothing is minted.
    #[error(
        "item {item_name:?}: {stamps} excise stamp(s) for a quantity of {quantity_milli} \
         thousandths — this register sells by whole bottles only: one stamp per whole unit"
    )]
    ExciseStampCountMismatch {
        item_name: String,
        quantity_milli: u64,
        stamps: usize,
    },

    /// The register's excise-sale settings could not be read for the excise check.
    #[error("excise check read failed: {0}")]
    ExciseCheckRead(String),

    /// No `payment_methods` row for the candidate `(fn, pay_index)`.
    #[error("fn {fiscal_number}: no payment method at pay_index {pay_index} (D1 frozen slots)")]
    MissingPaymentMethod {
        fiscal_number: String,
        pay_index: i64,
    },

    /// The candidate slot exists but is inactive.
    #[error("fn {fiscal_number}: payment method at pay_index {pay_index} is inactive")]
    InactivePaymentMethod {
        fiscal_number: String,
        pay_index: i64,
    },

    /// The candidate slot's `iscash` disagrees with the wire payment kind
    /// — the FN has a non-standard pay-form layout RS-2 does not support
    /// under the D1 frozen-slot pilot policy (CF2).
    #[error(
        "fn {fiscal_number}: pay_index {pay_index} iscash={slot_iscash} disagrees with wire kind \
         (cash={kind_is_cash}) — non-standard pay-form layout (D1 frozen slots)"
    )]
    PaymentSlotKindMismatch {
        fiscal_number: String,
        pay_index: i64,
        slot_iscash: bool,
        kind_is_cash: bool,
    },

    /// A CASH payment carries an `acquirer_slip`.  A bank terminal answers
    /// for a card payment only; WebCheck writes the requisites on non-cash
    /// rows only (`StringXML.cs`, `DopTegE`).  Refused rather than dropped.
    #[error(
        "fn {fiscal_number}: the cash payment at pay_index {pay_index} carries an acquirer_slip \
         — a bank terminal's requisites belong on a non-cash payment"
    )]
    AcquirerSlipOnCashPayment {
        fiscal_number: String,
        pay_index: i64,
    },

    /// The `acquirer_slip` names a payment form other than the one its
    /// payment is made with (`payment_form_index` ≠ the payment's slot).
    /// The command contradicts itself — refused rather than guessed.
    #[error(
        "fn {fiscal_number}: the payment at pay_index {pay_index} carries an acquirer_slip for \
         payment form {slip_payment_form_index}"
    )]
    AcquirerSlipFormMismatch {
        fiscal_number: String,
        pay_index: i64,
        slip_payment_form_index: u8,
    },

    /// The command carries a non-null `return_check_number` (the original
    /// receipt a RETURN references).  The compact `<C T=>` wire dialect the
    /// gateway ships does NOT carry ORDERRETNUM — neither the 4-year Python
    /// production serializer nor the WebCheck capture emit it (the verbose
    /// `check01.xsd` has it optional, but that format is not what we send;
    /// corroborated by the RT-3 red-team adjudication in
    /// `docs/reviews/redteam-2026-06-12-adjudication.md`).
    /// So there is no wire slot to honor the field; we FAIL CLOSED — same
    /// posture as `raw_frames` — rather than silently drop
    /// it (fail-open), which would leave the client falsely believing the
    /// return is linked to the original until a tax audit.  Emitting it is a
    /// FUTURE live-verified enhancement (verbose format / cashback class), NOT
    /// data loss — no deployed client depends on drop semantics, so the typed
    /// 422 is cleanly reversible into an emit path if DPS/law later requires
    /// the link.
    ///
    /// **2026-12-07 — the link has a wire slot after all, for a RETURN.**  It is not in the
    /// XML: WebCheck reads `/check/@idcancel` of a return (`StringXML.cs:374`, operation
    /// type 1 only) and passes it in the gRPC request, `client.Check(…, idCancel, …)`
    /// (`SubmitPtr.cs:55`) — the `Check.id_cancel` field of `fiscal_server.proto`.  A
    /// RETURN's `return_check_number` is therefore carried (`stage_send`); this error
    /// remains for every OTHER command type, where a reference to an original receipt has
    /// no meaning and would otherwise be dropped silently.
    #[error(
        "command carries a return_check_number but is not a RETURN — only a return \
         references an original receipt; fail-closed, not silently dropped"
    )]
    ReturnCheckNumberNotSupported,

    /// A RETURN's `return_check_number` is not something a fiscal number can be: blank,
    /// longer than 64 characters, or carrying whitespace / control characters / a character
    /// outside windows-1251.
    #[error("return_check_number is not a fiscal number: {reason}")]
    ReturnCheckNumberInvalid { reason: &'static str },

    /// **INV-21** — RETURN would drive cash-on-hand below zero.
    /// Fail-closed before inbox insert (row-less), HTTP 422, code CASH_INSUFFICIENT.
    ///
    /// `cash_on_hand_kop` = current cash-on-hand for the FN's open shift;
    /// `return_cash_kop`  = cash leg of the RETURN being attempted.
    #[error(
        "INV-21: RETURN would drive cash below zero — \
         cash_on_hand {cash_on_hand_kop} kop < return {return_cash_kop} kop (fail-closed)"
    )]
    CashInsufficient {
        cash_on_hand_kop: i64,
        return_cash_kop: i64,
    },

    /// EPZ (видача готівки за ЕПЗ) — the card payment-form index is `< 2`.
    /// EPZ is a CARD operation (WebCheck `ClassFiscal.cs:1377` — «Тип
    /// paymentid не может быть меньше 2», errCode 94); a cash form (index 1)
    /// is not a valid EPZ leg.  Fail-closed at ingress (HTTP 422).
    #[error(
        "EPZ: paymentid {payment_form_index} < 2 — EPZ requires a card payment form \
         (errCode-94 analog; cash forms are not EPZ legs)"
    )]
    EpzPaymentIdTooLow { payment_form_index: u8 },

    /// EPZ with a missing / malformed card leg — an EPZ must carry EXACTLY one
    /// card `CanonicalPayment` (with an `acquirer_slip`) whose amount is the
    /// cash-out sum.  Fail-closed (HTTP 422).
    #[error("EPZ: expected exactly one card payment leg with an acquirer_slip; got {count}")]
    EpzMalformedCardLeg { count: usize },

    /// **L5 G1** — the SELL's CASH portion (`type_code == "0"` legs) exceeds the
    /// legal cash cap (49 999.99 UAH = 4 999 999 kop; WebCheck `DopNal`/
    /// `AllowableCash` clamp, `All.cs:875-886`).  Caps the CASH leg sum, NOT the
    /// receipt total (a card-heavy receipt may exceed 50 000 legally).
    /// Fail-closed pre-inbox (row-less, HTTP 422).
    #[error(
        "L5 G1: cash legs Σ {cash_kop} kop exceed the cash cap {cap_kop} kop \
         (49 999.99 UAH) — fail-closed pre-inbox"
    )]
    CashCapExceeded { cash_kop: i64, cap_kop: i64 },

    /// A receipt-level discount that would leave nothing to pay (it must be less than
    /// what the lines are charged), a receipt-level markup with nothing to be spread
    /// over, or either on a receipt with a line whose own discount exceeds its sum.
    /// Fail-closed pre-inbox (row-less, HTTP 422).
    #[error(
        "receipt-level discount / markup of {amount_kop} kop cannot be spread over goods \
         charged {goods_kop} kop (a discount must be less than that; a markup needs it \
         above zero)"
    )]
    ReceiptAdjustmentRefused { amount_kop: i64, goods_kop: i64 },

    /// A receipt-level discount / markup on a document that is not a receipt.
    #[error("a receipt-level discount / markup is carried by a SELL or a RETURN only")]
    ReceiptAdjustmentNotSupported,

    /// **L5 G2** — a good resolves to `item_sum_kop == 0` (a zero-price line).
    /// Distinct from `ZeroQuantityLine` (quantity may be non-zero here — a
    /// zero-PRICE good).  A fiscal line must carry a positive amount.
    /// Fail-closed pre-inbox (row-less, HTTP 422).
    #[error("L5 G2: item {item_name:?} has a zero line sum (zero-price line is not fiscalizable)")]
    ZeroPriceLine { item_name: String },

    /// **L5 G3** — a declared payment leg carries `sum_kop == 0`.  A zero-value
    /// payment is malformed input (a real payment leg has a positive amount).
    /// Fail-closed pre-inbox (row-less, HTTP 422).
    #[error("L5 G3: payment leg #{pay_index} has a zero sum (zero-value payment is not valid)")]
    ZeroPaymentAmount { pay_index: usize },

    /// `cash_rounding_kopecks` beyond ±[`MAX_CASH_ROUNDING_KOP`].  Fail-closed pre-inbox
    /// (row-less, HTTP 422), as are the other `CashRounding…` refusals.
    #[error("заокруглення {rounding_kop} коп.: найбільше — 50 коп.")]
    CashRoundingTooLarge { rounding_kop: i64 },

    /// A rounded receipt with no cash payment: only cash is rounded.
    #[error("заокруглення {rounding_kop} коп. без готівкової оплати")]
    CashRoundingWithoutCash { rounding_kop: i64 },

    /// Nothing is left to pay in cash, before the rounding or after it: `cash_kop` — the goods
    /// less the receipt's other payments (`other_kop`) plus the rounding.
    #[error(
        "{} — має бути більше нуля",
        rounded_cash_text(.goods_kop, .other_kop, .rounding_kop, .cash_kop)
    )]
    CashRoundingTotalNotPositive {
        goods_kop: i64,
        other_kop: i64,
        rounding_kop: i64,
        cash_kop: i64,
    },

    /// The rounded cash (`cash_kop`, as above) is no multiple of 10 kopecks — there is no coin
    /// to pay it with.
    #[error(
        "{} — не кратно 10 коп.",
        rounded_cash_text(.goods_kop, .other_kop, .rounding_kop, .cash_kop)
    )]
    CashRoundingNotTenKopecks {
        goods_kop: i64,
        other_kop: i64,
        rounding_kop: i64,
        cash_kop: i64,
    },

    /// A cash rounding on a document that is not a receipt — refused rather than dropped, like
    /// [`Self::ReceiptAdjustmentNotSupported`].
    #[error("заокруглення {rounding_kop} коп. — лише в чеку продажу чи повернення")]
    CashRoundingNotSupported { rounding_kop: i64 },

    /// **L5 G4** — a SELL whose declared payments (when present) sum to LESS than what is
    /// owed: its goods total AFTER line discounts / surcharges (`goods_kop`) plus its cash
    /// rounding (`owed_kop`) — an underpaid receipt.  SELL-only (a RETURN is a refund;
    /// underpayment semantics do not apply).  Fires only when ≥1 payment leg is
    /// present — a SELL with NO payment legs is the pre-existing "cash implied"
    /// shape convert already tolerates.  Fail-closed pre-inbox (row-less,
    /// HTTP 422); `stage_sign`'s later total cross-check is defense-in-depth.
    #[error(
        "L5 G4: SELL paid {paid_kop} kop < owed {owed_kop} kop (goods {goods_kop} kop) \
         (underpayment) — fail-closed"
    )]
    UnderpaymentRefused {
        goods_kop: i64,
        owed_kop: i64,
        paid_kop: i64,
    },

    /// A SELL whose declared payments exceed what is owed by more than the change can come
    /// out of: change is given in cash only, from ONE cash-class leg (the largest). No cash
    /// leg, or an excess above that leg, is refused (the reference program's err 64, «Сума
    /// здачі більша, ніж сума готівкової оплати в чеку»). Fail-closed pre-inbox (row-less,
    /// HTTP 422).
    #[error(
        "SELL paid {paid_kop} kop, owed {owed_kop} kop (goods {goods_kop} kop): change \
         {excess_kop} kop exceeds the cash leg it would be given from ({cash_kop} kop) — \
         fail-closed"
    )]
    ChangeExceedsCash {
        goods_kop: i64,
        owed_kop: i64,
        paid_kop: i64,
        excess_kop: i64,
        cash_kop: i64,
    },

    /// A RETURN whose declared payments (when present) differ from its goods after line
    /// discounts / surcharges (`goods_kop`) plus its cash rounding (`owed_kop`): a refund gives
    /// no change and pays back exactly what is owed. Fail-closed pre-inbox (row-less, HTTP 422).
    #[error(
        "RETURN pays back {paid_kop} kop, owed {owed_kop} kop (goods {goods_kop} kop) — must be \
         equal, fail-closed"
    )]
    ReturnPaymentsMismatch {
        goods_kop: i64,
        owed_kop: i64,
        paid_kop: i64,
    },

    /// The receipt total the caller declares (`totals.sale_kopecks` on a SELL,
    /// `totals.return_kopecks` on a RETURN) is not exactly what its goods are charged after
    /// their discounts: the signed `<E SM>`, the answer and the paper would state another
    /// total than the lines and the Z's turnover.  Zero tolerance.  Fail-closed pre-inbox
    /// (row-less, HTTP 422).
    #[error("declared total {declared_kop} kop ≠ goods charged {goods_kop} kop — fail-closed")]
    DeclaredTotalMismatch { declared_kop: u64, goods_kop: i64 },

    /// `ZReport` / `ShiftClose` with no open shift — a Z closes the open
    /// shift; closing when none is open is a state-machine breach.
    #[error(
        "fn {fiscal_number}: ZReport/ShiftClose with no open shift \
         (no node_state row, or current_shift_id is None)"
    )]
    NoOpenShiftForZReport { fiscal_number: String },

    /// A stored issued-receipt payment carries a negative `sum_kop`.
    /// Impossible on the normal pipeline (piece-2a maps from a `u64`
    /// `amount_kopecks`), so this signals ledger corruption — halt the Z
    /// rather than emit a negative-turnover fiscal report.
    #[error(
        "negative stored payment sum {sum_kop} (type_code {type_code}, name {name:?}) \
         — ledger corruption"
    )]
    NegativeStoredPaymentSum {
        type_code: String,
        name: String,
        sum_kop: i64,
    },

    /// A stored issued-receipt payment carries a change (`rm`) below zero or above what was
    /// handed over (`sum_kop`).  Impossible on the normal pipeline (the converter gives at
    /// most the leg's sum), so this signals ledger corruption — halt the Z like
    /// [`Self::NegativeStoredPaymentSum`].
    #[error(
        "stored change {rm} on a payment of {sum_kop} (type_code {type_code}, name {name:?}) \
         — ledger corruption"
    )]
    CorruptStoredChange {
        type_code: String,
        name: String,
        sum_kop: i64,
        rm: i64,
    },

    /// A stored issued-receipt payment carries a rounding (`smp` / `smm`) below zero, or both.
    /// The converter stores one of the two, positive — anything else is ledger corruption: halt
    /// the Z like [`Self::NegativeStoredPaymentSum`].
    #[error(
        "stored cash rounding up {smp}, down {smm} (type_code {type_code}, name {name:?}) \
         — ledger corruption"
    )]
    CorruptStoredRounding {
        type_code: String,
        name: String,
        smp: i64,
        smm: i64,
    },

    /// A Z-report per-payment-form turnover sum overflows i64.
    #[error("ZReport turnover sum overflow (type_code {type_code}, name {name:?})")]
    ZReportSumOverflow { type_code: String, name: String },

    /// A shift-receipt ledger row had an unexpected doc_type — the query
    /// filters to SELL/RETURN, so this is defensive (should not occur).
    #[error("unexpected shift-receipt doc_type {0:?} (expected SELL/RETURN)")]
    UnexpectedShiftReceiptDocType(DocType),

    /// A read-side DB error (node_state / ledger) while building a Z.
    #[error("ZReport ledger read failed: {0}")]
    LedgerRead(sqlx::Error),

    /// A non-signable command reached the converter (the ingress
    /// command policy should reject these earlier; defensive).
    #[error("command_type {0:?} is not signable and must not reach convert")]
    NotSignable(CommandType),

    #[error("payment_methods lookup failed: {0}")]
    PaymentLookup(#[from] payment_methods::PaymentMethodsRepoError),

    #[error("canonical JSON serialisation failed: {0}")]
    Serialise(#[from] serde_json::Error),

    /// A Z-report per-tax-group turnover sum overflows i64 (W4-Z2 TXS).
    #[error("ZReport TXS turnover overflow (tax group {tx})")]
    ZReportTaxSumOverflow { tx: i64 },

    /// The SAME canonical tax group resolved to CONFLICTING rates across the
    /// shift's receipts (a mid-shift tax-config change) — the Z would mix rate
    /// regimes.  Fail-closed → manual reconciliation (never auto-emit an
    /// ambiguous Z).  Rare per operator empirics (config changes between shifts).
    #[error(
        "ZReport TXS: canonical tax group {tx} resolved to conflicting rates across shift receipts \
         (mid-shift tax-config drift) — fail-closed to manual reconciliation"
    )]
    TaxSnapshotDriftInShift { tx: i64 },

    /// `calc_tax` failed while computing a Z TXS tax sum (unsupported algorithm
    /// / non-finite rate).  Fail-closed rather than sign a wrong tax total.
    #[error("ZReport TXS tax calculation failed: {0}")]
    TaxCalc(#[source] CalcTaxError),

    /// A receipt's pinned `signing_config_snapshots` row could not be loaded
    /// (missing / checksum mismatch / unsupported kind) while aggregating TXS.
    #[error("ZReport TXS: failed to load signing_config_snapshot id={id}: {detail}")]
    SnapshotLoad { id: i64, detail: String },
}

// ─── Signer-shape output structs (mirror stage_sign's private types) ──
// Field names + `skip_serializing_if` chosen so the SORTED output of
// `canonical_json_bytes` parses through `parse_payload`
// (`deny_unknown_fields`) — proven by the test-support validator.

#[derive(Serialize)]
struct ShiftOpenOut {
    opening_sum_kop: i64,
}

#[derive(Serialize)]
struct CheckOut {
    items: Vec<CheckItemOut>,
    payments: Vec<CheckPaymentOut>,
    /// A RETURN's reference to the receipt it returns (the original's fiscal
    /// number).  Not part of the signed XML: `stage_send` puts it into the DPS
    /// request as `Check.id_cancel`.  Absent when the return names no
    /// original, so such a payload — and its hash — is byte-identical to what
    /// it was before the field existed.
    #[serde(skip_serializing_if = "Option::is_none")]
    return_check_number: Option<String>,
}

#[derive(Serialize)]
struct CheckItemOut {
    code: String,
    name: String,
    price_kop: i64,
    quantity_thousandths: i64,
    sum_kop: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    barcode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    uktzed: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tax_group_1: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tax_group_2: Option<i64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    excise_stamps: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    adjustments: Vec<LineAdjustmentOut>,
}

impl CheckItemOut {
    /// What is owed for the line: its sum after its own discounts and
    /// surcharges.  Saturating — it only feeds the spread of a receipt-level adjustment.
    fn charged_kop(&self) -> i64 {
        self.adjustments
            .iter()
            .fold(self.sum_kop, |sum, adjustment| match adjustment.kind {
                "discount" => sum.saturating_sub(adjustment.sum),
                _ => sum.saturating_add(adjustment.sum),
            })
    }

    /// [`Self::charged_kop`], checked: `None` on an overflow, so what is owed (the
    /// declared-total check, G4, the change) is never a saturated number.
    fn charged_kop_checked(&self) -> Option<i64> {
        self.adjustments
            .iter()
            .try_fold(self.sum_kop, |sum, adjustment| match adjustment.kind {
                "discount" => sum.checked_sub(adjustment.sum),
                _ => sum.checked_add(adjustment.sum),
            })
    }
}

#[derive(Serialize)]
struct LineAdjustmentOut {
    kind: &'static str, // "discount" | "surcharge"
    sum: i64,
    mode: &'static str, // "value"
}

#[derive(Serialize)]
struct CheckPaymentOut {
    name: String,
    sum_kop: i64,
    type_code: String,
    // The bank terminal's requisites of a non-cash payment (`<M PA..RRN>`).
    // Absent when the payment has no slip, so such a payment serializes to
    // the same bytes — and the same payload hash — as before these existed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pa: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pb: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pc: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pd: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pe: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pf: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    psnm: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rrn: Option<String>,
    // The change given from this cash leg (`<M RM>`): `sum_kop` stays what was handed
    // over (`<M SM>`), the leg counts `sum_kop − rm` in the drawer, the Z and the X.
    // Absent when there is no change, so an exact receipt serializes to the same bytes —
    // and the same payload hash — as before this existed.
    #[serde(skip_serializing_if = "Option::is_none")]
    rm: Option<i64>,
    // The receipt's cash rounding, on the cash leg the change comes from: what that leg pays
    // of the goods' total before rounding (`<M SMB>` — all of it when it is the only payment,
    // else the total less the other payments) and what it was rounded by — down (`<M SMM>`) or up
    // (`<M SMP>`), both unsigned.  Absent on a receipt that is not rounded: same bytes, same
    // hash as before these existed.
    #[serde(skip_serializing_if = "Option::is_none")]
    smb: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    smm: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    smp: Option<i64>,
}

// ─── ZReport (piece-2b) — ledger-derived shift summary ───────────────

/// L3 — one service-io row in the Z JSON (`<IO NM SMI SMO T="0">`).
#[derive(Serialize)]
struct ZReportServiceIoOut {
    name: String,
    sum_in_kop: i64,
    sum_out_kop: i64,
}

#[derive(Serialize)]
struct ZReportOut {
    payments: Vec<ZReportPaymentOut>,
    // W4-Z2 (PR-Z1) — per-tax-group `<TXS>` turnover.  Empty → OMITTED from
    // the payload (absent-when-empty is the DPS-accepted, spec-sanctioned form
    // per `2026-05-26-w4-z1-dps-xml-wire-shape.md:329`); keeps the pre-W4-Z2
    // payments-only payload byte-identical for the payment-only aggregation
    // unit tests.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tax_summaries: Vec<ZReportTaxSumOut>,
    /// L3 — service cash-in/out `<IO>` rows.  Empty → OMITTED (absent-when-empty
    /// is the DPS-accepted form — a shift with no service ops emits no `<IO>`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    service_sums: Vec<ZReportServiceIoOut>,
    /// EPZ — `<EPZ EPC EPCS='0' EPSM>` card-advance totals.  `None` → OMITTED
    /// (a shift with no EPZ ops emits no `<EPZ>`).  STOP-S2: populated here so a
    /// live Z close reports card-advance turnover in the SAME PR as the ingress
    /// relaxation.
    #[serde(skip_serializing_if = "Option::is_none")]
    epz: Option<ZReportEpzOut>,
    sell_count: u32,
    return_count: u32,
}

/// EPZ Z-section totals (`<EPZ EPC EPCS EPSM>`).  Mirrors `xml::ZReportEpzTotals`.
#[derive(Serialize)]
struct ZReportEpzOut {
    /// `<EPZ EPC=>` — count of EPZ operations in the shift.
    epc: i64,
    /// `<EPZ EPCS=>` — hardcoded 0 (byte-parity, WebCheck `FormDate.cs:436`).
    epcs: i64,
    /// `<EPZ EPSM=>` — total EPZ sum (kopecks).
    epsm: i64,
}

#[derive(Serialize)]
struct ZReportPaymentOut {
    name: String,
    sum_in_kop: i64,
    sum_out_kop: i64,
    type_code: String,
    /// The form's cash rounding (`<M SMIM SMIP SMOM SMOP>`): sales rounded down / up, returns
    /// rounded down / up.  Each is OMITTED when zero, so a shift without rounding gives the same
    /// bytes as before these existed.
    #[serde(skip_serializing_if = "is_zero")]
    smim: i64,
    #[serde(skip_serializing_if = "is_zero")]
    smip: i64,
    #[serde(skip_serializing_if = "is_zero")]
    smom: i64,
    #[serde(skip_serializing_if = "is_zero")]
    smop: i64,
}

/// `skip_serializing_if` of the rounding totals.
fn is_zero(n: &i64) -> bool {
    *n == 0
}

/// W4-Z2 (PR-Z1) — one aggregated `<TXS>` tax-group row in the signer JSON.
/// Mirrors `xml::ZReportTaxSummary` MINUS `ts_prefix` (the Z's date is a
/// document property, stamped at `stage_sign::build_canonical_doc` from the
/// header — not carried in the aggregated body).  `tx_short_form=true` leaves
/// the rate fields empty (Python `_build_z_report:457-458` fallback).
#[derive(Serialize)]
struct ZReportTaxSumOut {
    tx: i64,
    tx_short_form: bool,
    txpr: String,
    txal: i64,
    txty: i64,
    dtpr: String,
    smi: i64,
    smo: i64,
    txi: i64,
    txo: i64,
}

/// Minimal view of a stored (converted) `CheckJson` — ONLY the `items` the Z
/// TXS aggregation sums.  NOT `deny_unknown_fields` (ignores `payments` + the
/// rest).  `items` is REQUIRED (piece-2a always emits it): a stored receipt
/// payload that lacks it is corrupt — fail closed rather than silently emit a
/// TXS-less Z (same posture as `StoredCheckPayments`).
#[derive(Deserialize)]
struct StoredCheckItems {
    items: Vec<StoredItem>,
}

#[derive(Deserialize)]
struct StoredItem {
    /// Raw driver-side tax group (`tax_group_1` on the converted item).
    /// Absent → the line carries no tax group → no `<TXS>` contribution.
    #[serde(default)]
    tax_group_1: Option<i64>,
    sum_kop: i64,
    /// The line's own discounts / surcharges (absent on a line without any).
    #[serde(default)]
    adjustments: Vec<StoredAdjustment>,
}

/// A stored line adjustment — the two fields the tax base needs.
#[derive(Deserialize)]
struct StoredAdjustment {
    /// `"discount"` or `"surcharge"` (`convert_item`).
    kind: String,
    sum: i64,
}

impl StoredItem {
    /// The line's contribution to its tax group's turnover: its sum after
    /// its own discounts and surcharges — the same base the receipt's own
    /// `<TX>` rows were computed on (`tax_summary::taxable_sum`, bd
    /// PRRO_GATE-5xd).  `None` on overflow or an adjustment kind this build
    /// does not know (fail closed rather than guess its sign).
    fn taxable_kop(&self) -> Option<i64> {
        self.adjustments
            .iter()
            .try_fold(self.sum_kop, |sum, adjustment| {
                match adjustment.kind.as_str() {
                    "discount" => sum.checked_sub(adjustment.sum),
                    "surcharge" => sum.checked_add(adjustment.sum),
                    _ => None,
                }
            })
    }
}

/// Minimal view of a stored (converted) `CheckJson` — ONLY the payments
/// the Z aggregates.  NOT `deny_unknown_fields`: it deliberately ignores
/// `items` + every other field.  But `payments` is **REQUIRED** (no
/// `#[serde(default)]`): piece-2a always emits a `payments` key, so a
/// stored issued-receipt payload that lacks it is corrupt/wrong-shape —
/// fail closed with a typed parse error rather than silently treat it as
/// zero-turnover (which would underreport the Z).  A parse failure HALTS
/// the Z (deliberately stricter than the Python parity, which silently
/// skips a bad row).
#[derive(Deserialize)]
struct StoredCheckPayments {
    payments: Vec<StoredPayment>,
}

#[derive(Deserialize)]
struct StoredPayment {
    name: String,
    sum_kop: i64,
    type_code: String,
    /// The change given from this cash leg (absent when none): the leg counts
    /// `sum_kop − rm` — what was handed over less the change.
    #[serde(default)]
    rm: Option<i64>,
    /// The receipt's cash rounding carried by this leg — up / down (absent when none).
    #[serde(default)]
    smp: Option<i64>,
    #[serde(default)]
    smm: Option<i64>,
}

#[derive(Deserialize)]
struct StoredChange {
    #[serde(default)]
    payments: Vec<StoredChangeLeg>,
}

#[derive(Deserialize)]
struct StoredChangeLeg {
    #[serde(default)]
    rm: Option<i64>,
}

/// The change a converted receipt payload gives (Σ `rm` of its payments) — what the answer
/// to the caller states as `change_kopecks`.  `None` when there is none (every exact
/// receipt, every other document, an unreadable payload), so such an answer is
/// byte-identical to what it was before change existed.  Pure.
pub fn change_kopecks_of(payload_json: &str) -> Option<u64> {
    let stored: StoredChange = serde_json::from_str(payload_json).ok()?;
    let change: i64 = stored
        .payments
        .iter()
        .filter_map(|p| p.rm)
        .fold(0i64, |a, b| a.saturating_add(b));
    u64::try_from(change).ok().filter(|c| *c > 0)
}

/// The cash rounding a stored receipt carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CashRounding {
    /// Plus — up, minus — down; never 0.
    pub rounding_kop: i64,
    /// What was rounded: the part of the receipt the rounded cash payment pays, before rounding
    /// (`<M SMB>`) — the goods' total when it is the only payment.
    pub before_kop: i64,
    /// What the whole receipt is settled for: the goods' total plus the rounding, non-cash
    /// payments included.
    pub to_pay_kop: i64,
}

#[derive(Deserialize)]
struct StoredRounding {
    #[serde(default)]
    payments: Vec<StoredRoundingLeg>,
}

#[derive(Deserialize)]
struct StoredRoundingLeg {
    #[serde(default)]
    sum_kop: i64,
    #[serde(default)]
    rm: Option<i64>,
    #[serde(default)]
    smb: Option<i64>,
    #[serde(default)]
    smm: Option<i64>,
    #[serde(default)]
    smp: Option<i64>,
}

/// The cash rounding of a converted receipt payload — what the answer to the caller and the
/// printed receipt state.  `None` when there is none (every receipt that is not rounded, every
/// other document, an unreadable payload), so such an answer is byte-identical to what it was
/// before rounding existed.  Pure: it reads the stored payload only.  What the receipt is
/// settled for is what its payments come to less the change: an accepted receipt's payments
/// always settle exactly what is owed.
pub fn cash_rounding_of(payload_json: &str) -> Option<CashRounding> {
    let stored: StoredRounding = serde_json::from_str(payload_json).ok()?;
    let (rounding_kop, before_kop) = stored.payments.iter().find_map(|leg| {
        let rounding_kop = leg.smp.unwrap_or(0).checked_sub(leg.smm.unwrap_or(0))?;
        (rounding_kop != 0).then_some((rounding_kop, leg.smb?))
    })?;
    let mut to_pay_kop = 0i64;
    for leg in &stored.payments {
        let settled = leg.sum_kop.checked_sub(leg.rm.unwrap_or(0))?;
        to_pay_kop = to_pay_kop.checked_add(settled)?;
    }
    Some(CashRounding {
        rounding_kop,
        before_kop,
        to_pay_kop,
    })
}

/// Aggregate a shift's issued `SELL`/`RETURN` receipts into the signer's
/// ZReport shape.  Parses each stored converted `CheckJson`'s payments,
/// groups by `(type_code, name)` (operator decision; `BTreeMap` →
/// deterministic payment-array order), routes a `SELL` payment's `sum_kop`
/// to `sum_in_kop` and a `RETURN`'s to `sum_out_kop` (both positive — the
/// DPS `<M SMI/SMO>` contract), counts the docs, and does NOT synthesize
/// zero-valued rows.  A receipt's cash rounding goes to the four totals of the
/// form that carries it: a SELL's down / up to `smim` / `smip`, a RETURN's to
/// `smom` / `smop` — the same receipts, by the same rule.
/// Pure (no I/O) — unit-testable without a DB.
fn aggregate_zreport(receipts: &[(DocType, String)]) -> Result<ZReportOut, ConvertError> {
    /// What one payment form turned over in the shift.
    #[derive(Default)]
    struct Form {
        sum_in_kop: i64,
        sum_out_kop: i64,
        smim: i64,
        smip: i64,
        smom: i64,
        smop: i64,
    }
    // (type_code, name) → its turnover
    let mut groups: BTreeMap<(String, String), Form> = BTreeMap::new();
    let mut sell_count: u32 = 0;
    let mut return_count: u32 = 0;

    for (doc_type, payload_json) in receipts {
        let is_sell = match doc_type {
            DocType::Sell => {
                sell_count += 1;
                true
            }
            DocType::Return => {
                return_count += 1;
                false
            }
            other => return Err(ConvertError::UnexpectedShiftReceiptDocType(*other)),
        };
        let parsed: StoredCheckPayments =
            serde_json::from_str(payload_json).map_err(ConvertError::Serialise)?;
        for p in parsed.payments {
            if p.sum_kop < 0 {
                return Err(ConvertError::NegativeStoredPaymentSum {
                    type_code: p.type_code,
                    name: p.name,
                    sum_kop: p.sum_kop,
                });
            }
            // What the form settled: what was handed over less the change given from it.
            // A change below zero or above what was handed over is ledger corruption.
            let rm = p.rm.unwrap_or(0);
            if rm < 0 || rm > p.sum_kop {
                return Err(ConvertError::CorruptStoredChange {
                    type_code: p.type_code,
                    name: p.name,
                    sum_kop: p.sum_kop,
                    rm,
                });
            }
            let (smp, smm) = (p.smp.unwrap_or(0), p.smm.unwrap_or(0));
            if smp < 0 || smm < 0 || (smp > 0 && smm > 0) {
                return Err(ConvertError::CorruptStoredRounding {
                    type_code: p.type_code,
                    name: p.name,
                    smp,
                    smm,
                });
            }
            // A cash leg whose whole sum was change settles nothing — no row for it (unless it
            // carries the receipt's rounding).
            let settled_kop = p.sum_kop - rm;
            if settled_kop == 0 && smp == 0 && smm == 0 {
                continue;
            }
            let key = (p.type_code, p.name);
            let form = groups.entry(key.clone()).or_default();
            let (sum, down, up) = if is_sell {
                (&mut form.sum_in_kop, &mut form.smim, &mut form.smip)
            } else {
                (&mut form.sum_out_kop, &mut form.smom, &mut form.smop)
            };
            for (total, amount) in [(sum, settled_kop), (down, smm), (up, smp)] {
                *total =
                    total
                        .checked_add(amount)
                        .ok_or_else(|| ConvertError::ZReportSumOverflow {
                            type_code: key.0.clone(),
                            name: key.1.clone(),
                        })?;
            }
        }
    }

    let payments = groups
        .into_iter()
        .map(|((type_code, name), form)| ZReportPaymentOut {
            name,
            sum_in_kop: form.sum_in_kop,
            sum_out_kop: form.sum_out_kop,
            type_code,
            smim: form.smim,
            smip: form.smip,
            smom: form.smom,
            smop: form.smop,
        })
        .collect();

    Ok(ZReportOut {
        payments,
        // TXS is derived separately (`derive_z_report_tax_summaries`) by the
        // shift-aggregation caller, which has the per-doc tax snapshots; the
        // pure payments aggregator leaves it empty.
        tax_summaries: Vec::new(),
        // service_sums is populated by aggregate_z_payload_for_shift after
        // this call (it reads service docs separately via aggregate_shift_service_io).
        service_sums: Vec::new(),
        // epz is populated by aggregate_z_payload_for_shift (reads EPZ docs
        // separately via aggregate_shift_epz).
        epz: None,
        sell_count,
        return_count,
    })
}

/// PR-Z1 (W4-Z2) — per-tax-group turnover (`<TXS>`) for the Z, aggregated from
/// each issued receipt's stored `items` + its pinned tax snapshot.  PURE (no
/// I/O — snapshots are pre-loaded by the caller; invariant #1).  Each item's
/// `sum_kop` accumulates into its canonical tax group's SMI (SELL) / SMO
/// (RETURN); the group's rate resolves via the receipt's OWN snapshot
/// (`resolve_driver_number` → `to_calc_map`), so TXI/TXO use the SAME rate the
/// receipt was signed with.  Full-form when the rate is known; short-form
/// fallback (SMI/SMO/TX only) for an unresolved group (Python
/// `_build_z_report:457-458`).  Mid-shift config drift (the SAME canonical tx
/// resolving to CONFLICTING rates) is fail-closed → manual reconciliation.
fn derive_z_report_tax_summaries(
    receipts: &[(DocType, String, Option<i64>)],
    snapshots: &HashMap<i64, TaxResolutionSnapshot>,
) -> Result<Vec<ZReportTaxSumOut>, ConvertError> {
    struct Accum {
        smi: i64,
        smo: i64,
        /// The group's established resolution: `Some(rate)` = a configured
        /// group (full-form), `None` = unresolved (short-form).  EVERY item
        /// mapping to this canonical tx must match it (see the mixing guard).
        rate: Option<ResolvedTaxGroup>,
        /// Whether the first item has fixed this group's resolution.
        established: bool,
    }
    let mut groups: BTreeMap<i64, Accum> = BTreeMap::new();

    for (doc_type, payload_json, snap_id) in receipts {
        let is_sell = match doc_type {
            DocType::Sell => true,
            DocType::Return => false,
            other => return Err(ConvertError::UnexpectedShiftReceiptDocType(*other)),
        };
        let parsed: StoredCheckItems =
            serde_json::from_str(payload_json).map_err(ConvertError::Serialise)?;
        let snapshot = (*snap_id).and_then(|id| snapshots.get(&id));
        let calc_map = snapshot.map(|s| s.to_calc_map());

        for item in parsed.items {
            let Some(driver_tx) = item.tax_group_1 else {
                // No tax group on the line → no <TXS> contribution (Python skip).
                continue;
            };
            // Resolve driver → canonical tx (identity when there is no snapshot
            // or no driver mapping); rate is Some only when the group is a
            // configured member of the receipt's snapshot.
            let canonical_tx = snapshot
                .and_then(|s| s.resolve_driver_number(driver_tx))
                .unwrap_or(driver_tx);
            let rate = calc_map
                .as_ref()
                .and_then(|m| m.get(&canonical_tx).cloned());

            let accum = groups.entry(canonical_tx).or_insert(Accum {
                smi: 0,
                smo: 0,
                rate: None,
                established: false,
            });
            // Every item mapping to this canonical tx MUST resolve to the SAME
            // rate — including the `None` (unresolved / short-form) vs `Some`
            // (configured) distinction.  A divergence means the shift's receipts
            // disagree on this group: a mid-shift tax-config change, OR a
            // NULL-snapshot (pre-W4-Z2a) receipt mixed with a pinned one.  Either
            // way the TXS row would be ambiguous — a rate applied to turnover it
            // was not signed under — so fail-closed to manual reconciliation,
            // never a silently-wrong Z.
            if !accum.established {
                accum.rate = rate;
                accum.established = true;
            } else if accum.rate != rate {
                return Err(ConvertError::TaxSnapshotDriftInShift { tx: canonical_tx });
            }
            let target = if is_sell {
                &mut accum.smi
            } else {
                &mut accum.smo
            };
            *target = item
                .taxable_kop()
                .and_then(|taxable| target.checked_add(taxable))
                .ok_or(ConvertError::ZReportTaxSumOverflow { tx: canonical_tx })?;
        }
    }

    let mut out = Vec::with_capacity(groups.len());
    for (tx, accum) in groups {
        match accum.rate {
            Some(g) => {
                // Full-form: TXI/TXO via calc_tax (0 when the side is empty —
                // Python `:450-451`).
                let txi = if accum.smi != 0 {
                    calc_tax(accum.smi, g.txpr, g.dtpr, g.txal)
                        .map_err(ConvertError::TaxCalc)?
                        .0
                } else {
                    0
                };
                let txo = if accum.smo != 0 {
                    calc_tax(accum.smo, g.txpr, g.dtpr, g.txal)
                        .map_err(ConvertError::TaxCalc)?
                        .0
                } else {
                    0
                };
                out.push(ZReportTaxSumOut {
                    tx,
                    tx_short_form: false,
                    txpr: format!("{:.2}", g.txpr),
                    txal: g.txal,
                    txty: g.txty,
                    dtpr: format!("{:.2}", g.dtpr),
                    smi: accum.smi,
                    smo: accum.smo,
                    txi,
                    txo,
                });
            }
            // Short-form fallback: unconfigured group → SMI/SMO/TX only.
            None => out.push(ZReportTaxSumOut {
                tx,
                tx_short_form: true,
                txpr: String::new(),
                txal: 0,
                txty: 0,
                dtpr: String::new(),
                smi: accum.smi,
                smo: accum.smo,
                txi: 0,
                txo: 0,
            }),
        }
    }
    Ok(out)
}

fn to_i64(value: u64, context: &'static str) -> Result<i64, ConvertError> {
    i64::try_from(value).map_err(|_| ConvertError::ValueOverflow { value, context })
}

/// The full price of a line: `price_kopecks × quantity_milli / 1000`, rounded
/// HALF-UP to the kopeck (checked arithmetic, never a floor).
///
/// Weighed goods make the product fractional (0.357 kg × 45.90 = 16.3863).
/// Until 2026-12-07 such a line was refused ("typed error until a rounding
/// policy is agreed"); the policy is now ordinary commercial rounding — what
/// the point of sale itself charges for the line.  A caller that charged
/// something else says so with the line's `discount` (the parallel-run mirror
/// derives it as `this sum − what 1C charged`, so the two always add up).
///
/// Deliberately NOT WebCheck's digit-by-digit cascade here (that one is used
/// for TAX amounts, `xml::calc_tax`): applied to a line's price it rounds up
/// from 0.4444445 of a kopeck, one kopeck above what 1C charged, and WebCheck
/// then reports that kopeck as a discount nobody gave.
fn item_sum_kop(line: &FiscalLine) -> Result<i64, ConvertError> {
    let overflow = ConvertError::ValueOverflow {
        value: line.price_kopecks,
        context: "price_kopecks * quantity_milli",
    };
    let Some(product) = line.price_kopecks.checked_mul(line.quantity_milli) else {
        return Err(overflow);
    };
    let Some(rounded) = product.checked_add(500) else {
        return Err(overflow);
    };
    to_i64(rounded / 1000, "sum_kop")
}

/// The longest text product code accepted, characters.  The tax service's description of
/// `<P C="…">` (`docs/dps_protocol/530962.md`) says only "String": the limit is the gateway's.
pub const MAX_ARTICLE_CODE_CHARS: usize = 64;

/// A text product code as it goes into `<P C="…">`: exactly as given — not blank, at most
/// [`MAX_ARTICLE_CODE_CHARS`] characters, every one of them in windows-1251 (the receipt's
/// encoding) and none a control character (it would break the document's XML).
fn article_code_text(item_name: &str, code: &str) -> Result<String, ConvertError> {
    let invalid = |reason: String| ConvertError::ArticleCodeInvalid {
        item_name: item_name.to_string(),
        reason,
    };
    if code.trim().is_empty() {
        return Err(invalid("порожній".to_string()));
    }
    let chars = code.chars().count();
    if chars > MAX_ARTICLE_CODE_CHARS {
        return Err(invalid(format!(
            "{chars} знаків, найбільше — {MAX_ARTICLE_CODE_CHARS}"
        )));
    }
    document_text(TextKind::Identifier, code)
        .map(Cow::into_owned)
        .map_err(|fault| invalid(fault.to_string()))
}

/// What `text` goes into the document of `cmd` as ([`document_text`]), or its refusal, naming the
/// `field`. A request recorded under this key by a gateway that took the text as given is compared
/// with it as given ([`refuse_unless_recorded`]'s rule): its repeat is that request, not a
/// conflict. An accepted text that nothing changes costs no read.
async fn written_text(
    cmd: &CanonicalCommand,
    fiscal_number: &str,
    main_pool: &SqlitePool,
    kind: TextKind,
    field: impl FnOnce() -> String,
    text: &str,
) -> Result<String, ConvertError> {
    match document_text(kind, text) {
        Ok(Cow::Borrowed(same)) => Ok(same.to_string()),
        Ok(Cow::Owned(written)) => {
            let recorded =
                ingress_inbox::find_by_key(main_pool, fiscal_number, &cmd.idempotency_key)
                    .await
                    .map_err(ConvertError::LedgerRead)?;
            // The text as a value of the recorded payload.
            let given = serde_json::Value::from(text).to_string();
            let taken_as_given = recorded.is_some_and(|row| row.payload_json.contains(&given));
            Ok(if taken_as_given {
                text.to_string()
            } else {
                written
            })
        }
        Err(fault) => {
            let refusal = ConvertError::DocumentTextInvalid {
                field: field(),
                fault,
            };
            refuse_unless_recorded(cmd, fiscal_number, main_pool, refusal).await?;
            Ok(text.to_string())
        }
    }
}

/// `cmd` with its texts as they go into its document ([`written_text`]): every line's name, barcode
/// and УКТ ЗЕД code, every bank slip's requisites; the first that may not refuses the request. The
/// product code ([`article_code_text`]), the return's reference ([`valid_return_reference`]) and the
/// excise stamps ([`excise_stamp_is_well_formed`]) have refusals of their own; the payment form's
/// name is the register's ([`payment_form_for`]).
async fn with_written_texts(
    cmd: &CanonicalCommand,
    fiscal_number: &str,
    main_pool: &SqlitePool,
) -> Result<CanonicalCommand, ConvertError> {
    use TextKind::{Free, Identifier};
    let mut out = cmd.clone();
    for line in &mut out.payload.goods {
        let field = || format!("товар {:?}: назва (name)", line.name);
        let name = written_text(cmd, fiscal_number, main_pool, Free, field, &line.name).await?;
        line.name = name;
        for (what, code) in [
            ("штрихкод (barcode)", &line.barcode),
            ("код УКТ ЗЕД (uktzed)", &line.uktzed),
        ] {
            let field = || format!("товар {:?}: {what}", line.name);
            let code = code.as_deref().unwrap_or_default();
            // An identifier goes in as given or not at all.
            written_text(cmd, fiscal_number, main_pool, Identifier, field, code).await?;
        }
    }
    let slips = (out.payload.payments.iter_mut()).filter_map(|p| p.acquirer_slip.as_mut());
    for slip in slips {
        for (name, kind, text) in [
            ("merchant_id", Identifier, &mut slip.merchant_id),
            ("terminal_id", Identifier, &mut slip.terminal_id),
            ("operation_type", Free, &mut slip.operation_type),
            ("pan", Identifier, &mut slip.pan),
            ("approval_code", Identifier, &mut slip.approval_code),
            ("payment_system", Free, &mut slip.payment_system),
            ("transaction_code", Identifier, &mut slip.transaction_code),
        ] {
            let field = || format!("реквізит термінала acquirer_slip.{name}");
            let written = written_text(cmd, fiscal_number, main_pool, kind, field, text).await?;
            *text = written;
        }
    }
    Ok(out)
}

fn convert_item(line: &FiscalLine, dual_tax_active: bool) -> Result<CheckItemOut, ConvertError> {
    let code = match &line.article_code {
        Some(ArticleCode::Number(n)) => n.to_string(),
        Some(ArticleCode::Text(text)) => article_code_text(&line.name, text)?,
        None => {
            return Err(ConvertError::MissingItemCode {
                item_name: line.name.clone(),
            })
        }
    };

    if line.quantity_milli == 0 {
        return Err(ConvertError::ZeroQuantityLine {
            item_name: line.name.clone(),
        });
    }

    let adjustments = match &line.discount {
        Some(d) if d.amount_kopecks != 0 => {
            let kind = match d.direction {
                DiscountDirection::Discount => "discount",
                DiscountDirection::Markup => "surcharge",
            };
            vec![LineAdjustmentOut {
                kind,
                sum: to_i64(d.amount_kopecks, "discount.amount_kopecks")?,
                mode: "value",
            }]
        }
        // None or zero-amount → omit (no hash-noise; operator decision).
        _ => Vec::new(),
    };

    // Secondary tax (`TX1=`) — 3-way FAIL-CLOSED matrix (spec
    // `2026-05-26-w4-z1-dps-xml-wire-shape.md` §`TX1=`: "when
    // dual_tax_mode = Some"):
    //   - dual active       → emit raw (incl. 0, valid under dual-tax);
    //   - no dual, tg2 == 0  → omit `TX1` (ordinary single-tax check);
    //   - no dual, tg2 != 0  → typed error: secondary tax data without
    //     dual-tax mode must NOT be silently dropped (that would sign a
    //     single-tax payload and lose fiscal tax data — a fail-open).
    let tax_group_2 = if dual_tax_active {
        Some(i64::from(line.tax_group_2))
    } else if line.tax_group_2 != 0 {
        return Err(ConvertError::SecondaryTaxRequiresDualTaxMode {
            item_name: line.name.clone(),
            tax_group_2: line.tax_group_2,
        });
    } else {
        None
    };

    Ok(CheckItemOut {
        code,
        name: line.name.clone(),
        price_kop: to_i64(line.price_kopecks, "price_kopecks")?,
        quantity_thousandths: to_i64(line.quantity_milli, "quantity_milli")?,
        sum_kop: item_sum_kop(line)?,
        barcode: line.barcode.clone(),
        uktzed: line.uktzed.clone(),
        // Primary tax (`TX=`) always present; raw pass-through —
        // stage_sign does the driver→canonical TX translation, and `0`
        // is a valid group (звільнено).
        tax_group_1: Some(i64::from(line.tax_group_1)),
        tax_group_2,
        excise_stamps: line.excise_stamps.clone(),
        adjustments,
    })
}

/// Spread a receipt-level discount / markup over the lines, each line taking its share as
/// its own adjustment.
///
/// **Why over the lines.** The tax of a receipt is computed per tax group from what each
/// line is charged ([`tax_summary::taxable_sum`]), and so is the Z report's turnover.  A
/// discount that stayed "on the receipt" would lower neither.  The reference register
/// software has no receipt-level discount on its wire at all: the point of sale spreads
/// it and every line carries the difference as its own `<D TR="0">` row — which is the
/// shape the spreading here produces, and the one DPS is known to accept.
///
/// **The rule.**  Each line's share is `amount × charged / Σcharged`, where `charged` is
/// the line's sum after its OWN discount / markup; the kopecks lost to rounding down go
/// one each to the lines with the largest remainders (the earlier line first on a tie),
/// so the shares add up to `amount` exactly.  A line keeps ONE adjustment: its own and
/// its share are netted (a markup of 5.00 and a share of 3.00 leave a markup of 2.00).
///
/// A discount must leave something to pay (`amount < Σcharged`); a markup needs
/// something to be spread over (`Σcharged > 0`).
///
/// [`tax_summary::taxable_sum`]: crate::services::write_path::tax_summary::taxable_sum
fn spread_receipt_adjustment(
    items: &mut [CheckItemOut],
    adjustment: &Discount,
) -> Result<(), ConvertError> {
    let amount_kop = to_i64(adjustment.amount_kopecks, "payload.discount.amount_kopecks")?;
    if amount_kop == 0 {
        // A zero amount is the same receipt as no discount at all (as on a line).
        return Ok(());
    }
    let charged: Vec<i64> = items.iter().map(CheckItemOut::charged_kop).collect();
    let goods_kop = charged.iter().fold(0i64, |a, b| a.saturating_add(*b));
    let is_discount = adjustment.direction == DiscountDirection::Discount;
    // A line whose own discount already exceeds its sum has nothing a share could be
    // taken from (or added to) in proportion.
    let every_line_is_charged = charged.iter().all(|line_kop| *line_kop >= 0);
    let can_be_spread = if is_discount {
        amount_kop < goods_kop
    } else {
        goods_kop > 0
    };
    if !(every_line_is_charged && can_be_spread) {
        return Err(ConvertError::ReceiptAdjustmentRefused {
            amount_kop,
            goods_kop,
        });
    }

    // Largest-remainder apportionment, in i128 (amount × charged cannot overflow it).
    let total = i128::from(goods_kop);
    let mut shares = Vec::with_capacity(charged.len());
    let mut remainders = Vec::with_capacity(charged.len());
    let mut spread_kop = 0i64;
    for (index, line_kop) in charged.iter().enumerate() {
        let product = i128::from(amount_kop) * i128::from(*line_kop);
        // 0 ≤ line ≤ total, so the share is within 0..=amount.
        let share = (product / total) as i64;
        spread_kop += share;
        shares.push(share);
        remainders.push((product % total, index));
    }
    remainders.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    for (_, index) in remainders
        .into_iter()
        .take((amount_kop - spread_kop) as usize)
    {
        shares[index] += 1;
    }

    for (item, share) in items.iter_mut().zip(shares) {
        if share == 0 {
            continue;
        }
        // The line's own adjustment as a signed sum (a discount is negative) …
        let own = item.charged_kop() - item.sum_kop;
        // … netted with its share of the receipt's.
        let net = if is_discount {
            own - share
        } else {
            own + share
        };
        item.adjustments = match net.cmp(&0) {
            std::cmp::Ordering::Equal => Vec::new(),
            std::cmp::Ordering::Less => vec![LineAdjustmentOut {
                kind: "discount",
                sum: -net,
                mode: "value",
            }],
            std::cmp::Ordering::Greater => vec![LineAdjustmentOut {
                kind: "surcharge",
                sum: net,
                mode: "value",
            }],
        };
    }
    Ok(())
}

/// THE rule of every guard here whose verdict depends on state that changes — the drawer, the
/// shift, the register's settings: it judges a NEW request only. `refusal` is what the guard
/// found; it stands (`Err`) unless a request is already recorded in the inbox under this key.
/// Such a request was judged when it was first converted, so the guard stands aside (`Ok`) and
/// the inbox answers: the recorded request's own answer, or a conflict when the payload differs.
/// Otherwise a point of sale that lost the answer to an issued document would be told it was
/// refused, because the drawer or a setting has changed since (frozen invariant 4).
///
/// Asked only when a guard refuses — an accepted request costs no extra read. A pool read
/// outside any write transaction. A guard on the request's own content does not go through
/// here: the same body gets the same verdict.
///
/// The lookup and [`ingress_inbox::insert`] are two steps: a row the write path releases between
/// them (its request refused with nothing minted) leaves the retry recorded as a new request
/// this guard did not judge.
async fn refuse_unless_recorded(
    cmd: &CanonicalCommand,
    fiscal_number: &str,
    main_pool: &SqlitePool,
    refusal: ConvertError,
) -> Result<(), ConvertError> {
    if ingress_inbox::is_recorded(main_pool, fiscal_number, &cmd.idempotency_key)
        .await
        .map_err(ConvertError::LedgerRead)?
    {
        return Ok(());
    }
    Err(refusal)
}

/// The largest cash rounding a receipt may carry, either way, kopecks.
pub const MAX_CASH_ROUNDING_KOP: u64 = 50;

/// The cash-class leg (`type_code` "0") the change is given from — and the one that carries the
/// receipt's rounding: the largest, the earliest on a tie.  `None`: no cash leg.
fn largest_cash_leg(payments: &[CheckPaymentOut]) -> Option<usize> {
    let mut largest: Option<usize> = None;
    for (i, p) in payments.iter().enumerate() {
        if p.type_code == "0" && largest.is_none_or(|j| p.sum_kop > payments[j].sum_kop) {
            largest = Some(i);
        }
    }
    largest
}

/// An accepted cash rounding.
struct JudgedRounding {
    /// What the whole receipt is settled for: the goods' total plus the rounding.
    owed_kop: i64,
    /// The leg that carries the rounding ([`largest_cash_leg`]).
    carrier: usize,
    /// The part of the receipt that leg pays, before rounding: the goods' total less every
    /// other payment.
    base_kop: i64,
}

/// Judge a cash rounding (`rounding_kop` ≠ 0) of a receipt whose goods are charged `goods_kop`.
/// What is rounded is the cash the receipt is settled with, never a non-cash payment: the goods
/// less every payment but the one that carries the rounding.  The refusals, in this order,
/// `CASH_ROUNDING_…`: `TOO_LARGE`, `WITHOUT_CASH`, (a sale's non-cash payments above its goods:
/// `CHANGE_EXCEEDS_CASH`), `TOTAL_NOT_POSITIVE`, `NOT_TEN_KOPECKS`.  Neither of the National
/// Bank's two rules is enforced: a rounding by neither is issued and noted
/// ([`cash_rounding_off_table`]).  Which legs
/// are cash is a setting (the forms' class), so a refusal that depends on it judges a new request
/// only ([`refuse_unless_recorded`]); a receipt with no payment at all, or with one, is refused
/// by its own content.
async fn refuse_cash_rounding(
    cmd: &CanonicalCommand,
    fiscal_number: &str,
    main_pool: &SqlitePool,
    payments: &[CheckPaymentOut],
    goods_kop: i64,
    rounding_kop: i64,
) -> Result<JudgedRounding, ConvertError> {
    if rounding_kop.unsigned_abs() > MAX_CASH_ROUNDING_KOP {
        return Err(ConvertError::CashRoundingTooLarge { rounding_kop });
    }
    if largest_cash_leg(payments).is_none() {
        let refusal = ConvertError::CashRoundingWithoutCash { rounding_kop };
        if payments.is_empty() {
            return Err(refusal);
        }
        refuse_unless_recorded(cmd, fiscal_number, main_pool, refusal).await?;
    }
    // Without a cash leg only a request already recorded comes this far (the form's class was
    // changed since): its first leg carries the rounding, so the inbox compares it.
    let carrier = largest_cash_leg(payments).unwrap_or(0);
    let total_overflow = |value: i64| ConvertError::ValueOverflow {
        value: value.unsigned_abs(),
        context: "the rounded total",
    };
    let owed_kop = goods_kop
        .checked_add(rounding_kop)
        .ok_or_else(|| total_overflow(goods_kop))?;
    let mut other_kop = 0i64;
    let mut non_cash_kop = 0i64;
    for (_, p) in payments.iter().enumerate().filter(|(i, _)| *i != carrier) {
        other_kop = other_kop
            .checked_add(p.sum_kop)
            .ok_or_else(|| total_overflow(p.sum_kop))?;
        if p.type_code != "0" {
            non_cash_kop += p.sum_kop; // within `other_kop`
        }
    }
    let base_kop = goods_kop
        .checked_sub(other_kop)
        .ok_or_else(|| total_overflow(other_kop))?;
    let cash_kop = base_kop
        .checked_add(rounding_kop)
        .ok_or_else(|| total_overflow(base_kop))?;

    // A sale's non-cash payments above the goods are refused as without a rounding: change
    // that cannot come out of cash.
    if cmd.command_type == CommandType::Sell && non_cash_kop > goods_kop.max(owed_kop) {
        let carrier_kop = payments[carrier].sum_kop;
        let paid_kop = other_kop
            .checked_add(carrier_kop)
            .ok_or_else(|| total_overflow(carrier_kop))?;
        let refusal = ConvertError::ChangeExceedsCash {
            goods_kop,
            owed_kop,
            paid_kop,
            excess_kop: paid_kop - owed_kop,
            cash_kop: carrier_kop,
        };
        refuse_unless_recorded(cmd, fiscal_number, main_pool, refusal).await?;
    }
    let refusal = if base_kop <= 0 || cash_kop <= 0 {
        Some(ConvertError::CashRoundingTotalNotPositive {
            goods_kop,
            other_kop,
            rounding_kop,
            cash_kop,
        })
    } else if cash_kop % 10 != 0 {
        Some(ConvertError::CashRoundingNotTenKopecks {
            goods_kop,
            other_kop,
            rounding_kop,
            cash_kop,
        })
    } else {
        None
    };
    if let Some(refusal) = refusal {
        // With several payments the sum rounded depends on which of them is cash.
        if payments.len() == 1 {
            return Err(refusal);
        }
        refuse_unless_recorded(cmd, fiscal_number, main_pool, refusal).await?;
    }
    Ok(JudgedRounding {
        owed_kop,
        carrier,
        base_kop,
    })
}

/// What a cash total is rounded by where there are no coins under 10 kopecks (the National Bank's
/// resolution № 25 of 2018-03-15, point 4), by its last digit: 1-4 down, 5-9 up.
///
/// Both of the National Bank's rules stand here once: the note on a rounding by neither
/// ([`cash_rounding_off_table`]) reads them, and so does the cash console, which as the caller
/// computes the rounding of its own receipts.
pub(crate) fn ten_rounding_kop(goods_kop: i64) -> i64 {
    match goods_kop.rem_euclid(10) {
        d @ 0..=4 => -d,
        d => 10 - d,
    }
}

/// What a cash total is rounded by where there are no 10-kopeck coins either (the same
/// resolution, point 4-1, added by № 115, since 2025-10-01), by its last two digits: 1-24 down to
/// 00, 25-49 up to 50, 51-74 down to 50, 75-99 up to 100.
pub(crate) fn table_rounding_kop(goods_kop: i64) -> i64 {
    match goods_kop.rem_euclid(100) {
        d @ 1..=24 => -d,
        d @ 25..=74 => 50 - d,
        d @ 75..=99 => 100 - d,
        _ => 0,
    }
}

/// The note on a receipt whose stated rounding is neither rule's: the row's payload (`goods_kop`,
/// `rounding`, `table_rounding` and `ten_rounding` — what the two would give) of
/// `CASH_ROUNDING_OFF_TABLE`.  `None`: not rounded, rounded to 10 kopecks
/// ([`ten_rounding_kop`]) or by the table ([`table_rounding_kop`]), or a total the table takes to
/// zero (1-24 kopecks — a point of sale without 10-kopeck coins has to raise it to be paid at
/// all).  `goods_kop` is what was rounded: on a receipt with other payments, the goods' total
/// less them.  Pure; the payload is the converted one.
pub fn cash_rounding_off_table(payload_json: &str) -> Option<serde_json::Value> {
    let rounding = cash_rounding_of(payload_json)?;
    let goods_kop = rounding.before_kop;
    let table = table_rounding_kop(goods_kop);
    let ten = ten_rounding_kop(goods_kop);
    if [table, ten].contains(&rounding.rounding_kop) || goods_kop.checked_add(table)? == 0 {
        return None;
    }
    Some(serde_json::json!({
        "goods_kop": goods_kop,
        "rounding": rounding.rounding_kop,
        "table_rounding": table,
        "ten_rounding": ten,
    }))
}

/// The letters of the tax groups no receipt may use.  `ДБ` — excise 7.5% with no VAT —
/// by operator ruling 2026-12-07.  Compared as stored in the register's tax table.
const FORBIDDEN_TAX_LETTERS: &[&str] = &["ДБ"];

/// Refuse a receipt any of whose lines is taxed by a forbidden group
/// ([`FORBIDDEN_TAX_LETTERS`]).  The group is the register's group of the line
/// ([`LineTaxGroups::of`]), so a register that keeps `ДБ` under another number is
/// covered and a number that means something else there is not.  A group the table does
/// not know is not this guard's business (the signer reports it).  A request already recorded
/// is not judged again ([`refuse_unless_recorded`]).  Before anything is minted.
async fn refuse_forbidden_tax_groups(
    cmd: &CanonicalCommand,
    groups: &LineTaxGroups,
    fiscal_number: &str,
    main_pool: &SqlitePool,
) -> Result<(), ConvertError> {
    for line in &cmd.payload.goods {
        for group in groups.of(line) {
            let letter = group.letter.trim();
            if FORBIDDEN_TAX_LETTERS.contains(&letter) {
                let refusal = ConvertError::TaxGroupNotAllowed {
                    item_name: line.name.clone(),
                    tax_group: group.tx_num,
                    letter: letter.to_string(),
                };
                return refuse_unless_recorded(cmd, fiscal_number, main_pool, refusal).await;
            }
        }
    }
    Ok(())
}

/// The register's tax table and its listener's mapping of the cash program's numbers — what the
/// ingress judges a line's tax group by.
struct LineTaxGroups {
    /// Every group of the table, deactivated ones too.
    table: Vec<tax_groups::TaxGroup>,
    mapping: Vec<DriverNumberMapping>,
}

impl LineTaxGroups {
    /// Pool reads only. `driver_id` — the listener's; `None` — nothing is mapped.
    async fn load(
        driver_id: Option<&DriverId>,
        fiscal_number: &str,
        secure_pool: &SqlitePool,
    ) -> Result<Self, ConvertError> {
        let mapping = match driver_id {
            Some(driver) => driver_mapping_of(secure_pool, driver.as_str())
                .await
                .map_err(|e| ConvertError::TaxTableRead(e.to_string()))?,
            None => Vec::new(),
        };
        let table = tax_groups::list_for_fn(secure_pool, fiscal_number)
            .await
            .map_err(|e| ConvertError::TaxTableRead(e.to_string()))?;
        Ok(Self { table, mapping })
    }

    /// The register's groups `line` is taxed by, its first number's and then its second's: each
    /// number read the way the signer reads it ([`register_tax_group`]). The second is absent at 0
    /// (without dual-tax mode a second group is refused later anyway); a number the mapping or the
    /// table does not know names no group.
    fn of(&self, line: &FiscalLine) -> impl Iterator<Item = &tax_groups::TaxGroup> {
        let second = Some(line.tax_group_2).filter(|number| *number != 0);
        [Some(line.tax_group_1), second]
            .into_iter()
            .flatten()
            .filter_map(|number| {
                let group = register_tax_group(&self.mapping, i64::from(number))?;
                self.table.iter().find(|row| row.tx_num == group)
            })
    }

    /// The first excise group `line` is taxed by ([`Levy::of_table_rate`]: a non-zero rate other
    /// than the 7.5 % pension-fund charge — the rule that names the printed row `АКЦ.ПОД.`).
    fn excise_of(&self, line: &FiscalLine) -> Option<&tax_groups::TaxGroup> {
        self.of(line)
            .find(|group| Levy::of_table_rate(group.dtpr) == Some(Levy::Excise))
    }
}

/// A line's УКТ ЗЕД code is there: given, and not blank. The ingress puts no shape on the code
/// (only the console's form asks for 4 to 10 digits of what is typed into it); the excise guard
/// asks only that an excisable line carries one.
fn has_uktzed(line: &FiscalLine) -> bool {
    line.uktzed
        .as_deref()
        .is_some_and(|code| !code.trim().is_empty())
}

/// Operator decision 2026-12-16 — Law № 3817-IX: from 1 January 2027 a sale of excisable goods
/// through a register that is not in the Unified register of licensees is fined 200 % of the
/// goods, at least 85 minimum wages (art. 73 part 2 point 23; art. 34 — the licensees' register
/// lists the registers' fiscal numbers).
///
/// A line is EXCISABLE when the register taxes it by an excise group
/// ([`LineTaxGroups::excise_of`]). A group the table does not know is not this guard's business.
/// Then, in this order:
/// 1. a SALE needs the register's "sale of excisable goods is allowed" setting
///    ([`excise_sale_settings`]; no row = not allowed) → [`ConvertError::ExciseSaleNotAllowed`]
///    naming the first excisable line. A RETURN does not: the fine is for selling;
/// 2. every excisable line, of a sale or of a return, needs its УКТ ЗЕД code
///    ([`has_uktzed`]) → [`ConvertError::ExciseUktzedRequired`] naming the first without one.
///
/// 3. the excise stamps of every line that carries any, whatever its group
///    ([`excise_stamp_refusal`], under the register's "sale by whole bottles only" setting).
///
/// A request already recorded in the inbox under its key is not judged again
/// ([`refuse_unless_recorded`]): the retry of an issued receipt must not become a refusal because
/// a setting was switched since. Pool reads only, before anything is minted, outside any write
/// transaction.
async fn refuse_excise(
    cmd: &CanonicalCommand,
    groups: &LineTaxGroups,
    fiscal_number: &str,
    main_pool: &SqlitePool,
) -> Result<(), ConvertError> {
    match excise_refusal(cmd, groups, fiscal_number, main_pool).await? {
        Some(refusal) => refuse_unless_recorded(cmd, fiscal_number, main_pool, refusal).await,
        None => Ok(()),
    }
}

/// The refusal [`refuse_excise`] gives a receipt, before the inbox is asked about it.
async fn excise_refusal(
    cmd: &CanonicalCommand,
    groups: &LineTaxGroups,
    fiscal_number: &str,
    main_pool: &SqlitePool,
) -> Result<Option<ConvertError>, ConvertError> {
    // Each excisable line, with the first excise group it is in.
    let excisable: Vec<(&FiscalLine, i64, String)> = cmd
        .payload
        .goods
        .iter()
        .filter_map(|line| {
            let group = groups.excise_of(line)?;
            Some((line, group.tx_num, group.letter.trim().to_string()))
        })
        .collect();
    let has_stamps = cmd
        .payload
        .goods
        .iter()
        .any(|line| !line.excise_stamps.is_empty());
    if excisable.is_empty() && !has_stamps {
        return Ok(None);
    }
    let settings = excise_sale_settings::get(main_pool, fiscal_number)
        .await
        .map_err(|e| ConvertError::ExciseCheckRead(e.to_string()))?;
    // 1. A sale needs the register's permission; a return does not.
    if let Some((first_line, first_group, first_letter)) = excisable.first() {
        if cmd.command_type == CommandType::Sell && !settings.allowed {
            return Ok(Some(ConvertError::ExciseSaleNotAllowed {
                item_name: first_line.name.clone(),
                tax_group: *first_group,
                letter: first_letter.clone(),
            }));
        }
    }
    // 2. Every excisable line, of a sale or of a return, needs its УКТ ЗЕД code.
    let missing = excisable.iter().find(|(line, ..)| !has_uktzed(line));
    if let Some((line, tax_group, letter)) = missing {
        return Ok(Some(ConvertError::ExciseUktzedRequired {
            item_name: line.name.clone(),
            tax_group: *tax_group,
            letter: letter.clone(),
        }));
    }
    // 3. The excise stamps.
    Ok(excise_stamp_refusal(
        &cmd.payload.goods,
        settings.whole_units_only,
    ))
}

/// Why an excise stamp that is not well formed ([`excise_stamp_is_well_formed`]) is refused —
/// the reason `EXCISE_STAMP_INVALID` names.
pub const EXCISE_STAMP_SHAPE: &str =
    "an excise stamp is 4 Latin letters and 6 digits, like ABCD123456";

/// THE shape of an excise stamp (operator ruling 2026-12-16, "a format-and-logic control of
/// stamps, for all registers"): exactly 4 Latin capital letters `A`–`Z` followed by 6 digits
/// `0`–`9` — ten characters, judged on the value AS GIVEN. Nothing is trimmed, upper-cased or
/// transliterated: what the point of sale sent is what would be signed, so a lower-case letter,
/// a Cyrillic look-alike (А В Е К М Н О Р С Т Х І), a space inside or around the stamp, or any
/// other length is refused.
///
/// Where the shape comes from: the paper excise stamp's series (4 letters) and number (6 digits)
/// — 6 672 of the 6 680 stamps of the reference program's recorded production receipts; the other
/// 8 were typing errors, and the tax service accepted all 8 receipts: it does not check the shape,
/// so this rule is the only guard.
///
/// The ELECTRONIC excise stamp announced for 2027 will have another shape: add it HERE when its
/// format is published. ONE rule for the ingress ([`excise_stamp_refusal`]) and the cash
/// console's form (`admin_ui::console`). Stored documents, the signer and the printing take any
/// stored stamp — they are not judged again.
pub fn excise_stamp_is_well_formed(stamp: &str) -> bool {
    let b = stamp.as_bytes();
    b.len() == 10
        && b[..4].iter().all(u8::is_ascii_uppercase)
        && b[4..].iter().all(u8::is_ascii_digit)
}

/// Operator rulings 2026-12-16 — the excise stamps (`FiscalLine::excise_stamps`) of a SALE or a
/// RETURN, every line that carries any, whatever its tax group. Whether a line needs a stamp at
/// all is not judged (beer has none); a line without stamps is not this rule's business. Over the
/// whole receipt, in this order:
/// 1. every stamp is well formed ([`excise_stamp_is_well_formed`]) →
///    [`ConvertError::ExciseStampInvalid`];
/// 2. a stamp is given once per receipt — not twice in one line (a double scan), not in two lines:
///    it is scanned once, in a restaurant when the first portion is poured from the bottle, and
///    later portions of that bottle go without a stamp → [`ConvertError::ExciseStampRepeated`];
/// 3. by whole bottles only (`whole_units_only` — a SHOP that sells by the PIECE: the quantity
///    is bottles): a line with stamps has a whole quantity and as many stamps as units; a
///    fractional quantity with stamps is refused → [`ConvertError::ExciseStampCountMismatch`].
///
/// Without "whole bottles only" the count is not judged. A venue that sells by VOLUME (a
/// restaurant: the quantity is litres) leaves it off: there the number of bottles cannot be told
/// from the quantity (two 0.5 l bottles are one line of 1.0 with two stamps, three are 1.5 with
/// three); a cocktail is one unit with two stamps. Such a venue still gets the shape check and "a
/// stamp is given once per receipt". A line without a stamp is not judged in any mode (a portion
/// poured from a bottle opened earlier).
///
/// ONE rule for the ingress and the cash console (which builds its documents through the
/// ingress); pure.
pub fn excise_stamp_refusal(goods: &[FiscalLine], whole_units_only: bool) -> Option<ConvertError> {
    for line in goods {
        for stamp in &line.excise_stamps {
            if !excise_stamp_is_well_formed(stamp) {
                return Some(ConvertError::ExciseStampInvalid {
                    item_name: line.name.clone(),
                    stamp: stamp.clone(),
                    reason: EXCISE_STAMP_SHAPE,
                });
            }
        }
    }
    // A stamp is scanned once: twice in a line or anywhere in the receipt is an error.
    let mut in_receipt: HashSet<&str> = HashSet::new();
    for line in goods {
        for stamp in &line.excise_stamps {
            if !in_receipt.insert(stamp.as_str()) {
                return Some(ConvertError::ExciseStampRepeated {
                    item_name: line.name.clone(),
                    stamp: stamp.clone(),
                });
            }
        }
    }
    if whole_units_only {
        for line in goods.iter().filter(|line| !line.excise_stamps.is_empty()) {
            // Sold by the piece: the quantity is bottles — whole, one stamp each.
            let whole = line.quantity_milli % 1000 == 0;
            if !whole || line.excise_stamps.len() as u64 != line.quantity_milli / 1000 {
                return Some(ConvertError::ExciseStampCountMismatch {
                    item_name: line.name.clone(),
                    quantity_milli: line.quantity_milli,
                    stamps: line.excise_stamps.len(),
                });
            }
        }
    }
    None
}

/// The УКТ ЗЕД headings (the first four digits of a goods code) that LOOK excisable — the
/// operator's working list of 2026-12-16, for the excise WARNINGS only ([`excise_warnings`]):
/// 2203 beer, 2204 wine, 2205 vermouth, 2206 other fermented beverages (cider, perry, mead),
/// 2207 ethyl alcohol, 2208 spirits, 2401–2404 tobacco and nicotine products.
///
/// Nothing is REFUSED by a goods code: refusals by goods code are deliberately not decided — a
/// refusal goes by the line's tax group ([`refuse_excise`]). Fuel and the other excisable goods
/// are not covered by this list.
pub const EXCISE_LOOKING_HEADINGS: [&str; 10] = [
    "2203", "2204", "2205", "2206", "2207", "2208", "2401", "2402", "2403", "2404",
];

/// Spirits — the heading of [`ExciseWarningKind::SpiritsWithoutStamp`].
pub const SPIRITS_HEADING: &str = "2208";

/// The heading of a line's УКТ ЗЕД code: its first four characters once every whitespace
/// character inside it is removed, when those four are digits. Recorded production data carries
/// the code with non-breaking spaces inside; [`char::is_whitespace`] removes those (U+00A0,
/// U+2007, U+202F) as it removes a space or a tab. `None` — no code, or one without four digits
/// before anything else: such a code matches no heading.
pub fn uktzed_heading(code: Option<&str>) -> Option<String> {
    let heading: String = code?
        .chars()
        .filter(|c| !c.is_whitespace())
        .take(4)
        .collect();
    (heading.len() == 4 && heading.bytes().all(|b| b.is_ascii_digit())).then_some(heading)
}

/// The three excise WARNINGS of a SALE (operator decision 2026-12-16 — "the product must protect
/// the client where it can": where the gateway reliably sees a fined violation it refuses
/// ([`refuse_excise`]); where it cannot know for sure it warns without blocking). A warning never
/// changes the receipt, its answer, its timing or its outcome: the ingress records it after the
/// outcome, detached (`handler::warn_excise`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ExciseWarningKind {
    /// W1 — spirits ([`SPIRITS_HEADING`]) without an excise stamp, on a register that sells by
    /// whole bottles only. No other register gets it: pouring from an opened bottle is lawful and
    /// stampless.
    SpiritsWithoutStamp,
    /// W2 — goods that look excisable ([`EXCISE_LOOKING_HEADINGS`]) sold in an ordinary tax group
    /// on a register not allowed to sell excisable goods. A warning, not a refusal: wine without
    /// added spirit (2204) lawfully needs no licence.
    ExciseLookingInOrdinaryGroup,
    /// W3 — an excise tax group used for goods whose code does not look excisable.
    OrdinaryLookingInExciseGroup,
}

impl ExciseWarningKind {
    pub const ALL: [Self; 3] = [
        Self::SpiritsWithoutStamp,
        Self::ExciseLookingInOrdinaryGroup,
        Self::OrdinaryLookingInExciseGroup,
    ];

    /// The audit event the warning is recorded under — the problem journal's kind
    /// (`problems::classify` / `problems::explain`).
    pub fn audit_event(self) -> &'static str {
        match self {
            Self::SpiritsWithoutStamp => "INGRESS_EXCISE_WARNING_SPIRITS_NO_STAMP",
            Self::ExciseLookingInOrdinaryGroup => "INGRESS_EXCISE_WARNING_ORDINARY_GROUP",
            Self::OrdinaryLookingInExciseGroup => "INGRESS_EXCISE_WARNING_ORDINARY_CODE",
        }
    }
}

/// One excise warning of a receipt — one per (kind, heading).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExciseWarning {
    pub kind: ExciseWarningKind,
    /// The heading of the code it was seen on ([`uktzed_heading`]); `None` — a code without four
    /// leading digits (only [`ExciseWarningKind::OrdinaryLookingInExciseGroup`]).
    pub heading: Option<String>,
    /// The name of the first line it was seen on (the register's own journal only).
    pub item_name: String,
    /// How many lines of the receipt carry it.
    pub lines: usize,
}

/// The excise warnings of a SALE's lines (operator decision 2026-12-16), one per (kind, heading),
/// ordered by kind, then heading. `on_excise_group[i]` — line `i` is in an excise group (the rule
/// of [`refuse_excise`]); `settings` — the register's two excise settings. Each line's code is
/// compared by its heading ([`uktzed_heading`]):
/// - W1 [`ExciseWarningKind::SpiritsWithoutStamp`] — a register selling by whole bottles only:
///   heading [`SPIRITS_HEADING`] and no excise stamp, whatever the group;
/// - W2 [`ExciseWarningKind::ExciseLookingInOrdinaryGroup`] — a register NOT allowed to sell
///   excisable goods: a heading in [`EXCISE_LOOKING_HEADINGS`] on a line in no excise group (a
///   line in an excise group there is refused, not warned);
/// - W3 [`ExciseWarningKind::OrdinaryLookingInExciseGroup`] — a line in an excise group whose code
///   (given: without one the sale is refused) has no heading in the list.
///
/// A RETURN is not warned: [`excise_warnings_of`] asks for a SALE only. Pure.
pub fn excise_warnings(
    goods: &[FiscalLine],
    on_excise_group: &[bool],
    settings: excise_sale_settings::ExciseSaleSettings,
) -> Vec<ExciseWarning> {
    let mut found: BTreeMap<(ExciseWarningKind, Option<String>), (String, usize)> = BTreeMap::new();
    for (line, &in_excise_group) in goods.iter().zip(on_excise_group) {
        let heading = uktzed_heading(line.uktzed.as_deref());
        let looks_excisable = heading
            .as_deref()
            .is_some_and(|h| EXCISE_LOOKING_HEADINGS.contains(&h));
        let mut kinds = Vec::new();
        if settings.whole_units_only
            && heading.as_deref() == Some(SPIRITS_HEADING)
            && line.excise_stamps.is_empty()
        {
            kinds.push(ExciseWarningKind::SpiritsWithoutStamp);
        }
        if !settings.allowed && !in_excise_group && looks_excisable {
            kinds.push(ExciseWarningKind::ExciseLookingInOrdinaryGroup);
        }
        if in_excise_group && has_uktzed(line) && !looks_excisable {
            kinds.push(ExciseWarningKind::OrdinaryLookingInExciseGroup);
        }
        for kind in kinds {
            found
                .entry((kind, heading.clone()))
                .and_modify(|(_, lines)| *lines += 1)
                .or_insert_with(|| (line.name.clone(), 1));
        }
    }
    found
        .into_iter()
        .map(|((kind, heading), (item_name, lines))| ExciseWarning {
            kind,
            heading,
            item_name,
            lines,
        })
        .collect()
}

/// Whether a command can carry an excise warning at all: a SALE with a line that gives a УКТ ЗЕД
/// code — every warning is about a line's code. Nothing is read for any other command.
pub fn may_warn_excise(cmd: &CanonicalCommand) -> bool {
    cmd.command_type == CommandType::Sell && cmd.payload.goods.iter().any(has_uktzed)
}

/// The excise warnings of a SALE ([`excise_warnings`]) with what they need read from the
/// register: whether each line is in an excise group — the rule of [`refuse_excise`]
/// ([`LineTaxGroups::excise_of`], `driver_id` — the listener's) — and the register's two excise
/// settings ([`excise_sale_settings`]; no row = the defaults). Empty, with nothing read, for a
/// command [`may_warn_excise`] rules out. Pool reads only — no write, no transaction.
pub async fn excise_warnings_of(
    cmd: &CanonicalCommand,
    driver_id: &DriverId,
    fiscal_number: &str,
    main_pool: &SqlitePool,
    secure_pool: &SqlitePool,
) -> Result<Vec<ExciseWarning>, ConvertError> {
    if !may_warn_excise(cmd) {
        return Ok(Vec::new());
    }
    let groups = LineTaxGroups::load(Some(driver_id), fiscal_number, secure_pool).await?;
    let on_excise_group: Vec<bool> = cmd
        .payload
        .goods
        .iter()
        .map(|line| groups.excise_of(line).is_some())
        .collect();
    let settings = excise_sale_settings::get(main_pool, fiscal_number)
        .await
        .map_err(|e| ConvertError::ExciseCheckRead(e.to_string()))?;
    Ok(excise_warnings(
        &cmd.payload.goods,
        &on_excise_group,
        settings,
    ))
}

/// The fiscal number of the receipt a RETURN refers to, as it goes to DPS in
/// `Check.id_cancel`: taken as given (DPS decides whether such a receipt exists), but it
/// must look like an identifier — non-blank, at most 64 characters, no whitespace, nothing
/// that may not go into a document ([`document_text`]).  DPS issues decimal numbers in production
/// and URL-safe tokens on the test server; nothing narrower than this is assumed.
fn valid_return_reference(reference: &str) -> Result<String, ConvertError> {
    let invalid = |reason| ConvertError::ReturnCheckNumberInvalid { reason };
    if reference.is_empty() {
        return Err(invalid("blank"));
    }
    if reference.chars().count() > 64 {
        return Err(invalid("longer than 64 characters"));
    }
    let fault = document_text(TextKind::Identifier, reference).err();
    if reference.contains(char::is_whitespace) || matches!(fault, Some(TextFault::Control(_))) {
        return Err(invalid("whitespace or control characters"));
    }
    if fault.is_some() {
        return Err(invalid("a character outside windows-1251"));
    }
    Ok(reference.to_string())
}

/// The four payment forms every register has: Cash=1, Cashless1=2, Cashless2=3,
/// Cashless3=4 (D1 frozen slots).  Returns `(pay_index, kind_is_cash)`; `None` for
/// [`PaymentKind::Form`], whose number the payment itself carries.
fn payment_slot(kind: PaymentKind) -> Option<(i64, bool)> {
    match kind {
        PaymentKind::Cash => Some((1, true)),
        PaymentKind::Cashless1 => Some((2, false)),
        PaymentKind::Cashless2 => Some((3, false)),
        PaymentKind::Cashless3 => Some((4, false)),
        PaymentKind::Form => None,
    }
}

/// Which of the register's payment forms a payment is made with, and — for the four named
/// types — whether that form must be a cash one.
///
/// A register's forms are an open list (operator ruling 2026-12-07: the first four are
/// always there, the rest are added as needed).  `"type": "FORM"` names any of them by
/// `form_index`; the named types keep meaning forms 1..4.
fn payment_form(p: &CanonicalPayment) -> Result<(i64, Option<bool>), ConvertError> {
    let invalid = |reason| ConvertError::PaymentFormIndexInvalid { reason };
    match (payment_slot(p.kind), p.form_index) {
        (Some((slot, is_cash)), None) => Ok((slot, Some(is_cash))),
        (Some((slot, is_cash)), Some(index)) if i64::from(index) == slot => {
            Ok((slot, Some(is_cash)))
        }
        (Some(_), Some(_)) => Err(invalid("form_index contradicts the payment type")),
        (None, None) => Err(invalid("a FORM payment needs form_index")),
        (None, Some(0)) => Err(invalid("payment forms are numbered from 1")),
        (None, Some(index)) => Ok((i64::from(index), None)),
    }
}

/// The largest single payment leg accepted, kopecks (99 999 999.99 грн): what is handed over
/// is bounded, so no payment can stand in for a "whatever it takes" amount and every sum over
/// the legs stays far inside `i64`.  Above it → `ValueOverflow` (`VALUE_OVERFLOW`, 422).
const MAX_PAYMENT_LEG_KOP: u64 = 9_999_999_999;

/// May this payment be made with the register's payment form it names? THE answer for every command
/// that takes a payment — a sale's and a return's legs ([`convert_payment`]) and the cash advance's
/// card leg: the amount is within [`MAX_PAYMENT_LEG_KOP`], the register has the form and it is
/// active, its class is the one the payment's type means, and a bank terminal's slip is only on a
/// non-cash form and names that form, the form's name may go into a document.
/// `Ok` — the form's row, its name as it goes there ([`written_text`]); whether it is cash is
/// `row.iscash`.
///
/// What depends on the register's settings (active, the name, the class under a slip) judges a NEW
/// request only ([`refuse_unless_recorded`]).
async fn payment_form_for(
    p: &CanonicalPayment,
    cmd: &CanonicalCommand,
    fiscal_number: &str,
    main_pool: &SqlitePool,
    secure_pool: &SqlitePool,
) -> Result<payment_methods::PaymentMethod, ConvertError> {
    if p.amount_kopecks > MAX_PAYMENT_LEG_KOP {
        return Err(ConvertError::ValueOverflow {
            value: p.amount_kopecks,
            context: "payment.amount_kopecks above 9_999_999_999",
        });
    }
    let (pay_index, must_be_cash) = payment_form(p)?;
    let mut row = payment_methods::find(secure_pool, fiscal_number, pay_index)
        .await?
        .ok_or_else(|| ConvertError::MissingPaymentMethod {
            fiscal_number: fiscal_number.to_string(),
            pay_index,
        })?;
    if !row.is_active {
        let refusal = ConvertError::InactivePaymentMethod {
            fiscal_number: fiscal_number.to_string(),
            pay_index,
        };
        refuse_unless_recorded(cmd, fiscal_number, main_pool, refusal).await?;
    }
    // A name stored before its setter judged it.
    let field = || format!("форма оплати {pay_index} {:?}: назва", row.name);
    let name = written_text(
        cmd,
        fiscal_number,
        main_pool,
        TextKind::Free,
        field,
        &row.name,
    )
    .await?;
    row.name = name;
    if let Some(kind_is_cash) = must_be_cash {
        if row.iscash != kind_is_cash {
            return Err(ConvertError::PaymentSlotKindMismatch {
                fiscal_number: fiscal_number.to_string(),
                pay_index,
                slot_iscash: row.iscash,
                kind_is_cash,
            });
        }
    }
    // From here on the FORM's own class decides — a payment named by number has no other.
    if let Some(slip) = &p.acquirer_slip {
        if row.iscash {
            // The form's class is a setting (forms from 5 on can change theirs).
            let refusal = ConvertError::AcquirerSlipOnCashPayment {
                fiscal_number: fiscal_number.to_string(),
                pay_index,
            };
            refuse_unless_recorded(cmd, fiscal_number, main_pool, refusal).await?;
        }
        if i64::from(slip.payment_form_index) != pay_index {
            return Err(ConvertError::AcquirerSlipFormMismatch {
                fiscal_number: fiscal_number.to_string(),
                pay_index,
                slip_payment_form_index: slip.payment_form_index,
            });
        }
    }
    Ok(row)
}

async fn convert_payment(
    p: &CanonicalPayment,
    cmd: &CanonicalCommand,
    fiscal_number: &str,
    main_pool: &SqlitePool,
    secure_pool: &SqlitePool,
) -> Result<CheckPaymentOut, ConvertError> {
    let row = payment_form_for(p, cmd, fiscal_number, main_pool, secure_pool).await?;
    let kind_is_cash = row.iscash;
    let mut out = CheckPaymentOut {
        name: row.name,
        sum_kop: to_i64(p.amount_kopecks, "payment.amount_kopecks")?,
        // `<M T=>` is the CLASS of the payment form, not its number: 0 = cash,
        // 1 = non-cash.  That is what the reference register software sends
        // (every non-cash form, the default «Кредит» and «Сертифікат» included,
        // goes out as 1).  Until 2026-12-07 this was `pay_index − 1`, which sent
        // forms 3 and 4 as types 2 and 3.
        type_code: if kind_is_cash { "0" } else { "1" }.to_string(),
        pa: None,
        pb: None,
        pc: None,
        pd: None,
        pe: None,
        pf: None,
        psnm: None,
        rrn: None,
        rm: None,
        smb: None,
        smm: None,
        smp: None,
    };
    // What the bank terminal answered for this payment rides on its row to
    // DPS (`<M PA PB PC PD PE PF PSNM RRN>`).  The field correspondence is
    // the one `CashAdvanceEpz` uses below, read off WebCheck (`StringXML.cs`
    // `DopTegE`; W4-Z1 §Q1 settled there).  A blank requisite / a zero
    // commission is left out (the XML layer emits populated attrs only).
    // The two `*_signature_placeholder` flags are print-slip layout hints
    // with no place in a fiscal document — not carried, as on the EPZ path.
    if let Some(slip) = &p.acquirer_slip {
        let present = |value: &str| (!value.is_empty()).then(|| value.to_string());
        out.pa = present(&slip.merchant_id);
        out.pb = present(&slip.terminal_id);
        out.pc = present(&slip.operation_type);
        out.pd = present(&slip.pan);
        out.pe = present(&slip.approval_code);
        out.psnm = present(&slip.payment_system);
        out.rrn = present(&slip.transaction_code);
        let fee_kop = to_i64(slip.fee_kopecks, "acquirer_slip.fee_kopecks")?;
        out.pf = (fee_kop > 0).then_some(fee_kop);
    }
    Ok(out)
}

fn finalize<T: Serialize>(out: &T) -> Result<ConvertedPayload, ConvertError> {
    let bytes = canonical_json_bytes(out)?;
    let payload_sha256_canonical: [u8; 32] = Sha256::digest(&bytes).into();
    let payload_json =
        String::from_utf8(bytes).expect("canonical JSON is always valid UTF-8 (serde_json output)");
    Ok(ConvertedPayload {
        payload_json,
        payload_sha256_canonical,
    })
}

/// Convert a wire [`CanonicalCommand`] into the signer-ready payload +
/// recomputed canonical hash.  `secure_pool` holds `payment_methods`
/// (SELL/RETURN payment names); `main_pool` holds the ledger +
/// `node_state` for the `ZReport`/`ShiftClose` shift aggregation;
/// `driver_id` is the listener's — its mapping says which of the register's
/// tax groups a line is in.
/// All DB access is read-only and outside any write transaction
/// (invariant #1).
pub async fn convert_for_listener(
    cmd: &CanonicalCommand,
    driver_id: &DriverId,
    fiscal_number: &str,
    main_pool: &SqlitePool,
    secure_pool: &SqlitePool,
) -> Result<ConvertedPayload, ConvertError> {
    convert(cmd, Some(driver_id), fiscal_number, main_pool, secure_pool).await
}

/// [`convert_for_listener`] of a listener that maps no tax groups — for tests.
#[cfg(any(test, feature = "test-support"))]
pub async fn convert_to_signer_payload(
    cmd: &CanonicalCommand,
    fiscal_number: &str,
    main_pool: &SqlitePool,
    secure_pool: &SqlitePool,
) -> Result<ConvertedPayload, ConvertError> {
    convert(cmd, None, fiscal_number, main_pool, secure_pool).await
}

async fn convert(
    cmd: &CanonicalCommand,
    driver_id: Option<&DriverId>,
    fiscal_number: &str,
    main_pool: &SqlitePool,
    secure_pool: &SqlitePool,
) -> Result<ConvertedPayload, ConvertError> {
    // `raw_frames` carries M5-scope fiscal data (check-level discounts /
    // header & footer / service amounts) the structured DTO does not capture
    // — fail closed for EVERY converted doc-type if present, rather than sign
    // it away.  Hoisted ABOVE the match: a
    // SHIFT_OPEN finalizes to a fixed `{opening_sum_kop:0}` and would otherwise
    // silently DROP raw_frames, collapsing two distinct submissions to the same
    // converted payload + hash (an idempotency-key content collision).
    if !cmd.payload.raw_frames.is_empty() {
        return Err(ConvertError::RawFramesNotSupported {
            count: cmd.payload.raw_frames.len(),
        });
    }
    // A receipt-level discount on anything but a receipt has nowhere to go — refused
    // rather than dropped (two submissions that differ only in it must not convert to
    // the same payload).
    if cmd.payload.discount.is_some()
        && !matches!(cmd.command_type, CommandType::Sell | CommandType::Return)
    {
        return Err(ConvertError::ReceiptAdjustmentNotSupported);
    }
    // A cash rounding likewise (0 is no rounding).
    let rounding_kop = cmd.payload.cash_rounding_kopecks.unwrap_or(0);
    if rounding_kop != 0 && !matches!(cmd.command_type, CommandType::Sell | CommandType::Return) {
        return Err(ConvertError::CashRoundingNotSupported { rounding_kop });
    }
    // `return_check_number` (the original-receipt link a RETURN references)
    // has no slot in the compact `<C T=>` wire dialect we ship (ORDERRETNUM is
    // never emitted by the Python-prod / WebCheck reference serializers).
    // Fail closed for every convert-routed doc-type if present — like
    // `raw_frames`, hoisted ABOVE the match — rather than accept-and-drop it
    // (fail-open).  Z-class (ShiftClose/ZReport) is routed AROUND convert at
    // ingress (`is_z_class`) and is intentionally out of scope: the field is
    // envelope-only (never serialized into any stored/wire payload — only
    // `cmd.payload` is) and semantically inapplicable to a Z (no original
    // receipt), so it cannot leak regardless.  See
    // `ConvertError::ReturnCheckNumberNotSupported` for the full ground-truth.
    // A RETURN may name the receipt it returns; the reference travels to DPS as
    // `Check.id_cancel` (see `ConvertError::ReturnCheckNumberNotSupported`).
    let return_check_number = match (&cmd.return_check_number, cmd.command_type) {
        (None, _) => None,
        (Some(reference), CommandType::Return) => Some(valid_return_reference(reference)?),
        (Some(_), _) => return Err(ConvertError::ReturnCheckNumberNotSupported),
    };
    match cmd.command_type {
        CommandType::ShiftOpen => finalize(&ShiftOpenOut { opening_sum_kop: 0 }),
        CommandType::Sell | CommandType::Return => {
            if cmd.payload.goods.is_empty() {
                return Err(ConvertError::EmptyGoods);
            }
            let cmd = &with_written_texts(cmd, fiscal_number, main_pool).await?;
            // `payload.direction` is intentionally NOT emitted — Sell vs
            // Return is carried by `command_type` (→ `WireArtifactKind`),
            // so the inner CheckJson is direction-agnostic (no data lost).
            let dual_tax_active = cmd.payload.dual_tax_mode.is_some();
            let groups = LineTaxGroups::load(driver_id, fiscal_number, secure_pool).await?;
            refuse_forbidden_tax_groups(cmd, &groups, fiscal_number, main_pool).await?;
            refuse_excise(cmd, &groups, fiscal_number, main_pool).await?;
            let items = cmd
                .payload
                .goods
                .iter()
                .map(|l| convert_item(l, dual_tax_active))
                .collect::<Result<Vec<_>, _>>()?;
            let mut payments = Vec::with_capacity(cmd.payload.payments.len());
            for p in &cmd.payload.payments {
                payments
                    .push(convert_payment(p, cmd, fiscal_number, main_pool, secure_pool).await?);
            }

            // ── L5 G2 — ZeroPriceLine (a good with item_sum_kop == 0) ──────────
            // Pure in-memory scan over the converted items (SELL + RETURN).
            // Distinct from ZeroQuantityLine (a zero-PRICE good keeps qty > 0).
            if let Some(zero) = items.iter().find(|it| it.sum_kop == 0) {
                return Err(ConvertError::ZeroPriceLine {
                    item_name: zero.name.clone(),
                });
            }

            // A discount / markup on the whole receipt becomes each line's own
            // share BEFORE anything is judged by what the lines are charged (G4
            // below, the tax base and the Z turnover downstream).
            let mut items = items;
            if let Some(adjustment) = &cmd.payload.discount {
                spread_receipt_adjustment(&mut items, adjustment)?;
            }

            // ── L5 G3 — ZeroPaymentAmount (a declared payment leg == 0) ────────
            // Pure in-memory scan over the converted payments (SELL + RETURN).
            if let Some((idx, _)) = payments.iter().enumerate().find(|(_, p)| p.sum_kop == 0) {
                return Err(ConvertError::ZeroPaymentAmount { pay_index: idx });
            }

            // What is owed: Σ of each line's sum after its own discount / surcharge (and its
            // share of a receipt-level one, spread above) — bd PRRO_GATE-5xd: comparing
            // against `price × quantity` refused every discounted sale paid at its price.
            // Checked: an overflow is refused, never saturated into a wrong total.
            let mut goods_kop: i64 = 0;
            for item in &items {
                goods_kop = item
                    .charged_kop_checked()
                    .and_then(|charged| goods_kop.checked_add(charged))
                    .ok_or_else(|| ConvertError::ValueOverflow {
                        value: item.sum_kop.unsigned_abs(),
                        context: "the goods' total",
                    })?;
            }

            // ── Declared total — must be what is owed ──────────────────────────
            // The receipt's total as signed (`<E SM>`), answered and printed is the
            // caller's `totals.sale_kopecks` on a SELL / `totals.return_kopecks` on a
            // RETURN: it must EQUAL what the goods are charged, zero tolerance, whether or
            // not payment legs are declared.  After G2 / the empty-goods check (their codes
            // keep precedence), before G1 / G4 / change.  The other side of `totals` is not
            // checked (unused for this document).
            let declared_kop = if cmd.command_type == CommandType::Sell {
                cmd.payload.totals.sale_kopecks
            } else {
                cmd.payload.totals.return_kopecks
            };
            if i64::try_from(declared_kop) != Ok(goods_kop) {
                return Err(ConvertError::DeclaredTotalMismatch {
                    declared_kop,
                    goods_kop,
                });
            }

            // ── Cash rounding — what is owed is the goods' total plus it ──────
            // Carried by the leg the change comes from, change or not: the part of the goods'
            // total that leg pays, before rounding, and the kopecks it went down or up by,
            // unsigned — so its `sum_kop − rm = smb + smp − smm`, other payments or not.
            // Everything below compares the payments with `owed_kop`; a receipt without
            // rounding owes its goods' total and stores none of the three.
            let mut owed_kop = goods_kop;
            if rounding_kop != 0 {
                let judged = refuse_cash_rounding(
                    cmd,
                    fiscal_number,
                    main_pool,
                    &payments,
                    goods_kop,
                    rounding_kop,
                )
                .await?;
                owed_kop = judged.owed_kop;
                let leg = &mut payments[judged.carrier];
                leg.smb = Some(judged.base_kop);
                if rounding_kop > 0 {
                    leg.smp = Some(rounding_kop);
                } else {
                    leg.smm = Some(-rounding_kop);
                }
            }

            // What is paid — only when ≥1 payment leg is declared: a receipt with NO
            // payment legs is the pre-existing "cash implied" shape convert tolerates.
            // Checked, like what is owed.
            let owed_and_paid: Option<(i64, i64)> = if payments.is_empty() {
                None
            } else {
                let mut paid_kop: i64 = 0;
                for p in &payments {
                    paid_kop = paid_kop.checked_add(p.sum_kop).ok_or_else(|| {
                        ConvertError::ValueOverflow {
                            value: p.sum_kop.unsigned_abs(),
                            context: "the payments' total",
                        }
                    })?;
                }
                Some((owed_kop, paid_kop))
            };

            // ── Change — a SELL paid above what is owed ────────────────────────
            // The excess is change, given in cash from ONE cash-class leg: the one with
            // the largest sum (the earliest on a tie).  That leg keeps `sum_kop` = what was
            // handed over (`<M SM>`) and carries the change as `rm` (`<M RM>`) — WebCheck
            // `StringXML.cs:869-879, :1011`; the drawer, the Z and the X count it net
            // (`sum_kop − rm`).  No cash leg, or an excess above that leg's sum, is refused
            // as `ChangeExceedsCash` — AFTER G1 / G4 below, so their precedence is as before.
            // An exact receipt gets no `rm`: its payload bytes and hash are unchanged.
            let mut change_refusal: Option<ConvertError> = None;
            if let (CommandType::Sell, Some((owed_kop, paid_kop))) =
                (cmd.command_type, owed_and_paid)
            {
                if paid_kop > owed_kop {
                    let excess_kop = paid_kop.checked_sub(owed_kop).ok_or_else(|| {
                        ConvertError::ValueOverflow {
                            value: paid_kop.unsigned_abs(),
                            context: "the change",
                        }
                    })?;
                    let from = largest_cash_leg(&payments);
                    match from {
                        Some(i) if excess_kop <= payments[i].sum_kop => {
                            payments[i].rm = Some(excess_kop);
                        }
                        _ => {
                            change_refusal = Some(ConvertError::ChangeExceedsCash {
                                goods_kop,
                                owed_kop,
                                paid_kop,
                                excess_kop,
                                cash_kop: from.map_or(0, |i| payments[i].sum_kop),
                            });
                        }
                    }
                }
            }

            // ── L5 G1 — CashCapExceeded (SELL net cash Σ > 4_999_999 kop) ──────
            // Caps the CASH portion, NOT the receipt total.  SELL-only (a RETURN pays
            // cash OUT).  The cap is on the cash SETTLED — each cash leg net of the change
            // given from it (`sum_kop − rm`): the legal limit is on the settlement, not on
            // the banknote.  A DELIBERATE difference from the reference program, which
            // caps the amount handed over (WebCheck DopNal, `StringXML.cs:812`).
            const CASH_CAP_KOP: i64 = 4_999_999;
            if cmd.command_type == CommandType::Sell {
                let mut cash_kop: i64 = 0;
                for p in payments.iter().filter(|p| p.type_code == "0") {
                    cash_kop = p
                        .sum_kop
                        .checked_sub(p.rm.unwrap_or(0))
                        .and_then(|settled| cash_kop.checked_add(settled))
                        .ok_or_else(|| ConvertError::ValueOverflow {
                            value: p.sum_kop.unsigned_abs(),
                            context: "the cash settled",
                        })?;
                }
                if cash_kop > CASH_CAP_KOP {
                    // Which legs are cash is a setting (the forms' class).
                    let refusal = ConvertError::CashCapExceeded {
                        cash_kop,
                        cap_kop: CASH_CAP_KOP,
                    };
                    refuse_unless_recorded(cmd, fiscal_number, main_pool, refusal).await?;
                }
            }

            // ── L5 G4 — UnderpaymentRefused (SELL Σpayments < what is owed) ────
            // SELL-only.  `stage_sign`'s later total cross-check stays as
            // defense-in-depth (L5 adds the earlier fail-closed gate).
            if let (CommandType::Sell, Some((owed_kop, paid_kop))) =
                (cmd.command_type, owed_and_paid)
            {
                if paid_kop < owed_kop {
                    return Err(ConvertError::UnderpaymentRefused {
                        goods_kop,
                        owed_kop,
                        paid_kop,
                    });
                }
            }
            if let Some(refusal) = change_refusal {
                // Which legs are cash is a setting (the forms' class).
                refuse_unless_recorded(cmd, fiscal_number, main_pool, refusal).await?;
            }

            // ── RETURN — pays back exactly what is returned ───────────────────
            // A refund gives no change: Σpayments ≠ owed is refused either way (below:
            // the reference program's err 13; above: it would sign Σ SM above the total
            // with no `RM`).  Only when ≥1 payment leg is declared, like G4.
            if let (CommandType::Return, Some((owed_kop, paid_kop))) =
                (cmd.command_type, owed_and_paid)
            {
                if paid_kop != owed_kop {
                    return Err(ConvertError::ReturnPaymentsMismatch {
                        goods_kop,
                        owed_kop,
                        paid_kop,
                    });
                }
            }

            // ── INV-21 guard — L1 cash-on-hand floor (pre-inbox, row-less) ─────
            // RETURN only: refuse if the cash leg exceeds current cash-on-hand.
            // SELL is excluded (cash in = always safe for this invariant).
            // Guard runs AFTER payment conversion so `type_code` is available.
            // Uses `main_pool` (invariant #1: no write-tx; pure pool read).
            if cmd.command_type == CommandType::Return {
                // Sum the cash legs of this RETURN (type_code == "0", D1 frozen).
                let return_cash_kop: i64 = payments
                    .iter()
                    .filter(|p| p.type_code == "0" && p.sum_kop > 0)
                    .map(|p| p.sum_kop)
                    .fold(0i64, |a, b| a.saturating_add(b));

                if return_cash_kop > 0 {
                    // Read cash-on-hand for the open shift.
                    let cash_on_hand_kop =
                        crate::services::cash_ledger::cash_on_hand_for_fn(main_pool, fiscal_number)
                            .await
                            .map_err(ConvertError::LedgerRead)?;
                    if cash_on_hand_kop < return_cash_kop {
                        let refusal = ConvertError::CashInsufficient {
                            cash_on_hand_kop,
                            return_cash_kop,
                        };
                        refuse_unless_recorded(cmd, fiscal_number, main_pool, refusal).await?;
                    }
                }
            }

            finalize(&CheckOut {
                items,
                payments,
                return_check_number,
            })
        }
        // RS-3 A1Z: the Z-class aggregation lives in `aggregate_z_payload`
        // (extracted so the write-path Z-builder reuses the SAME ledger
        // read + aggregation — one Z-conversion owner, no parallel
        // aggregator). This ingress arm stays the (currently sole, non-Z-only
        // dispatched) caller for parity until the dispatcher routes Z here.
        CommandType::ShiftClose | CommandType::ZReport => {
            aggregate_z_payload(main_pool, fiscal_number).await
        }
        // L3 — service cash-in (службове внесення) / cash-out (службова видача).
        // Amount from `payload.totals.sale_kopecks` (ServiceIn) /
        // `payload.totals.return_kopecks` (ServiceOut).
        // Name is the constant label used in the Z `<IO>` section.
        // Schema_version carries invariant #7.
        CommandType::ServiceIn | CommandType::ServiceOut => {
            let (amount_kop, name) = if cmd.command_type == CommandType::ServiceIn {
                (
                    cmd.payload.totals.sale_kopecks as i64,
                    "SERVICE_IN".to_string(),
                )
            } else {
                (
                    cmd.payload.totals.return_kopecks as i64,
                    "SERVICE_OUT".to_string(),
                )
            };

            // ── INV-21 guard-3b — ServiceOut over cash-on-hand is refused ──
            // Pre-inbox, row-less.  Mirrors guard-3a (RETURN cash leg).
            // Guard #1 (invariant #1): pure pool read outside any write-tx.
            if cmd.command_type == CommandType::ServiceOut && amount_kop > 0 {
                let cash_on_hand_kop =
                    crate::services::cash_ledger::cash_on_hand_for_fn(main_pool, fiscal_number)
                        .await
                        .map_err(ConvertError::LedgerRead)?;
                if cash_on_hand_kop < amount_kop {
                    let refusal = ConvertError::CashInsufficient {
                        cash_on_hand_kop,
                        return_cash_kop: amount_kop,
                    };
                    refuse_unless_recorded(cmd, fiscal_number, main_pool, refusal).await?;
                }
            }

            #[derive(serde::Serialize)]
            struct ServiceIoOut {
                schema_version: &'static str,
                amount_kop: i64,
                name: String,
            }
            finalize(&ServiceIoOut {
                schema_version: "1.0",
                amount_kop,
                name,
            })
        }
        // EPZ — видача готівки за ЕПЗ (cash advance against a card).  The
        // cash-out sum + card requisites ride on the SINGLE card payment leg
        // (`CanonicalPayment.acquirer_slip`).  DPS wire = compact `<C T='8'>`
        // (`stage_sign` builds it); NO tax on the good; the cash-out is a
        // LEDGER effect, not a `<payments>` cash line.
        CommandType::CashAdvanceEpz => {
            // Exactly one card payment leg carrying an acquirer_slip.
            let slip_legs: Vec<&super::dto::CanonicalPayment> = cmd
                .payload
                .payments
                .iter()
                .filter(|p| p.acquirer_slip.is_some())
                .collect();
            if cmd.payload.payments.len() != 1 || slip_legs.len() != 1 {
                return Err(ConvertError::EpzMalformedCardLeg {
                    count: cmd.payload.payments.len(),
                });
            }
            let slip = (slip_legs[0].acquirer_slip.as_ref()).expect("filtered to Some above");
            // paymentid ≥ 2 (card form only; errCode-94 analog).
            if slip.payment_form_index < 2 {
                return Err(ConvertError::EpzPaymentIdTooLow {
                    payment_form_index: slip.payment_form_index,
                });
            }
            let cmd = &with_written_texts(cmd, fiscal_number, main_pool).await?;
            let leg = &cmd.payload.payments[0];
            let slip = leg.acquirer_slip.as_ref().expect("the one leg, as above");
            // The register's form by which the card is charged: what a sale's payment by it is
            // asked. Its name goes into the document (INV-6: the full card requisites, not a
            // summary).
            let pm = payment_form_for(leg, cmd, fiscal_number, main_pool, secure_pool).await?;
            let sum_kop = to_i64(leg.amount_kopecks, "epz.amount_kopecks")?;

            // ── INV-21 guard-3c — EPZ over cash-on-hand is refused ──
            // Pre-inbox, row-less (WebCheck `ClassFiscal.cs:1385-1391`, errCode
            // 47).  Mirrors guard-3a (RETURN) / guard-3b (ServiceOut).
            // Invariant #1: pure pool read outside any write-tx.
            if sum_kop > 0 {
                let cash_on_hand_kop =
                    crate::services::cash_ledger::cash_on_hand_for_fn(main_pool, fiscal_number)
                        .await
                        .map_err(ConvertError::LedgerRead)?;
                if cash_on_hand_kop < sum_kop {
                    let refusal = ConvertError::CashInsufficient {
                        cash_on_hand_kop,
                        return_cash_kop: sum_kop,
                    };
                    refuse_unless_recorded(cmd, fiscal_number, main_pool, refusal).await?;
                }
            }

            #[derive(serde::Serialize)]
            struct EpzOut {
                schema_version: &'static str,
                sum_kop: i64,
                /// Fixed good code (`<P C='0'>`, WebCheck `code='0'`).
                code: String,
                /// Fixed cash-advance good label.
                name: String,
                /// Card payment-form index (`paymentid` ≥ 2 → `<M T='0'>`).
                paymentid: i64,
                /// Card payment-form display name (`<M NM=>`).
                pay_name: String,
                // Card / acquirer requisites (`<M PA..RRN>`).
                pa: String,
                pb: String,
                pc: String,
                pd: String,
                pe: String,
                psnm: String,
                rrn: String,
            }
            finalize(&EpzOut {
                schema_version: "1.0",
                sum_kop,
                code: "0".to_string(),
                name:
                    "ОПЕРАЦІЯ З ВИДАЧІ ГОТІВКОВИХ КОШТІВ ДЕРЖАТЕЛЮ ЕЛЕКТРОННОГО ПЛАТІЖНОГО ЗАСОБУ"
                        .to_string(),
                paymentid: pm.pay_index,
                pay_name: pm.name,
                // WebCheck EPZ `<L>`/`<M>` slip attrs (ClassFiscal.cs:1395-1396):
                //   PA=acquirer, PB=terminal, PC=op-type, PD=masked PAN,
                //   PE=approval code, PSNM=payment-system, RRN=reference.
                pa: slip.merchant_id.clone(),
                pb: slip.terminal_id.clone(),
                pc: slip.operation_type.clone(),
                pd: slip.pan.clone(),
                pe: slip.approval_code.clone(),
                psnm: slip.payment_system.clone(),
                rrn: slip.transaction_code.clone(),
            })
        }
        other => Err(ConvertError::NotSignable(other)),
    }
}

/// RS-3 A1Z — aggregate a GIVEN shift into a signer-ready `ZReportJson`
/// `ConvertedPayload` (payload_json + its sha256).
///
/// Aggregates the shift's issued (ACK / OFFLINE_LOCAL_ACK) SELL/RETURN
/// receipts from the ledger (`fiscal_documents`). Reads ONLY (no write-tx,
/// invariant #1). The returned `payload_sha256_canonical` is the hash of the
/// AGGREGATED body — distinct from the wire-intent hash the inbox carries
/// (D5 dual-hash).
///
/// Takes an EXPLICIT `shift_id` (review MEDIUM): the RS-3 write-path (A2) MUST
/// pass the SAME shift_id it already passed to `quiesce_shift_before_z`, so a
/// `current_shift_id` mutation between quiesce and aggregate can't make the Z
/// aggregate a DIFFERENT shift than the one it quiesced. Use this on the
/// write-path; [`aggregate_z_payload`] (which re-reads `current_shift_id`) is
/// for the ingest Z arm / utilities only.
/// The tax rows ONE issued receipt contributes to its shift's Z report: the Z derivation
/// itself (`derive_z_report_tax_summaries`) applied to that receipt alone, with the tax
/// configuration it was signed under. JSON array of the Z `tax_summaries` rows (`tx`,
/// `txpr`, `smi`/`smo` turnover, `txi`/`txo` tax, …). Read-only (the admin page's receipt
/// view); no write-tx, no network.
pub async fn receipt_tax_summaries_json(
    main_pool: &SqlitePool,
    doc_type: DocType,
    payload_json: &str,
    snapshot_id: Option<i64>,
) -> Result<String, ConvertError> {
    let mut snapshots: HashMap<i64, TaxResolutionSnapshot> = HashMap::new();
    if let Some(id) = snapshot_id {
        let snap = signing_config_snapshots::get_by_id(main_pool, id)
            .await
            .map_err(|e| ConvertError::SnapshotLoad {
                id,
                detail: e.to_string(),
            })?;
        snapshots.insert(id, snap);
    }
    let rows = derive_z_report_tax_summaries(
        &[(doc_type, payload_json.to_string(), snapshot_id)],
        &snapshots,
    )?;
    Ok(serde_json::to_string(&rows).unwrap_or_else(|_| "[]".to_string()))
}

pub async fn aggregate_z_payload_for_shift(
    main_pool: &SqlitePool,
    fiscal_number: &str,
    shift_id: ShiftId,
) -> Result<ConvertedPayload, ConvertError> {
    let receipts = fiscal_documents::list_shift_issued_receipts(main_pool, fiscal_number, shift_id)
        .await
        .map_err(ConvertError::LedgerRead)?;
    // Load each receipt's pinned tax snapshot once (dedup by id).  DB reads are
    // pool-bound, OUTSIDE any write-tx — the pure aggregators do no I/O
    // (invariant #1).
    let mut snapshots: HashMap<i64, TaxResolutionSnapshot> = HashMap::new();
    for (_, _, snap_id) in &receipts {
        if let Some(id) = snap_id {
            if !snapshots.contains_key(id) {
                let snap = signing_config_snapshots::get_by_id(main_pool, *id)
                    .await
                    .map_err(|e| ConvertError::SnapshotLoad {
                        id: *id,
                        detail: e.to_string(),
                    })?;
                snapshots.insert(*id, snap);
            }
        }
    }
    let tax_summaries = derive_z_report_tax_summaries(&receipts, &snapshots)?;
    // Payments reuse the pure payments-only aggregator; MOVE the payloads out
    // (no clone) now that the snapshot ids are consumed above.
    let two: Vec<(DocType, String)> = receipts.into_iter().map(|(d, p, _)| (d, p)).collect();
    let mut out = aggregate_zreport(&two)?;
    out.tax_summaries = tax_summaries;

    // L3 — aggregate service-in/out docs into Z `<IO>` rows.
    // Reads SERVICE_IN/OUT ACK docs for this shift, accumulates by name.
    // Invariant #1: pool-bound SELECT, no write-tx, no network.
    let (svc_in_kop, svc_out_kop) = crate::services::cash_ledger::aggregate_shift_service_io(
        main_pool,
        fiscal_number,
        shift_id,
    )
    .await
    .map_err(ConvertError::LedgerRead)?;
    // Only emit rows for non-zero totals (absent-when-empty, mirrors Python parity).
    if svc_in_kop > 0 {
        out.service_sums.push(ZReportServiceIoOut {
            name: "SERVICE_IN".to_string(),
            sum_in_kop: svc_in_kop,
            sum_out_kop: 0,
        });
    }
    if svc_out_kop > 0 {
        out.service_sums.push(ZReportServiceIoOut {
            name: "SERVICE_OUT".to_string(),
            sum_in_kop: 0,
            sum_out_kop: svc_out_kop,
        });
    }

    // EPZ — aggregate card-advance docs into the Z `<EPZ EPC EPCS='0' EPSM>`
    // section (STOP-S2).  Count the issued EPZ docs (EPC) + their total sum
    // (EPSM); EPCS is hardcoded 0 for byte-parity (WebCheck FormDate.cs:436).
    // Invariant #1: pool-bound SELECTs, no write-tx, no network.
    let epz_sum_kop =
        crate::services::cash_ledger::aggregate_shift_epz(main_pool, fiscal_number, shift_id)
            .await
            .map_err(ConvertError::LedgerRead)?;
    if epz_sum_kop > 0 {
        // bd PRRO_GATE-a6n: the EPC count MUST select the same turnover set as
        // `aggregate_shift_epz` above, or the Z `<EPZ>` count and sum disagree.
        // Both now go through the single `counted_in_turnover` predicate — the
        // count filters in Rust for the same reason the sum does (the predicate
        // reads three columns and reuses the `is_issued` SSOT; re-spelling it as
        // a SQL literal is the drift this change removes).
        let epz_rows: Vec<(String, Option<i64>, Option<String>)> = sqlx::query_as(
            "SELECT state, offline_fiscal_no, server_fiscal_no FROM fiscal_documents \
             WHERE fiscal_number = ? AND shift_id = ? \
               AND doc_type = 'CASH_ADVANCE_EPZ'",
        )
        .bind(fiscal_number)
        .bind(DbShiftId(shift_id))
        .fetch_all(main_pool)
        .await
        .map_err(ConvertError::LedgerRead)?;
        let epz_count: i64 = epz_rows
            .iter()
            .filter(|(state, ofn, sfn)| {
                fiscal_documents::counted_in_turnover(state, *ofn, sfn.as_deref())
            })
            .count() as i64;
        out.epz = Some(ZReportEpzOut {
            epc: epz_count,
            epcs: 0,
            epsm: epz_sum_kop,
        });
    }

    finalize(&out)
}

/// RS-3 A1Z — resolve the FN's open shift (`node_state.current_shift_id`) then
/// aggregate it. For the INGEST Z arm (no pre-resolved shift) + tests /
/// utilities. The write-path (A2) MUST use [`aggregate_z_payload_for_shift`]
/// with the quiesced shift_id instead, to avoid re-reading `current_shift_id`.
pub async fn aggregate_z_payload(
    main_pool: &SqlitePool,
    fiscal_number: &str,
) -> Result<ConvertedPayload, ConvertError> {
    let shift_id = node_state::get(main_pool, fiscal_number)
        .await
        .map_err(ConvertError::LedgerRead)?
        .and_then(|ns| ns.current_shift_id)
        .ok_or_else(|| ConvertError::NoOpenShiftForZReport {
            fiscal_number: fiscal_number.to_string(),
        })?;
    aggregate_z_payload_for_shift(main_pool, fiscal_number, shift_id).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::models::enums::DocType;
    use crate::services::write_path::stage_sign::{
        derive_wire_artifact_kind, validate_signer_payload_shape_for_testing,
    };

    fn line(
        article_code: Option<u64>,
        name: &str,
        price_kopecks: u64,
        quantity_milli: u64,
    ) -> FiscalLine {
        FiscalLine {
            name: name.to_string(),
            uktzed: None,
            quantity_milli,
            price_kopecks,
            tax_group_1: 1,
            tax_group_2: 0,
            article_code: article_code.map(ArticleCode::from),
            discount: None,
            excise_stamps: Vec::new(),
            barcode: None,
        }
    }

    /// The National Bank's table by the last two digits of the total, at every edge of its rows
    /// (resolution № 115): the rounded total is a whole or a half hryvnia, the nearest by it.
    #[test]
    fn the_table_rounds_by_the_last_two_digits() {
        for (goods_kop, rounded_kop) in [
            (100, 100),
            (101, 100),
            (124, 100),
            (125, 150),
            (149, 150),
            (150, 150),
            (151, 150),
            (174, 150),
            (175, 200),
            (199, 200),
            (24, 0),
            (25, 50),
        ] {
            assert_eq!(
                goods_kop + table_rounding_kop(goods_kop),
                rounded_kop,
                "{goods_kop}"
            );
        }
    }

    /// To 10 kopecks by the last digit of the total (resolution № 25, point 4): 1-4 down, 5-9 up.
    #[test]
    fn to_ten_kopecks_rounds_by_the_last_digit() {
        for (goods_kop, rounded_kop) in [
            (100, 100),
            (101, 100),
            (104, 100),
            (105, 110),
            (109, 110),
            (195, 200),
            (4, 0),
            (5, 10),
        ] {
            assert_eq!(
                goods_kop + ten_rounding_kop(goods_kop),
                rounded_kop,
                "{goods_kop}"
            );
        }
    }

    #[test]
    fn item_sum_kop_checked_and_no_silent_floor() {
        // 150.00 * 2.000 = 300.00 → 30000 kop.
        let ok = line(Some(7), "X", 15000, 2000);
        assert_eq!(item_sum_kop(&ok).unwrap(), 30000);

        // A fractional product is rounded half-up to the kopeck — not floored, not refused
        // (`tests/weighed_goods.rs` has the full table).  45.90 × 0.357 = 16.3863 → 16.39.
        assert_eq!(item_sum_kop(&line(Some(7), "X", 4590, 357)).unwrap(), 1639);
        // 0.01 × 0.500 = 0.005 → 0.01 (a floor would give 0).
        assert_eq!(item_sum_kop(&line(Some(7), "X", 1, 500)).unwrap(), 1);

        // Arithmetic that does not fit is an error, never a wrapped number.
        assert!(matches!(
            item_sum_kop(&line(Some(7), "X", u64::MAX, 2)),
            Err(ConvertError::ValueOverflow { .. })
        ));
    }

    /// Operator decision 2026-12-16: an excisable line's УКТ ЗЕД code is there when it is given and
    /// not blank — no shape is asked of it here.
    #[test]
    fn a_uktzed_code_is_present_when_given_and_not_blank() {
        let with = |code: Option<&str>| FiscalLine {
            uktzed: code.map(str::to_string),
            ..line(Some(7), "X", 100, 1000)
        };
        for absent in [None, Some(""), Some("   "), Some("\t")] {
            assert!(!has_uktzed(&with(absent)), "{absent:?}");
        }
        for present in ["2203001000", " 2203 ", "x"] {
            assert!(has_uktzed(&with(Some(present))), "{present:?}");
        }
    }

    /// Operator rulings 2026-12-16 — the excise stamp rule, both modes, in its order.
    #[test]
    fn excise_stamps_are_judged_by_one_rule_in_both_modes() {
        let stamped = |name: &str, quantity_milli: u64, stamps: &[&str]| FiscalLine {
            excise_stamps: stamps.iter().map(|s| s.to_string()).collect(),
            ..line(Some(7), name, 100, quantity_milli)
        };
        let code = |e: Option<ConvertError>| match e {
            None => "ok",
            Some(ConvertError::ExciseStampInvalid { .. }) => "invalid",
            Some(ConvertError::ExciseStampRepeated { .. }) => "repeated",
            Some(ConvertError::ExciseStampCountMismatch { .. }) => "count",
            Some(other) => panic!("{other:?}"),
        };
        let both = |goods: &[FiscalLine]| {
            (
                code(excise_stamp_refusal(goods, false)),
                code(excise_stamp_refusal(goods, true)),
            )
        };
        let (s1, s2, s3) = ("ABCD000001", "ABCD000002", "ABCD000003");
        // (by the portion, by whole bottles only)
        for (goods, expected) in [
            // Whole bottles only (a shop selling by the piece): a fractional quantity with stamps
            // is refused, whatever their number; by the portion it is not judged.
            (vec![stamped("a portion", 50, &[s1])], ("ok", "count")),
            (vec![stamped("1.5 l", 1500, &[s1])], ("ok", "count")),
            (vec![stamped("two 0.5 l", 1000, &[s1, s2])], ("ok", "count")),
            (vec![stamped("0.5 l", 500, &[s1, s2])], ("ok", "count")),
            (
                vec![stamped("a cocktail", 1000, &[s1, s2])],
                ("ok", "count"),
            ),
            // A whole quantity: as many stamps as units.
            (vec![stamped("two bottles", 2000, &[s1, s2])], ("ok", "ok")),
            (vec![stamped("one bottle", 1000, &[s1])], ("ok", "ok")),
            (vec![stamped("two bottles", 2000, &[s1])], ("ok", "count")),
            (
                vec![stamped("two bottles", 2000, &[s1, s2, s3])],
                ("ok", "count"),
            ),
            (vec![stamped("beer", 1500, &[])], ("ok", "ok")),
            // A stamp is given once per receipt, every register.
            (
                vec![stamped("1", 1000, &[s1]), stamped("2", 1000, &[s1])],
                ("repeated", "repeated"),
            ),
            (
                vec![
                    stamped("first portion", 50, &[s1]),
                    stamped("next", 50, &[]),
                ],
                ("ok", "count"),
            ),
            (
                vec![stamped("scan", 2000, &[s1, s1])],
                ("repeated", "repeated"),
            ),
            (
                vec![stamped("x", 1000, &["abcd123456"])],
                ("invalid", "invalid"),
            ),
            // The order over the receipt: invalid (last line) before repeated before count.
            (
                vec![
                    stamped("count", 2000, &[s3]),
                    stamped("twice", 2000, &[s1, s1]),
                    stamped("bad", 1000, &["ABCD 12345"]),
                ],
                ("invalid", "invalid"),
            ),
            (
                vec![
                    stamped("count", 2000, &[s3]),
                    stamped("twice", 2000, &[s1, s1]),
                ],
                ("repeated", "repeated"),
            ),
        ] {
            assert_eq!(both(&goods), expected, "{goods:?}");
        }
    }

    /// Operator ruling 2026-12-16 — the shape of an excise stamp: exactly 4 Latin capital letters
    /// and 6 digits, as given; each character class and the length both ways.
    #[test]
    fn an_excise_stamp_is_four_latin_capitals_and_six_digits_as_given() {
        for good in ["ABCD123456", "ZZZZ000000", "AAAA999999"] {
            assert!(excise_stamp_is_well_formed(good), "{good:?}");
        }
        for bad in [
            "",
            "abcd123456",  // lower case
            "ABCd123456",  // one lower-case letter
            "АBCD123456",  // a Cyrillic А
            "ABCD12345І",  // a Cyrillic І where a digit goes
            "ABC1123456",  // a digit where a letter goes
            "ABCDE23456",  // a letter where a digit goes
            "AB.D123456",  // punctuation
            "ABCD12345",   // 9 characters
            "ABCD1234567", // 11 characters
            "AB12345678",  // 2 letters and 8 digits
            "ABCD 12345",  // a space inside
            " ABCD123456", // a space around
            "ABCD123456 ",
            "ABCD123456\n",
        ] {
            assert!(!excise_stamp_is_well_formed(bad), "{bad:?}");
        }
        assert!(EXCISE_STAMP_SHAPE.contains("4 Latin letters and 6 digits"));
    }

    /// Operator decision 2026-12-16 — a code's heading: its first four characters once every
    /// whitespace character inside it is removed, when those four are digits.
    #[test]
    fn a_codes_heading_is_its_first_four_digits_without_any_whitespace() {
        for (code, heading) in [
            ("2208400000", Some("2208")),
            ("2208", Some("2208")),
            ("2208 40 00 00", Some("2208")),
            // Non-breaking spaces inside, as recorded production data carries them.
            ("22\u{a0}08\u{a0}40\u{a0}00", Some("2208")),
            // A narrow and a figure no-break space, a tab, around and inside.
            ("\u{202f}2 2\t0\u{2007}8 ", Some("2208")),
            (" 0402 ", Some("0402")),
            ("220", None),
            ("22 0", None),
            ("", None),
            ("   ", None),
            ("22O8", None),
            ("2.208", None),
            ("22\u{0660}8", None),
        ] {
            assert_eq!(uktzed_heading(Some(code)).as_deref(), heading, "{code:?}");
        }
        assert_eq!(uktzed_heading(None), None);
        assert!(EXCISE_LOOKING_HEADINGS.contains(&SPIRITS_HEADING));
    }

    /// Operator decision 2026-12-16 — each excise warning fires in its case and not in its
    /// neighbours'; one per (kind, heading) of a receipt, counted, the first line's name kept.
    #[test]
    fn the_excise_warnings_fire_in_their_cases_only() {
        use super::ExciseWarningKind::{
            ExciseLookingInOrdinaryGroup as W2, OrdinaryLookingInExciseGroup as W3,
            SpiritsWithoutStamp as W1,
        };
        let coded = |name: &str, code: Option<&str>, stamps: &[&str]| FiscalLine {
            uktzed: code.map(str::to_string),
            excise_stamps: stamps.iter().map(|s| s.to_string()).collect(),
            ..line(Some(7), name, 100, 1000)
        };
        let settings = |allowed, whole_units_only| excise_sale_settings::ExciseSaleSettings {
            allowed,
            whole_units_only,
        };
        let warning = |kind, heading: Option<&str>, item: &str, lines| ExciseWarning {
            kind,
            heading: heading.map(str::to_string),
            item_name: item.to_string(),
            lines,
        };
        let one = |l: FiscalLine, in_excise_group: bool, (allowed, whole): (bool, bool)| {
            excise_warnings(&[l], &[in_excise_group], settings(allowed, whole))
        };
        let stamp = ["ABCD000001"];

        // W1 — by whole bottles only, spirits without a stamp, whatever the group.
        assert_eq!(
            one(coded("v", Some("2208 40"), &[]), true, (true, true)),
            vec![warning(W1, Some("2208"), "v", 1)]
        );
        assert!(one(coded("v", Some("2208 40"), &[]), true, (true, false)).is_empty());
        assert!(one(coded("v", Some("2208 40"), &stamp), true, (true, true)).is_empty());
        assert!(one(coded("w", Some("2204 21"), &[]), true, (true, true)).is_empty());
        assert_eq!(
            one(coded("v", Some("2208"), &[]), false, (false, true)),
            vec![
                warning(W1, Some("2208"), "v", 1),
                warning(W2, Some("2208"), "v", 1)
            ],
            "W1 and W2 on one line"
        );

        // W2 — not allowed, a listed heading, no excise group.
        for heading in EXCISE_LOOKING_HEADINGS {
            assert_eq!(
                one(coded("b", Some(heading), &stamp), false, (false, false)),
                vec![warning(W2, Some(heading), "b", 1)],
                "{heading}"
            );
        }
        assert_eq!(
            one(
                coded("b", Some("2203\u{a0}00 10"), &[]),
                false,
                (false, false)
            ),
            vec![warning(W2, Some("2203"), "b", 1)]
        );
        assert!(one(coded("b", Some("2203"), &[]), false, (true, false)).is_empty());
        assert!(
            one(coded("b", Some("2203"), &[]), true, (false, false)).is_empty(),
            "an excise group there is refused, not warned"
        );
        assert!(one(coded("b", Some("220"), &[]), false, (false, false)).is_empty());
        assert!(one(coded("b", Some("1905"), &[]), false, (false, false)).is_empty());
        assert!(one(coded("b", None, &[]), false, (false, false)).is_empty());

        // W3 — an excise group, a given code with no listed heading.
        assert_eq!(
            one(coded("h", Some("1905 90"), &[]), true, (true, false)),
            vec![warning(W3, Some("1905"), "h", 1)]
        );
        assert_eq!(
            one(coded("h", Some("12"), &[]), true, (true, false)),
            vec![warning(W3, None, "h", 1)],
            "a code without four digits has no heading"
        );
        for heading in EXCISE_LOOKING_HEADINGS {
            assert!(
                one(coded("x", Some(heading), &stamp), true, (true, true)).is_empty(),
                "{heading}"
            );
        }
        assert!(one(coded("h", Some("  "), &[]), true, (true, false)).is_empty());
        assert!(one(coded("h", None, &[]), true, (true, false)).is_empty());
        assert!(one(coded("h", Some("1905"), &[]), false, (true, false)).is_empty());

        // One receipt: one warning per (kind, heading), its lines counted, the first name kept.
        let goods = [
            coded("v05", Some("2208 40"), &[]),
            coded("v10", Some("2208 60"), &[]),
            coded("gin", Some("2208 50"), &stamp),
            coded("beer", Some("2203"), &[]),
        ];
        assert_eq!(
            excise_warnings(&goods, &[false; 4], settings(false, true)),
            vec![
                warning(W1, Some("2208"), "v05", 2),
                warning(W2, Some("2203"), "beer", 1),
                warning(W2, Some("2208"), "v05", 3),
            ]
        );
    }

    #[test]
    fn item_missing_article_code_is_typed_error() {
        let l = line(None, "NoCode", 15000, 1000);
        assert!(matches!(
            convert_item(&l, false),
            Err(ConvertError::MissingItemCode { .. })
        ));
    }

    #[test]
    fn item_maps_code_quantity_tax_and_omits_zero_discount() {
        let l = line(Some(42), "Bread", 15000, 1000);
        let out = convert_item(&l, false).unwrap();
        assert_eq!(out.code, "42");
        assert_eq!(out.price_kop, 15000);
        assert_eq!(out.quantity_thousandths, 1000);
        assert_eq!(out.sum_kop, 15000);
        assert_eq!(out.tax_group_1, Some(1));
        // Single-tax receipt (no dual_tax_mode) → no secondary TX1.
        assert_eq!(out.tax_group_2, None, "single-tax must NOT emit TX1");
        assert!(
            out.adjustments.is_empty(),
            "absent discount → no adjustment"
        );
    }

    #[test]
    fn secondary_tax_is_fail_closed_three_way_matrix() {
        let mut l = line(Some(42), "Bread", 15000, 1000);

        // (1) dual active → emit raw secondary group (incl. 0).
        l.tax_group_2 = 3;
        assert_eq!(convert_item(&l, true).unwrap().tax_group_2, Some(3));
        l.tax_group_2 = 0;
        assert_eq!(convert_item(&l, true).unwrap().tax_group_2, Some(0));

        // (2) no dual + tg2 == 0 → omit TX1 (ordinary single-tax check).
        assert_eq!(convert_item(&l, false).unwrap().tax_group_2, None);

        // (3) no dual + tg2 != 0 → typed error (NOT silently dropped).
        l.tax_group_2 = 3;
        assert!(matches!(
            convert_item(&l, false),
            Err(ConvertError::SecondaryTaxRequiresDualTaxMode { tax_group_2: 3, .. })
        ));
    }

    #[test]
    fn item_nonzero_discount_maps_to_single_value_adjustment() {
        let mut l = line(Some(42), "Bread", 15000, 1000);
        l.discount = Some(super::super::dto::Discount {
            direction: DiscountDirection::Discount,
            name: "promo".to_string(),
            amount_kopecks: 500,
        });
        let out = convert_item(&l, false).unwrap();
        assert_eq!(out.adjustments.len(), 1);
        assert_eq!(out.adjustments[0].kind, "discount");
        assert_eq!(out.adjustments[0].sum, 500);
        assert_eq!(out.adjustments[0].mode, "value");

        // Markup → surcharge.
        l.discount = Some(super::super::dto::Discount {
            direction: DiscountDirection::Markup,
            name: "fee".to_string(),
            amount_kopecks: 300,
        });
        assert_eq!(
            convert_item(&l, false).unwrap().adjustments[0].kind,
            "surcharge"
        );

        // Zero-amount → omitted (no hash-noise).
        l.discount = Some(super::super::dto::Discount {
            direction: DiscountDirection::Discount,
            name: "zero".to_string(),
            amount_kopecks: 0,
        });
        assert!(convert_item(&l, false).unwrap().adjustments.is_empty());
    }

    #[test]
    fn payment_slot_indices_are_frozen() {
        assert_eq!(payment_slot(PaymentKind::Cash), Some((1, true)));
        assert_eq!(payment_slot(PaymentKind::Cashless1), Some((2, false)));
        assert_eq!(payment_slot(PaymentKind::Cashless2), Some((3, false)));
        assert_eq!(payment_slot(PaymentKind::Cashless3), Some((4, false)));
        assert_eq!(payment_slot(PaymentKind::Form), None);
    }

    /// A converted SELL CheckJson (items only, no payments) must parse
    /// through the signer's private `parse_payload` (deny_unknown_fields)
    /// via the test-support validator — proves shape parity end-to-end.
    #[test]
    fn converted_check_items_parse_through_signer() {
        let out = CheckOut {
            items: vec![convert_item(&line(Some(42), "Bread", 15000, 1000), false).unwrap()],
            payments: Vec::new(),
            return_check_number: None,
        };
        let conv = finalize(&out).unwrap();
        let kind = derive_wire_artifact_kind(DocType::Sell).unwrap();
        validate_signer_payload_shape_for_testing(kind, &conv.payload_json, Some(15000))
            .expect("converted CheckJson must parse through stage_sign");
    }

    #[test]
    fn zero_quantity_line_is_typed_error() {
        let l = line(Some(42), "Bread", 15000, 0);
        assert!(matches!(
            convert_item(&l, false),
            Err(ConvertError::ZeroQuantityLine { .. })
        ));
    }

    /// A maximal item (dual-tax secondary group + a discount adjustment +
    /// barcode/uktzed/excise_stamps) must ALSO parse through the signer —
    /// proves the rich optional fields + adjustment kind/mode strings
    /// match `parse_payload` under `deny_unknown_fields`, not just the
    /// minimal shape.
    #[test]
    fn maximal_item_parses_through_signer() {
        let mut l = line(Some(42), "Bread", 15000, 1000);
        l.tax_group_2 = 2;
        l.barcode = Some("4820000000001".to_string());
        l.uktzed = Some("1905310000".to_string());
        l.excise_stamps = vec!["AB1234567".to_string()];
        l.discount = Some(super::super::dto::Discount {
            direction: DiscountDirection::Discount,
            name: "promo".to_string(),
            amount_kopecks: 500,
        });
        let out = CheckOut {
            // dual_tax_active = true so the secondary TX1 is emitted.
            items: vec![convert_item(&l, true).unwrap()],
            payments: Vec::new(),
            return_check_number: None,
        };
        let conv = finalize(&out).unwrap();
        let kind = derive_wire_artifact_kind(DocType::Sell).unwrap();
        validate_signer_payload_shape_for_testing(kind, &conv.payload_json, Some(15000))
            .expect("maximal converted CheckJson must parse through stage_sign");
    }

    /// A converted ShiftOpen `{opening_sum_kop:0}` parses through the
    /// signer.
    #[test]
    fn converted_shift_open_parses_through_signer() {
        let conv = finalize(&ShiftOpenOut { opening_sum_kop: 0 }).unwrap();
        let kind = derive_wire_artifact_kind(DocType::ShiftOpen).unwrap();
        validate_signer_payload_shape_for_testing(kind, &conv.payload_json, None)
            .expect("converted ShiftOpenJson must parse through stage_sign");
        assert_eq!(conv.payload_json, r#"{"opening_sum_kop":0}"#);
    }

    // ─── piece-2b: aggregate_zreport (pure) ───────────────────────

    fn pay(name: &str, sum_kop: i64, type_code: &str) -> String {
        format!(r#"{{"name":"{name}","sum_kop":{sum_kop},"type_code":"{type_code}"}}"#)
    }
    fn stored_check(payments: &[String]) -> String {
        format!(r#"{{"items":[],"payments":[{}]}}"#, payments.join(","))
    }

    #[test]
    fn aggregate_groups_sell_in_return_out() {
        let receipts = vec![
            (DocType::Sell, stored_check(&[pay("Готівка", 10000, "0")])),
            (DocType::Return, stored_check(&[pay("Готівка", 3000, "0")])),
        ];
        let z = aggregate_zreport(&receipts).unwrap();
        assert_eq!(z.sell_count, 1);
        assert_eq!(z.return_count, 1);
        assert_eq!(z.payments.len(), 1);
        assert_eq!(z.payments[0].type_code, "0");
        assert_eq!(z.payments[0].name, "Готівка");
        assert_eq!(z.payments[0].sum_in_kop, 10000);
        assert_eq!(z.payments[0].sum_out_kop, 3000);
    }

    #[test]
    fn aggregate_distinct_names_same_type_code_split_into_two_rows() {
        let receipts = vec![(
            DocType::Sell,
            stored_check(&[pay("AcqA", 5000, "1"), pay("AcqB", 7000, "1")]),
        )];
        let z = aggregate_zreport(&receipts).unwrap();
        assert_eq!(
            z.payments.len(),
            2,
            "distinct names under one type_code → 2 rows"
        );
        // BTreeMap order: ("1","AcqA") before ("1","AcqB").
        assert_eq!(z.payments[0].name, "AcqA");
        assert_eq!(z.payments[1].name, "AcqB");
    }

    #[test]
    fn aggregate_accumulates_same_group_across_receipts() {
        let receipts = vec![
            (DocType::Sell, stored_check(&[pay("Готівка", 10000, "0")])),
            (DocType::Sell, stored_check(&[pay("Готівка", 2500, "0")])),
        ];
        let z = aggregate_zreport(&receipts).unwrap();
        assert_eq!(z.sell_count, 2);
        assert_eq!(z.payments.len(), 1);
        assert_eq!(z.payments[0].sum_in_kop, 12500);
        assert_eq!(z.payments[0].sum_out_kop, 0);
    }

    #[test]
    fn aggregate_empty_shift_is_zero_no_synthesized_rows() {
        let z = aggregate_zreport(&[]).unwrap();
        assert_eq!(z.sell_count, 0);
        assert_eq!(z.return_count, 0);
        assert!(
            z.payments.is_empty(),
            "no zero-valued payment rows synthesized"
        );
    }

    #[test]
    fn aggregate_malformed_stored_payload_is_typed_error() {
        let receipts = vec![(DocType::Sell, "{not json".to_string())];
        assert!(matches!(
            aggregate_zreport(&receipts),
            Err(ConvertError::Serialise(_))
        ));
    }

    #[test]
    fn aggregate_negative_stored_payment_sum_is_typed_error() {
        // Impossible on the normal pipeline (sum_kop maps from a u64) →
        // a negative stored sum signals ledger corruption; halt the Z.
        let receipts = vec![(DocType::Sell, stored_check(&[pay("Готівка", -5, "0")]))];
        assert!(matches!(
            aggregate_zreport(&receipts),
            Err(ConvertError::NegativeStoredPaymentSum { sum_kop: -5, .. })
        ));
    }

    #[test]
    fn aggregate_missing_payments_field_is_typed_error() {
        // A stored payload lacking the `payments` key (corrupt / wrong
        // shape) must HALT the Z, not be silently treated as zero
        // turnover (which would underreport). `payments` is required.
        let receipts = vec![(DocType::Sell, r#"{"items":[]}"#.to_string())];
        assert!(matches!(
            aggregate_zreport(&receipts),
            Err(ConvertError::Serialise(_))
        ));
    }

    #[test]
    fn aggregate_unexpected_doc_type_is_typed_error() {
        let receipts = vec![(DocType::ShiftOpen, stored_check(&[]))];
        assert!(matches!(
            aggregate_zreport(&receipts),
            Err(ConvertError::UnexpectedShiftReceiptDocType(
                DocType::ShiftOpen
            ))
        ));
    }

    /// The aggregated ZReportJson must parse through the signer's private
    /// `parse_payload` (deny_unknown_fields).
    #[test]
    fn aggregated_zreport_parses_through_signer() {
        let receipts = vec![
            (DocType::Sell, stored_check(&[pay("Готівка", 10000, "0")])),
            (DocType::Return, stored_check(&[pay("Готівка", 3000, "0")])),
        ];
        let conv = finalize(&aggregate_zreport(&receipts).unwrap()).unwrap();
        let kind = derive_wire_artifact_kind(DocType::ZReport).unwrap();
        validate_signer_payload_shape_for_testing(kind, &conv.payload_json, None)
            .expect("aggregated ZReportJson must parse through stage_sign");
    }
}
