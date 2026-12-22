//! Maria operations → the request the gateway's ingress accepts today
//! (`POST /v1/ingress/:source`, `rust/prro/src/runtime/ingress/dto.rs`).
//!
//! Pure: no I/O, no session state, and no input makes it panic.  The input is
//! what the device was sent — the frames of one receipt ([`receipt`]) or one
//! command on its own ([`command`]) — plus what only the caller knows: the
//! register, the cashier and the idempotency key ([`Envelope`]), how the
//! device's tax letters and payment forms map onto the gateway's ([`Maps`]),
//! and for a return the gateway's reference of the receipt returned.  The
//! output is a [`CanonicalCommand`] with full goods and payments and never
//! `raw_frames` (the gateway refuses those).
//!
//! Nothing is guessed.  A receipt or a command that cannot be said faithfully
//! in the gateway's terms is refused with a [`Refusal`] naming the frame, its
//! opcode and the field; an operation the gateway has no command for is
//! [`Translation::NotMirrored`] or [`Translation::Ignored`], with its opcode.
//!
//! # Commands
//!
//! | Maria | gateway |
//! |---|---|
//! | `PREP`, sale lines (`FICD` / `FISC`), `COMP` / `comp` | `SELL` |
//! | `BCHN`, `PREP`, return lines (`BFCD` / `BFIS`), `COMP` / `comp` | `RETURN`; `return_check_number` = the reference the caller gives |
//! | a receipt holding one `CSHG` and no line | `CASH_ADVANCE_EPZ` |
//! | `CAIO` `I` / `O` | `SERVICE_IN` (`totals.sale_kopecks`) / `SERVICE_OUT` (`totals.return_kopecks`) |
//! | `nrep` | `SHIFT_OPEN` |
//! | `NULL` (zero receipt) | `SHIFT_OPEN`, marked [`Mirrored::zero_receipt`] |
//! | `NREP` | `Z_REPORT` |
//! | `ZREP` | `X_REPORT` |
//! | `FIRN`, `IREN`, `FIRP`, `IREP` | not mirrored, `PERIOD_REPORT` |
//! | `NALG`, `NNAM` | not mirrored, `DEVICE_TAX_PROGRAMMING` |
//! | `SZKR`, `PZKR` | not mirrored, `CASH_ROUNDING` |
//! | a receipt frame on its own | not mirrored, `RECEIPT_FRAME_ALONE` |
//! | an opcode this crate does not know | not mirrored, `UNKNOWN_OPCODE` |
//! | session, queries, display, drawer, cutter, text documents, article and discount reports, settlement polling, device setup ([`IGNORED`]) | ignored |
//!
//! # A receipt
//!
//! | Maria | gateway |
//! |---|---|
//! | line name without its `digits#` prefix | `goods[].name` |
//! | the `digits#` prefix of the name (4, 6, 8 or 10 digits) | `goods[].uktzed` |
//! | quantity (pieces, or thousandths when divisible; `0` = one) | `goods[].quantity_milli` |
//! | price | `goods[].price_kopecks` |
//! | the line's tax letters in calculation order ([`tax_key`]: `"БА"` for a line `АБ` after `NLPR` `БА`, `"А"`, `""` for none) | `goods[].tax_group_1` through [`Maps::tax`]; `tax_group_2` is always 0 and `dual_tax_mode` is never sent: the gateway's group stands for the whole combination, its order included |
//! | article code | `goods[].article_code` |
//! | the line's own discount / markup | `goods[].discount` |
//! | `TGCD` | `goods[].barcode` |
//! | `ACLD` stamps | `goods[].excise_stamps` |
//! | one `mDIS` without tax letters | `discount` (the gateway spreads it over the lines) |
//! | `COMP` / `comp` payments, form by form | `payments[]` through [`Maps::payment`] |
//! | `PSDt` slip of a form | that payment's `acquirer_slip` |
//! | declared sale / return total | `totals.sale_kopecks` / `totals.return_kopecks` |
//! | `PREP` body | `department` |
//!
//! Refused (a [`RefusalReason`]): a cancelled or unclosed receipt; sale and
//! return lines, or a return reference on a sale, in one receipt; a line sum
//! that is not quantity × price; a tax added on top of the price; tax letters
//! outside `А`…`З` or not in the map; an `NLPR` that does not order exactly the
//! line's two taxes; a total, or payments, that do not add up; a payment form not in the map; a
//! slip with no payment of its form; any receipt adjustment other than one
//! `mDIS` without tax letters; a modifier that reaches no line; any frame of
//! the receipt that has no place here (`ARFI`, `ARBF`, `PCOD`, `GCPR`, `CVAL`,
//! `SZKR`, unknown opcodes).  Not carried, said in [`Mirrored::notes`]:
//! `FINF` long names, `FOPL` extended payment ids, the close's RRN, text after
//! a slip's known fields.  Goods groups (`GRBG` / `GREN`) carry no amount and
//! are dropped.

use std::collections::BTreeMap;

use crate::bridge::dto::{
    AcquirerSlip, CanonicalCommand, CanonicalPayment, CommandType, Discount, DiscountDirection,
    FiscalLine, PaymentKind, RawFrame, ReceiptDirection, ReceiptPayload, Totals,
};
use crate::protocol::commands::Command;
use crate::session::receipt::{
    parse_receipt, AdjustmentKind, CardSlip, Close, Issue, Line, OtherFrame, ParseErrorKind,
    Receipt, ReceiptAdjustment, TaxKind,
};

/// `schema_version` of every request (the gateway accepts exactly this).
pub const SCHEMA_VERSION: &str = "1.0";

/// Opcodes the device answers that are never mirrored, in this order: the
/// session (`CSIN` … `SVSL`), queries (`CONF` … `ARTD`), text documents
/// (`DBEG` … `CTXT`), article and discount reports (`ARTZ`, `DIZV`), drawer,
/// cutter, display and settlement polling (`KASS` … `TSES`), device setup
/// (`ARMO` … `DSTR`).
pub const IGNORED: [&str; 37] = [
    "CSIN", "SYNC", "UPAS", "SVSL", "CONF", "CONf", "GETD", "GLCN", "CCAS", "CFIS", "CNAL", "ARTD",
    "DBEG", "PRTX", "TEXT", "CTXT", "ARTZ", "DIZV", "KASS", "CUTR", "DISP", "DISp", "DIsp", "MDMD",
    "TSES", "ARMO", "DEPT", "HEAD", "BOTM", "BOTm", "NPDI", "ZDNM", "CTIM", "STFL", "BLFI", "NCDC",
    "DSTR",
];

// ── What the caller supplies ─────────────────────────────────────────────

/// Where a payment form of the device goes on the gateway.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaymentTarget {
    /// The gateway's form 1, `CASH`.
    Cash,
    /// Form 2, `CASHLESS_1`.
    Cashless1,
    /// Form 3, `CASHLESS_2`.
    Cashless2,
    /// Form 4, `CASHLESS_3`.
    Cashless3,
    /// Any form of the register by its number, 1..=99 (`FORM` + `form_index`).
    Form(u8),
}

impl PaymentTarget {
    /// `CASH`, `CASHLESS_1`, `CASHLESS_2`, `CASHLESS_3` or `FORM:n` (n = 1..=99).
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "CASH" => Some(Self::Cash),
            "CASHLESS_1" => Some(Self::Cashless1),
            "CASHLESS_2" => Some(Self::Cashless2),
            "CASHLESS_3" => Some(Self::Cashless3),
            _ => {
                let digits = text.strip_prefix("FORM:")?;
                if digits.is_empty()
                    || digits.len() > 2
                    || !digits.bytes().all(|b| b.is_ascii_digit())
                {
                    return None;
                }
                let form = digits.parse::<u8>().ok()?;
                (form >= 1).then_some(Self::Form(form))
            }
        }
    }

    /// The number of the gateway's payment form: 1 cash, 2..=4 the three named
    /// non-cash forms, or the number given.
    #[must_use]
    pub fn form_index(self) -> u8 {
        match self {
            Self::Cash => 1,
            Self::Cashless1 => 2,
            Self::Cashless2 => 3,
            Self::Cashless3 => 4,
            Self::Form(form) => form,
        }
    }

    fn payment(self, amount_kopecks: u64, acquirer_slip: Option<AcquirerSlip>) -> CanonicalPayment {
        let (kind, form_index) = match self {
            Self::Cash => (PaymentKind::Cash, None),
            Self::Cashless1 => (PaymentKind::Cashless1, None),
            Self::Cashless2 => (PaymentKind::Cashless2, None),
            Self::Cashless3 => (PaymentKind::Cashless3, None),
            Self::Form(form) => (PaymentKind::Form, Some(form)),
        };
        CanonicalPayment {
            kind,
            amount_kopecks,
            form_index,
            acquirer_slip,
        }
    }
}

/// How the device's tax letters and payment forms map onto the gateway's.
/// Nothing has a default: what is not in a map is refused.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Maps {
    /// The tax letters of a line in calculation order ([`tax_key`]) — `"А"`,
    /// `"БА"` (Б first, then А), `""` for none — → the gateway's tax group
    /// number (`tax_group_1`).  `"АБ"` is another key than `"БА"`.
    pub tax: BTreeMap<String, u8>,
    /// The device's payment form (0 = cash, 1..=19) → the gateway's form.
    pub payment: BTreeMap<u8, PaymentTarget>,
}

/// The request's identity, which the frames do not carry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Envelope<'a> {
    /// The gateway's register.
    pub fiscal_number: &'a str,
    /// The cashier as the gateway knows them.
    pub cashier_id: &'a str,
    /// The request's idempotency key.
    pub idempotency_key: &'a str,
}

impl Envelope<'_> {
    fn command(
        self,
        command_type: CommandType,
        department: Option<String>,
        return_check_number: Option<String>,
        payload: ReceiptPayload,
    ) -> CanonicalCommand {
        CanonicalCommand {
            schema_version: SCHEMA_VERSION.to_string(),
            fiscal_number: self.fiscal_number.to_string(),
            command_type,
            idempotency_key: self.idempotency_key.to_string(),
            cashier_id: Some(self.cashier_id.to_string()),
            department,
            return_check_number,
            payload,
        }
    }
}

// ── What comes out ───────────────────────────────────────────────────────

/// A request to send.
#[derive(Debug, Clone, PartialEq)]
pub struct Mirrored {
    /// The request body.
    pub command: CanonicalCommand,
    /// What of the Maria operation the request does not carry, in words (no
    /// receipt content).
    pub notes: Vec<String>,
    /// `NULL`, a zero receipt: it opens the device's shift only when none is
    /// open, so a gateway that answers "shift already open" agrees with it.
    pub zero_receipt: bool,
}

/// What a command on its own becomes.
#[derive(Debug, Clone, PartialEq)]
pub enum Translation {
    /// Send this.
    Mirror(Box<Mirrored>),
    /// A fiscal operation the gateway has no command for; `code` says which.
    NotMirrored {
        /// The opcode.
        opcode: String,
        /// Why, as a stable code.
        code: &'static str,
    },
    /// No fiscal meaning.
    Ignored {
        /// The opcode.
        opcode: String,
    },
}

/// The part an opcode plays, for cutting a stream of commands into operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpcodeClass {
    /// `PREP`: opens a receipt.
    ReceiptOpen,
    /// `BCHN`: names the receipt a return refers to, before its `PREP`.
    ReturnReference,
    /// A line, a modifier, a slip, an adjustment, `FOPL` … — only inside a receipt.
    ReceiptContent,
    /// `COMP` / `comp`.
    ReceiptClose,
    /// `CANC`.
    ReceiptCancel,
    /// A query, the display, a keep-alive or a text line: never mirrored and
    /// harmless anywhere, also between the frames of an open receipt.
    Status,
    /// Anything else: a command on its own, see [`command`].
    Other,
}

/// The class of `opcode` (the first four characters of a frame).
#[must_use]
pub fn opcode_class(opcode: &str) -> OpcodeClass {
    match opcode {
        "PREP" => OpcodeClass::ReceiptOpen,
        "BCHN" => OpcodeClass::ReturnReference,
        "COMP" | "comp" => OpcodeClass::ReceiptClose,
        "CANC" => OpcodeClass::ReceiptCancel,
        "FICD" | "BFCD" | "FISC" | "BFIS" | "ARFI" | "ARBF" | "NLPR" | "ACLD" | "FINF" | "TGCD"
        | "GRBG" | "GREN" | "PSDt" | "CSHG" | "FOPL" | "mDIS" | "SERT" | "mSRT" | "BONS"
        | "mBNS" | "CLCR" | "mCLC" | "AVNS" | "mAVN" | "BAAR" | "BAAV" | "PCOD" | "GCPR"
        | "CVAL" => OpcodeClass::ReceiptContent,
        "CONF" | "CONf" | "GETD" | "GLCN" | "CCAS" | "CFIS" | "CNAL" | "ARTD" | "SYNC" | "DISP"
        | "DISp" | "DIsp" | "MDMD" | "TSES" | "CTXT" | "TEXT" => OpcodeClass::Status,
        _ => OpcodeClass::Other,
    }
}

/// Why a receipt or a command was not translated: the frame (its index in the
/// frames given; 0 for a command on its own), its opcode, the field.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("frame {frame_index} ({opcode}), field {field}: {reason}")]
pub struct Refusal {
    /// Index of the frame.
    pub frame_index: usize,
    /// Its opcode.
    pub opcode: String,
    /// The field.
    pub field: &'static str,
    /// What is wrong.
    pub reason: RefusalReason,
}

/// What is wrong; [`RefusalReason::code`] is a stable code without content.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RefusalReason {
    /// The receipt parser refused the frame.
    #[error("the frame does not parse: {0}")]
    Parse(ParseErrorKind),
    /// `CANC`.
    #[error("the receipt was cancelled")]
    Cancelled,
    /// Neither a close nor a cancel.
    #[error("the receipt has no close")]
    NotClosed,
    /// No line (and no cash withdrawal).
    #[error("the receipt has no line")]
    NoLines,
    /// Sale and return lines or adjustments in one receipt.
    #[error("sale and return in one receipt")]
    MixedDirections,
    /// A return reference (`BCHN`, or one given by the caller) on a sale.
    #[error("a return reference on a sale")]
    ReferenceOnSale,
    /// A second `BCHN`.
    #[error("a second return reference")]
    SecondReference,
    /// The line sum is not round(quantity × price).
    #[error("line sum {declared} is not quantity × price = {computed}")]
    LineSum {
        /// On the wire.
        declared: u64,
        /// Computed.
        computed: u64,
    },
    /// A tax letter outside `А`…`З`.
    #[error("tax letter {0:?} is not one of А…З")]
    UnknownTaxLetter(char),
    /// Mode 0: a tax slot holding another group's letter.
    #[error("a tax slot holds the letter {0:?} of another group")]
    TaxSlotMismatch(char),
    /// More than two taxes on a line.
    #[error("{0} tax groups on one line")]
    TooManyTaxGroups(usize),
    /// Mode 0: a tax added on top of the price or taken off it.
    #[error("a tax not included in the price")]
    TaxNotIncluded,
    /// The line's tax letters, in calculation order, are not in [`Maps::tax`].
    #[error("tax letters {0:?} (in calculation order) are not in the tax map")]
    TaxLettersNotMapped(String),
    /// `NLPR` does not order exactly the line's two taxes: it names a letter
    /// the line does not carry, or the line has fewer than two.
    #[error("NLPR orders the taxes {order:?}, the line names {line:?}")]
    CalcOrder {
        /// `NLPR`'s order.
        order: String,
        /// The line's letters.
        line: String,
    },
    /// An excise stamp runs past its frame.
    #[error("an excise stamp announced {declared} characters, the frame has {available}")]
    StampOverrun {
        /// Announced.
        declared: usize,
        /// There.
        available: usize,
    },
    /// A declared total that the lines and adjustments do not make.
    #[error("declared {declared}, the lines and adjustments make {computed}")]
    TotalMismatch {
        /// In the close.
        declared: u64,
        /// Computed.
        computed: i128,
    },
    /// Payments that do not cover what is due, or non-cash above it.
    #[error("due {due}, paid {cash} in cash and {non_cash} otherwise")]
    PaymentMismatch {
        /// Due.
        due: u64,
        /// Cash.
        cash: u64,
        /// Non-cash.
        non_cash: u64,
    },
    /// Something due and nothing paid.
    #[error("{due} due and nothing paid")]
    NoPayment {
        /// Due.
        due: u64,
    },
    /// A payment form not in [`Maps::payment`].
    #[error("payment form {0} is not in the payment map")]
    PaymentFormNotMapped(u8),
    /// A payment form outside 0..=19.
    #[error("payment form {0} is out of range")]
    PaymentFormOutOfRange(u8),
    /// A card slip for a form the close does not pay.
    #[error("a card slip for payment form {0}, which the close does not pay")]
    SlipWithoutPayment(u8),
    /// A second card slip for one form.
    #[error("a second card slip for payment form {0}")]
    SecondSlip(u8),
    /// A receipt adjustment other than a discount (`mDIS`).
    #[error("a receipt adjustment other than a discount")]
    AdjustmentNotMirrored,
    /// A receipt discount limited to tax letters.
    #[error("a receipt discount limited to tax letters")]
    AdjustmentByTaxGroup,
    /// More than one receipt adjustment.
    #[error("more than one receipt adjustment")]
    SecondAdjustment,
    /// A modifier that reached no line.
    #[error("a modifier that reached no line")]
    UnattachedModifier,
    /// A frame that has no place in a mirrored receipt.
    #[error("a frame with no place in a mirrored receipt")]
    UnhandledFrame,
    /// A cash withdrawal (`CSHG`) receipt of a shape not mirrored.
    #[error("a cash-withdrawal receipt of a shape not mirrored: {0}")]
    CashWithdrawalShape(&'static str),
    /// A command whose parameters do not parse.
    #[error("the parameters do not parse")]
    BadParameters,
}

impl RefusalReason {
    /// A stable code, for counts and journals: it carries no receipt content.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::Parse(_) => "PARSE",
            Self::Cancelled => "CANCELLED",
            Self::NotClosed => "NOT_CLOSED",
            Self::NoLines => "NO_LINES",
            Self::MixedDirections => "MIXED_DIRECTIONS",
            Self::ReferenceOnSale => "REFERENCE_ON_SALE",
            Self::SecondReference => "SECOND_REFERENCE",
            Self::LineSum { .. } => "LINE_SUM",
            Self::UnknownTaxLetter(_) => "UNKNOWN_TAX_LETTER",
            Self::TaxSlotMismatch(_) => "TAX_SLOT_MISMATCH",
            Self::TooManyTaxGroups(_) => "TOO_MANY_TAX_GROUPS",
            Self::TaxNotIncluded => "TAX_NOT_INCLUDED",
            Self::TaxLettersNotMapped(_) => "TAX_LETTERS_NOT_MAPPED",
            Self::CalcOrder { .. } => "CALC_ORDER",
            Self::StampOverrun { .. } => "STAMP_OVERRUN",
            Self::TotalMismatch { .. } => "TOTAL_MISMATCH",
            Self::PaymentMismatch { .. } => "PAYMENT_MISMATCH",
            Self::NoPayment { .. } => "NO_PAYMENT",
            Self::PaymentFormNotMapped(_) => "PAYMENT_FORM_NOT_MAPPED",
            Self::PaymentFormOutOfRange(_) => "PAYMENT_FORM_OUT_OF_RANGE",
            Self::SlipWithoutPayment(_) => "SLIP_WITHOUT_PAYMENT",
            Self::SecondSlip(_) => "SECOND_SLIP",
            Self::AdjustmentNotMirrored => "RECEIPT_ADJUSTMENT_NOT_MIRRORED",
            Self::AdjustmentByTaxGroup => "RECEIPT_DISCOUNT_BY_TAX_GROUP",
            Self::SecondAdjustment => "SECOND_RECEIPT_ADJUSTMENT",
            Self::UnattachedModifier => "UNATTACHED_MODIFIER",
            Self::UnhandledFrame => "UNHANDLED_FRAME",
            Self::CashWithdrawalShape(_) => "CASH_WITHDRAWAL_SHAPE",
            Self::BadParameters => "BAD_PARAMETERS",
        }
    }
}

// ── A command on its own ─────────────────────────────────────────────────

/// A command that is not part of a receipt, as the frame's text gives it
/// (opcode and parameters).
///
/// # Errors
///
/// A [`Refusal`] (frame 0, field `parameters`) for a `CAIO` whose parameters
/// do not parse.
pub fn command(text: &str, envelope: Envelope<'_>) -> Result<Translation, Refusal> {
    let opcode: String = text.chars().take(4).collect();
    let code = match opcode.as_str() {
        "FIRN" | "IREN" | "FIRP" | "IREP" => Some("PERIOD_REPORT"),
        "NALG" | "NNAM" => Some("DEVICE_TAX_PROGRAMMING"),
        "SZKR" | "PZKR" => Some("CASH_ROUNDING"),
        known if IGNORED.contains(&known) => return Ok(Translation::Ignored { opcode }),
        receipt_frame if opcode_class(receipt_frame) != OpcodeClass::Other => {
            Some("RECEIPT_FRAME_ALONE")
        }
        _ => None,
    };
    if let Some(code) = code {
        return Ok(Translation::NotMirrored { opcode, code });
    }
    let (command_type, totals, zero_receipt) = match Command::parse_text(text) {
        Command::Caioi { sum_kopecks, .. } => (
            CommandType::ServiceIn,
            Totals {
                sale_kopecks: sum_kopecks,
                return_kopecks: 0,
            },
            false,
        ),
        Command::Caioo { sum_kopecks, .. } => (
            CommandType::ServiceOut,
            Totals {
                sale_kopecks: 0,
                return_kopecks: sum_kopecks,
            },
            false,
        ),
        Command::NrepLowercase => (CommandType::ShiftOpen, Totals::default(), false),
        Command::Null => (CommandType::ShiftOpen, Totals::default(), true),
        Command::Nrep => (CommandType::ZReport, Totals::default(), false),
        Command::Zrep => (CommandType::XReport, Totals::default(), false),
        Command::InvalidParams { .. } if opcode == "CAIO" => {
            return Err(Refusal {
                frame_index: 0,
                opcode,
                field: "parameters",
                reason: RefusalReason::BadParameters,
            });
        }
        _ => {
            return Ok(Translation::NotMirrored {
                opcode,
                code: "UNKNOWN_OPCODE",
            })
        }
    };
    let payload = ReceiptPayload {
        totals,
        ..ReceiptPayload::default()
    };
    Ok(Translation::Mirror(Box::new(Mirrored {
        command: envelope.command(command_type, None, None, payload),
        notes: Vec::new(),
        zero_receipt,
    })))
}

// ── A receipt ────────────────────────────────────────────────────────────

/// One receipt, from its frames in arrival order (`BCHN`, `PREP`, lines and
/// their modifiers, adjustments, slips, `FOPL`, the close) — the frames the
/// device accepted, nothing it refused.
///
/// `return_reference` is the gateway's reference of the receipt a return
/// names (the caller turns the device's check number of `BCHN` into it);
/// `None` sends a return without one.
///
/// # Errors
///
/// A [`Refusal`] naming the frame, its opcode and the field: see the module
/// documentation for the cases.
pub fn receipt(
    frames: &[RawFrame],
    return_reference: Option<&str>,
    maps: &Maps,
    envelope: Envelope<'_>,
) -> Result<Mirrored, Refusal> {
    let parsed = parse_receipt(frames).map_err(|e| Refusal {
        frame_index: e.frame_index,
        opcode: e.opcode,
        field: e.field,
        reason: RefusalReason::Parse(e.kind),
    })?;
    let at = At { frames };
    if parsed.cancelled {
        let index = at.first("CANC").unwrap_or(0);
        return Err(at.refuse(index, "opcode", RefusalReason::Cancelled));
    }
    let Some(close) = &parsed.close else {
        let last = frames.len().saturating_sub(1);
        return Err(at.refuse(last, "close", RefusalReason::NotClosed));
    };
    let withdrawal = !parsed.cash_withdrawals.is_empty();
    for issue in parsed.check() {
        if let Some((index, field, reason)) = issue_refusal(&issue, close, withdrawal) {
            return Err(at.refuse(index, field, reason));
        }
    }
    if let Some(other) = parsed
        .other
        .iter()
        .find(|other| !harmless(other, close, frames))
    {
        return Err(at.refuse(other.frame_index, "opcode", RefusalReason::UnhandledFrame));
    }
    if withdrawal {
        cash_advance(&parsed, close, maps, envelope, at)
    } else {
        sale_or_return(&parsed, close, return_reference, maps, envelope, at)
    }
}

/// The frames, for naming one in a refusal.
#[derive(Clone, Copy)]
struct At<'a> {
    frames: &'a [RawFrame],
}

impl At<'_> {
    fn refuse(self, frame_index: usize, field: &'static str, reason: RefusalReason) -> Refusal {
        Refusal {
            frame_index,
            opcode: self
                .frames
                .get(frame_index)
                .map_or_else(String::new, |frame| frame.opcode.clone()),
            field,
            reason,
        }
    }

    fn nth(self, opcode: &str, n: usize) -> Option<usize> {
        self.frames
            .iter()
            .enumerate()
            .filter(|(_, frame)| frame.opcode == opcode)
            .nth(n)
            .map(|(index, _)| index)
    }

    fn first(self, opcode: &str) -> Option<usize> {
        self.nth(opcode, 0)
    }
}

/// The issue of [`Receipt::check`] that refuses the receipt, as (frame,
/// field, reason).  A zero line sum is left to the gateway to judge; the
/// totals of a cash-withdrawal receipt are judged by [`cash_advance`].
fn issue_refusal(
    issue: &Issue,
    close: &Close,
    withdrawal: bool,
) -> Option<(usize, &'static str, RefusalReason)> {
    if withdrawal
        && matches!(
            issue,
            Issue::TotalMismatch { .. } | Issue::PaymentMismatch { .. } | Issue::NoPayment { .. }
        )
    {
        return None;
    }
    let refusal = match *issue {
        Issue::ZeroLineSum { .. } => return None,
        Issue::LineSumMismatch {
            frame_index,
            declared,
            computed,
        } => (
            frame_index,
            "sum",
            RefusalReason::LineSum { declared, computed },
        ),
        Issue::UnknownTaxLetter {
            frame_index,
            letter,
        } => (
            frame_index,
            "tax_group",
            RefusalReason::UnknownTaxLetter(letter),
        ),
        Issue::TaxSlotMismatch {
            frame_index,
            letter,
            ..
        } => (
            frame_index,
            "tax_param",
            RefusalReason::TaxSlotMismatch(letter),
        ),
        Issue::TooManyTaxGroups { frame_index, count } => (
            frame_index,
            "tax_param",
            RefusalReason::TooManyTaxGroups(count),
        ),
        Issue::StampOverrun {
            frame_index,
            declared,
            available,
        } => (
            frame_index,
            "stamp",
            RefusalReason::StampOverrun {
                declared,
                available,
            },
        ),
        Issue::TotalMismatch {
            direction,
            declared,
            computed,
        } => (
            close.frame_index,
            match direction {
                ReceiptDirection::Sale => "sale_total",
                ReceiptDirection::Return => "return_total",
            },
            RefusalReason::TotalMismatch { declared, computed },
        ),
        Issue::PaymentMismatch {
            due,
            cash,
            non_cash,
        } => (
            close.frame_index,
            "payments",
            RefusalReason::PaymentMismatch {
                due,
                cash,
                non_cash,
            },
        ),
        Issue::NoPayment { due } => (
            close.frame_index,
            "payments",
            RefusalReason::NoPayment { due },
        ),
        Issue::PaymentFormOutOfRange { frame_index, form } => (
            frame_index,
            "payment_form",
            RefusalReason::PaymentFormOutOfRange(form),
        ),
        Issue::NotClosed => (close.frame_index, "close", RefusalReason::NotClosed),
        Issue::UnattachedModifier { frame_index, .. } => {
            (frame_index, "modifier", RefusalReason::UnattachedModifier)
        }
    };
    Some(refusal)
}

/// A frame the parser kept aside that changes nothing the gateway is sent:
/// a text line, the slip-support probe, a repeat of the close.
fn harmless(other: &OtherFrame, close: &Close, frames: &[RawFrame]) -> bool {
    match other.opcode.as_str() {
        "CTXT" | "TEXT" => true,
        "PSDt" => other.body.is_empty(),
        "COMP" | "comp" => frames
            .get(close.frame_index)
            .is_some_and(|first| first.opcode == other.opcode && first.body == other.body),
        _ => false,
    }
}

fn sale_or_return(
    parsed: &Receipt,
    close: &Close,
    return_reference: Option<&str>,
    maps: &Maps,
    envelope: Envelope<'_>,
    at: At<'_>,
) -> Result<Mirrored, Refusal> {
    let Some(first) = parsed.lines.first() else {
        return Err(at.refuse(close.frame_index, "lines", RefusalReason::NoLines));
    };
    let direction = first.direction;
    if let Some(line) = parsed.lines.iter().find(|line| line.direction != direction) {
        return Err(at.refuse(
            line.frame_index,
            "direction",
            RefusalReason::MixedDirections,
        ));
    }
    if let Some(adjustment) = parsed
        .adjustments
        .iter()
        .find(|adjustment| adjustment.direction != direction)
    {
        return Err(at.refuse(
            adjustment.frame_index,
            "direction",
            RefusalReason::MixedDirections,
        ));
    }
    let mut notes = Vec::new();
    let return_check_number =
        reference(parsed, close, direction, return_reference, &mut notes, at)?;
    let mut goods = Vec::with_capacity(parsed.lines.len());
    for line in &parsed.lines {
        goods.push(goods_line(line, maps, &mut notes, at)?);
    }
    let discount = match parsed.adjustments.as_slice() {
        [] => None,
        [adjustment] => Some(receipt_discount(adjustment, at)?),
        [_, second, ..] => {
            return Err(at.refuse(
                second.frame_index,
                "opcode",
                RefusalReason::SecondAdjustment,
            ))
        }
    };
    let payments = payments(parsed, close, maps, &mut notes, at)?;
    let (command_type, totals) = match direction {
        ReceiptDirection::Sale => (
            CommandType::Sell,
            Totals {
                sale_kopecks: close.sale_total,
                return_kopecks: 0,
            },
        ),
        ReceiptDirection::Return => (
            CommandType::Return,
            Totals {
                sale_kopecks: 0,
                return_kopecks: close.return_total,
            },
        ),
    };
    let department = parsed
        .department
        .clone()
        .filter(|department| !department.is_empty());
    let payload = ReceiptPayload {
        direction,
        goods,
        payments,
        dual_tax_mode: None,
        totals,
        discount,
        raw_frames: Vec::new(),
    };
    Ok(Mirrored {
        command: envelope.command(command_type, department, return_check_number, payload),
        notes,
        zero_receipt: false,
    })
}

/// The reference a return goes with; a sale has none.
fn reference(
    parsed: &Receipt,
    close: &Close,
    direction: ReceiptDirection,
    return_reference: Option<&str>,
    notes: &mut Vec<String>,
    at: At<'_>,
) -> Result<Option<String>, Refusal> {
    match direction {
        ReceiptDirection::Sale => {
            if parsed.return_refs.is_empty() && return_reference.is_none() {
                Ok(None)
            } else {
                let index = at.first("BCHN").unwrap_or(close.frame_index);
                Err(at.refuse(index, "return_reference", RefusalReason::ReferenceOnSale))
            }
        }
        ReceiptDirection::Return => {
            if let Some(second) = at.nth("BCHN", 1) {
                return Err(at.refuse(second, "return_reference", RefusalReason::SecondReference));
            }
            if return_reference.is_none() && !parsed.return_refs.is_empty() {
                notes.push(
                    "the receipt the return names (BCHN) has no reference on the gateway: sent without one"
                        .to_string(),
                );
            }
            Ok(return_reference.map(str::to_string))
        }
    }
}

/// The key of a line in [`Maps::tax`]: its tax letters in calculation order —
/// as its `NLPR` gives them, or as the line gives them when it has none.
///
/// # Errors
///
/// [`RefusalReason::CalcOrder`] when the `NLPR` does not order exactly the
/// line's two taxes.
pub fn tax_key(line: &Line) -> Result<String, RefusalReason> {
    let letters: String = line.taxes.iter().map(|tax| tax.as_char()).collect();
    let Some(order) = &line.calc_order else {
        return Ok(letters);
    };
    let (first, second) = (order.first.as_char(), order.second.as_char());
    let ordered = String::from_iter([first, second]);
    if ordered == letters || String::from_iter([second, first]) == letters {
        Ok(ordered)
    } else {
        Err(RefusalReason::CalcOrder {
            order: ordered,
            line: letters,
        })
    }
}

fn goods_line(
    line: &Line,
    maps: &Maps,
    notes: &mut Vec<String>,
    at: At<'_>,
) -> Result<FiscalLine, Refusal> {
    if line
        .tax_params
        .iter()
        .any(|param| param.kind != TaxKind::Included)
    {
        return Err(at.refuse(line.frame_index, "tax_kind", RefusalReason::TaxNotIncluded));
    }
    let key = tax_key(line).map_err(|reason| {
        let index = line
            .calc_order
            .as_ref()
            .map_or(line.frame_index, |order| order.frame_index);
        at.refuse(index, "tax_order", reason)
    })?;
    let Some(&tax_group_1) = maps.tax.get(&key) else {
        return Err(at.refuse(
            line.frame_index,
            "tax_group",
            RefusalReason::TaxLettersNotMapped(key),
        ));
    };
    if line.long_name.is_some() {
        notes.push(format!(
            "frame {}: the line's long name (FINF) is not carried",
            line.frame_index
        ));
    }
    Ok(FiscalLine {
        name: line.goods_name.clone(),
        uktzed: line.uktzed.clone(),
        quantity_milli: line.quantity.thousandths(),
        price_kopecks: line.price,
        tax_group_1,
        tax_group_2: 0,
        article_code: Some(u64::from(line.article)),
        discount: line.adjustment.as_ref().map(|adjustment| Discount {
            direction: adjustment.kind,
            name: adjustment.name.clone(),
            amount_kopecks: adjustment.amount,
        }),
        excise_stamps: line
            .excise_stamps
            .iter()
            .map(|stamp| stamp.text.clone())
            .collect(),
        barcode: line.barcode.clone().filter(|barcode| !barcode.is_empty()),
    })
}

fn receipt_discount(adjustment: &ReceiptAdjustment, at: At<'_>) -> Result<Discount, Refusal> {
    if adjustment.kind != AdjustmentKind::Discount {
        return Err(at.refuse(
            adjustment.frame_index,
            "opcode",
            RefusalReason::AdjustmentNotMirrored,
        ));
    }
    if !adjustment.taxes.is_empty() {
        return Err(at.refuse(
            adjustment.frame_index,
            "tax_group",
            RefusalReason::AdjustmentByTaxGroup,
        ));
    }
    Ok(Discount {
        direction: DiscountDirection::Discount,
        name: adjustment.description.trim_end_matches(' ').to_string(),
        amount_kopecks: adjustment.amount,
    })
}

fn target(maps: &Maps, form: u8, close: &Close, at: At<'_>) -> Result<PaymentTarget, Refusal> {
    maps.payment.get(&form).copied().ok_or_else(|| {
        at.refuse(
            close.frame_index,
            "payment_form",
            RefusalReason::PaymentFormNotMapped(form),
        )
    })
}

fn payments(
    parsed: &Receipt,
    close: &Close,
    maps: &Maps,
    notes: &mut Vec<String>,
    at: At<'_>,
) -> Result<Vec<CanonicalPayment>, Refusal> {
    let mut legs: Vec<(u8, PaymentTarget, u64)> = Vec::with_capacity(close.payments.len());
    for payment in &close.payments {
        let target = target(maps, payment.form, close, at)?;
        if let Some(id) = payment.extended_id {
            notes.push(format!(
                "payment form {}: its extended payment id {id} (FOPL) is not carried",
                payment.form
            ));
        }
        legs.push((payment.form, target, payment.amount));
    }
    let mut slips: BTreeMap<u8, AcquirerSlip> = BTreeMap::new();
    for slip in &parsed.slips {
        let Some(&(_, target, _)) = legs.iter().find(|(form, _, _)| *form == slip.payment_form)
        else {
            return Err(at.refuse(
                slip.frame_index,
                "payment_form",
                RefusalReason::SlipWithoutPayment(slip.payment_form),
            ));
        };
        if slips.contains_key(&slip.payment_form) {
            return Err(at.refuse(
                slip.frame_index,
                "payment_form",
                RefusalReason::SecondSlip(slip.payment_form),
            ));
        }
        if !slip.rest.is_empty() {
            notes.push(format!(
                "frame {}: text after the card slip's known fields is not carried",
                slip.frame_index
            ));
        }
        slips.insert(slip.payment_form, acquirer_slip(slip, target.form_index()));
    }
    if close.rrn.is_some() {
        notes.push("the close's RRN is not carried".to_string());
    }
    Ok(legs
        .into_iter()
        .map(|(form, target, amount)| target.payment(amount, slips.remove(&form)))
        .collect())
}

fn acquirer_slip(slip: &CardSlip, payment_form_index: u8) -> AcquirerSlip {
    AcquirerSlip {
        payment_form_index,
        merchant_id: slip.merchant_id.clone(),
        terminal_id: slip.terminal_id.clone(),
        operation_type: slip.operation_type.clone(),
        pan: slip.pan.clone(),
        approval_code: slip.approval_code.clone(),
        payment_system: slip.payment_system.clone(),
        transaction_code: slip.transaction_code.clone(),
        fee_kopecks: slip.fee,
        cashier_signature_placeholder: slip.cashier_signature != 0,
        cardholder_signature_placeholder: slip.cardholder_signature != 0,
    }
}

/// A receipt that is a cash withdrawal by card (`CSHG`) → `CASH_ADVANCE_EPZ`:
/// one `CSHG`, nothing else in the receipt, and a close paying exactly the sum
/// handed out on one non-cash form.
fn cash_advance(
    parsed: &Receipt,
    close: &Close,
    maps: &Maps,
    envelope: Envelope<'_>,
    at: At<'_>,
) -> Result<Mirrored, Refusal> {
    let shape = |index: usize, field: &'static str, what: &'static str| {
        at.refuse(index, field, RefusalReason::CashWithdrawalShape(what))
    };
    let withdrawal = match parsed.cash_withdrawals.as_slice() {
        [one] => one,
        [_, second, ..] => {
            return Err(shape(second.frame_index, "opcode", "more than one CSHG"));
        }
        [] => return Err(shape(close.frame_index, "opcode", "no CSHG")),
    };
    if let Some(line) = parsed.lines.first() {
        return Err(shape(
            line.frame_index,
            "opcode",
            "goods lines beside a CSHG",
        ));
    }
    if let Some(adjustment) = parsed.adjustments.first() {
        return Err(shape(
            adjustment.frame_index,
            "opcode",
            "a receipt adjustment beside a CSHG",
        ));
    }
    if let Some(slip) = parsed.slips.first() {
        return Err(shape(
            slip.frame_index,
            "opcode",
            "a card slip beside a CSHG",
        ));
    }
    if let Some(index) = at.first("BCHN") {
        return Err(shape(
            index,
            "return_reference",
            "a return reference on a CSHG",
        ));
    }
    let [payment] = close.payments.as_slice() else {
        return Err(shape(
            close.frame_index,
            "payments",
            "not exactly one payment",
        ));
    };
    let target = target(maps, payment.form, close, at)?;
    if target.form_index() < 2 {
        return Err(shape(
            close.frame_index,
            "payment_form",
            "paid on the gateway's cash form",
        ));
    }
    if payment.amount != withdrawal.amount {
        return Err(shape(
            close.frame_index,
            "payments",
            "the payment is not the sum handed out",
        ));
    }
    let slip = AcquirerSlip {
        payment_form_index: target.form_index(),
        merchant_id: withdrawal.acquirer.clone(),
        terminal_id: withdrawal.terminal_id.clone(),
        operation_type: String::new(),
        pan: withdrawal.card_number.clone(),
        approval_code: withdrawal.auth_code.clone(),
        payment_system: withdrawal.payment_system.clone(),
        transaction_code: withdrawal.rrn.clone(),
        fee_kopecks: withdrawal.fee,
        cashier_signature_placeholder: withdrawal.cashier_signature != 0,
        cardholder_signature_placeholder: withdrawal.cardholder_signature != 0,
    };
    let payload = ReceiptPayload {
        payments: vec![target.payment(withdrawal.amount, Some(slip))],
        ..ReceiptPayload::default()
    };
    Ok(Mirrored {
        command: envelope.command(CommandType::CashAdvanceEpz, None, None, payload),
        notes: vec!["CSHG carries no operation type: sent empty".to_string()],
        zero_receipt: false,
    })
}
