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
//! | `PRAV`, `AVLS`, `CAVL`, `PRBA` | not mirrored, `ADVANCE_RECEIPT_NOT_SUPPORTED` |
//! | `PPRE`, `PSPR`, `PRPR`, `PSUM` | not mirrored, `TRANSFER_RECEIPT_NOT_SUPPORTED` |
//! | `NALG`, `NNAM` | not mirrored, `DEVICE_TAX_PROGRAMMING` |
//! | `SZKR`, `PZKR` with a number | not mirrored, `CASH_ROUNDING`; what they allow is followed by [`CashRounding`] |
//! | a receipt frame on its own | not mirrored, `RECEIPT_FRAME_ALONE` |
//! | an opcode this crate does not know | not mirrored, `UNKNOWN_OPCODE` |
//! | printing, display, drawer, cutter, queries, settlement, the login, device setup ([`opcodes::ignored`]) | ignored |
//!
//! Every name and its class: [`opcodes::TABLE`].
//!
//! # A receipt
//!
//! | Maria | gateway |
//! |---|---|
//! | line name without its `digits#` prefix, then a space and the line's `FINF` text; at most [`LINE_NAME_MAX`] characters | `goods[].name` |
//! | the `digits#` prefix of the name (4, 6, 8 or 10 digits) | `goods[].uktzed` |
//! | quantity (pieces, or thousandths when divisible; `0` = one) | `goods[].quantity_milli` |
//! | price | `goods[].price_kopecks` |
//! | the line's tax letters in calculation order ([`tax_key`]: `"БА"` for a line `АБ` after `NLPR` `БА`, `"А"`, `""` for none) | `goods[].tax_group_1` through [`Maps::tax`]; `tax_group_2` is always 0 and `dual_tax_mode` is never sent: the gateway's group stands for the whole combination, its order included |
//! | article code | `goods[].article_code` |
//! | the line's own discount / markup | `goods[].discount` |
//! | `TGCD` | `goods[].barcode` |
//! | `ACLD` stamps | `goods[].excise_stamps` |
//! | receipt adjustments without tax letters, netted into one | `discount` (the gateway spreads it over the lines) |
//! | a receipt adjustment with tax letters | `goods[].discount` of the lines with those letters, in any order |
//! | `COMP` / `comp` payments, form by form | `payments[]` through [`Maps::payment`] |
//! | `PSDt` slip of a form | that payment's `acquirer_slip` |
//! | declared sale / return total | `totals.sale_kopecks` / `totals.return_kopecks` |
//! | `PREP` body | `department` |
//!
//! A line of article mode 0 (`FISC` / `BFIS`) gives the same request as the
//! same line of mode 2 (`FICD` / `BFCD`).  On the wire it differs in the
//! article code (four characters, at most 35 999), the quantity (five digits)
//! and the taxes: one slot per group with the kind and the RATE.  The kind is
//! checked (only a tax inside the price is translated); the rate is not — what
//! rate the gateway's group has is not known here.
//!
//! # Receipt adjustments
//!
//! All eleven commands go by one rule.  The names that begin with `m`, and
//! `BAAR`, take their sum off the receipt; the others add it.  The device puts
//! the signed sum into the receipt's total and into the turnover of the tax
//! letters given with it:
//!
//! - no letters: every such adjustment of the receipt is netted into one
//!   receipt `discount` (or markup); a net of nothing sends none;
//! - letters: the sum is put on the lines with the same letters, whatever
//!   their calculation order (an adjustment cannot say one; not seen on a real
//!   device), in proportion to what each line comes to (its own discount taken
//!   into account), by the largest remainder — the kopecks add up exactly, the
//!   earlier line wins a tie.  A line's own discount is netted with it.
//!
//! The name sent is the first one's: its description, or a fixed word for its
//! kind.  A note says which adjustments the receipt had.
//!
//! # Cash rounding
//!
//! The request has no field for a rounding.  While the device was allowed to
//! round the cash ([`CashRounding`], [`receipt_rounded`]), cash above the total
//! by no more than the largest rounding is sent as it is — the gateway takes
//! the difference for change — and marked [`Mirrored::cash_rounded`]; cash
//! below it, or any such difference on a return, is refused (`CASH_ROUNDED`):
//! the gateway would take it for an underpayment.
//!
//! # Refused, not carried
//!
//! Refused (a [`RefusalReason`]): a cancelled or unclosed receipt; sale and
//! return lines, or a return reference on a sale, in one receipt; a line sum
//! that is not quantity × price; a tax added on top of the price; tax letters
//! outside `А`…`З` or not in the map; an `NLPR` that does not order exactly the
//! line's two taxes; a total, or payments, that do not add up; a payment form not in the map; a
//! slip with no payment of its form; an adjustment whose tax letters no line
//! has, or that takes off more than those lines come to; a modifier that
//! reaches no line; what the gateway has no document for (programmed articles,
//! advance and transfer receipts), each with its code; any other frame that
//! has no place here (`CVAL`, unknown opcodes).  Not carried, said in
//! [`Mirrored::notes`]: `FOPL` extended payment ids, the close's RRN, text
//! after a slip's known fields, and the frames of no fiscal meaning (goods
//! groups, free text, barcodes, `SZKR` …) by their names.

use std::collections::BTreeMap;

use crate::bridge::dto::{
    AcquirerSlip, CanonicalCommand, CanonicalPayment, CommandType, Discount, DiscountDirection,
    FiscalLine, PaymentKind, RawFrame, ReceiptDirection, ReceiptPayload, Totals,
};
use crate::protocol::commands::Command;
use crate::session::opcodes::{self, Class};
use crate::session::receipt::{
    parse_receipt, AdjustmentKind, CardSlip, Close, Issue, Line, OtherFrame, ParseErrorKind,
    Receipt, ReceiptAdjustment, TaxKind, LINE_NAME_MAX,
};

/// `schema_version` of every request (the gateway accepts exactly this).
pub const SCHEMA_VERSION: &str = "1.0";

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

/// Whether the device may round the cash paid, and by how much: `SZKR1` /
/// `SZKR0` allow and forbid it, `PZKR` + 3 digits is the largest rounding (the
/// device answers a bare `PZKR` with the same text).  Both hold until changed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CashRounding {
    allowed: bool,
    most: Option<u64>,
}

impl CashRounding {
    /// The largest rounding `PZKR`'s three digits can say.  Taken when the
    /// device was never told, nor asked, its own: a difference is then rather
    /// taken for a rounding than missed.
    const WIDEST: u64 = 999;

    /// Follow a command the device accepted, or a data frame it answered;
    /// anything but `SZKR` and `PZKR` changes nothing.
    pub fn follow(&mut self, text: &str) {
        match (opcodes::name_of(text), text.get(4..)) {
            ("SZKR", Some("1")) => self.allowed = true,
            ("SZKR", Some("0")) => self.allowed = false,
            ("PZKR", Some(digits)) => {
                if let Ok(most) = digits.trim().parse() {
                    self.most = Some(most);
                }
            }
            _ => {}
        }
    }

    /// The largest rounding allowed, in kopecks; `None` while rounding is
    /// forbidden.
    #[must_use]
    pub fn limit(self) -> Option<u64> {
        self.allowed.then(|| self.most.unwrap_or(Self::WIDEST))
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
    /// The cash is above the total by an amount the device may have rounded it
    /// by ([`receipt_rounded`]): the gateway takes it for change, and equal
    /// totals do not show that the two agree.
    pub cash_rounded: bool,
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

/// The part an opcode plays, for cutting a stream of commands into operations:
/// [`opcodes::Class`], as coarse as the cutting needs it.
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
    /// Of no fiscal meaning ([`opcodes::ignored`]): never mirrored and harmless
    /// anywhere, also between the frames of an open receipt.
    Status,
    /// Anything else: a command on its own, see [`command`].
    Other,
}

/// The class of `opcode` (the first four characters of a frame).
#[must_use]
pub fn opcode_class(opcode: &str) -> OpcodeClass {
    let Some(group) = opcodes::find(opcode) else {
        return OpcodeClass::Other;
    };
    match group.class {
        Class::ReceiptOpen => OpcodeClass::ReceiptOpen,
        Class::ReturnReference => OpcodeClass::ReturnReference,
        Class::Close => OpcodeClass::ReceiptClose,
        Class::Cancel => OpcodeClass::ReceiptCancel,
        Class::Line | Class::LineAttribute | Class::Adjustment | Class::PaymentDetail => {
            OpcodeClass::ReceiptContent
        }
        Class::NonFiscal | Class::Read | Class::Session | Class::Setup
            if group.refused.is_none() =>
        {
            OpcodeClass::Status
        }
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
    /// The cash differs from the total by an amount the device may round by,
    /// and the gateway has no field for it.
    #[error("due {due}, paid {paid}: the cash is rounded")]
    CashRounded {
        /// Due.
        due: u64,
        /// Paid, cash and otherwise.
        paid: u64,
    },
    /// A receipt adjustment on tax letters that no line has (in whatever
    /// order), or only lines that come to nothing.
    #[error("no line of the receipt has the tax letters {0:?} of the adjustment")]
    AdjustmentGroupHasNoLines(String),
    /// A receipt adjustment that takes off more than its lines come to.
    #[error("an adjustment takes {amount} off lines that come to {lines}")]
    AdjustmentExceedsGroup {
        /// The adjustment.
        amount: u64,
        /// The lines with its tax letters.
        lines: i128,
    },
    /// The gateway has no command and no document for this; the code says for
    /// what ([`opcodes::Group::refused`]).
    #[error("the gateway has nothing for it: {0}")]
    NotSupported(&'static str),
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
            Self::CashRounded { .. } => "CASH_ROUNDED",
            Self::AdjustmentGroupHasNoLines(_) => "ADJUSTMENT_GROUP_HAS_NO_LINES",
            Self::AdjustmentExceedsGroup { .. } => "ADJUSTMENT_EXCEEDS_GROUP",
            Self::NotSupported(code) => code,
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
    let opcode = opcodes::name_of(text).to_string();
    if opcodes::ignored(text) {
        return Ok(Translation::Ignored { opcode });
    }
    let refused = opcodes::find(&opcode).and_then(|group| group.refused);
    let code = refused
        .or_else(|| (opcode_class(&opcode) != OpcodeClass::Other).then_some("RECEIPT_FRAME_ALONE"));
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
        cash_rounded: false,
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
    receipt_rounded(frames, return_reference, maps, envelope, None)
}

/// [`receipt`] on a device allowed to round the cash by at most
/// `rounding_limit` kopecks when it closed the receipt ([`CashRounding::limit`];
/// `None`: not allowed).
///
/// # Errors
///
/// As [`receipt`], and [`RefusalReason::CashRounded`].
pub fn receipt_rounded(
    frames: &[RawFrame],
    return_reference: Option<&str>,
    maps: &Maps,
    envelope: Envelope<'_>,
    rounding_limit: Option<u64>,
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
    // What the gateway has no document for, before the sums: they are not
    // those of a sale.
    for other in parsed.other.iter().filter(|other| !skipped(&other.opcode)) {
        if let Some(code) = opcodes::find(&other.opcode).and_then(|group| group.refused) {
            return Err(at.refuse(
                other.frame_index,
                "opcode",
                RefusalReason::NotSupported(code),
            ));
        }
    }
    let withdrawal = !parsed.cash_withdrawals.is_empty();
    let rounded = rounded_cash(close, rounding_limit);
    for issue in parsed.check() {
        if let Some((index, field, reason)) = issue_refusal(&issue, close, withdrawal) {
            let reason = match (reason, rounded) {
                (RefusalReason::PaymentMismatch { due, .. }, Some(paid)) if paid < due => {
                    RefusalReason::CashRounded { due, paid }
                }
                (reason, _) => reason,
            };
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
    let mut mirrored = if withdrawal {
        cash_advance(&parsed, close, maps, envelope, at)?
    } else {
        let mut mirrored = sale_or_return(&parsed, close, return_reference, maps, envelope, at)?;
        if let Some(paid) = rounded {
            if mirrored.command.command_type == CommandType::Return {
                let due = close.sale_total.abs_diff(close.return_total);
                let reason = RefusalReason::CashRounded { due, paid };
                return Err(at.refuse(close.frame_index, "payments", reason));
            }
            mirrored.cash_rounded = true;
        }
        mirrored
    };
    let mut names: Vec<&str> = Vec::new();
    for frame in frames.iter().filter(|frame| skipped(&frame.opcode)) {
        if !names.contains(&frame.opcode.as_str()) {
            names.push(&frame.opcode);
        }
    }
    if !names.is_empty() {
        mirrored.notes.push(format!(
            "no part of what is sent (nothing fiscal in them): {}",
            names.join(", ")
        ));
    }
    Ok(mirrored)
}

/// Frames that may stand in a receipt and change nothing of it: those of no
/// fiscal meaning, and the settings of the cash rounding.
fn skipped(opcode: &str) -> bool {
    matches!(opcode, "SZKR" | "PZKR") || opcodes::ignored(opcode)
}

/// What was paid, when cash took part and it differs from what is due by no
/// more than `limit`.
fn rounded_cash(close: &Close, limit: Option<u64>) -> Option<u64> {
    let due = close.sale_total.abs_diff(close.return_total);
    let paid = close
        .payments
        .iter()
        .fold(0u64, |paid, payment| paid.saturating_add(payment.amount));
    let cash = close
        .payments
        .iter()
        .any(|payment| payment.is_cash() && payment.amount > 0);
    let difference = paid.abs_diff(due);
    (cash && difference > 0 && difference <= limit?).then_some(paid)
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
/// one [`skipped`], the slip-support probe, a repeat of the close.
fn harmless(other: &OtherFrame, close: &Close, frames: &[RawFrame]) -> bool {
    match other.opcode.as_str() {
        "PSDt" => other.body.is_empty(),
        "COMP" | "comp" => frames
            .get(close.frame_index)
            .is_some_and(|first| first.opcode == other.opcode && first.body == other.body),
        opcode => skipped(opcode),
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
    let discount = adjust(parsed, &mut goods, &mut notes, at)?;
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
        cash_rounded: false,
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
    let (name, cut) = full_name(line);
    if cut {
        notes.push(format!(
            "frame {}: the name with its extra name (FINF) is cut to {LINE_NAME_MAX} characters",
            line.frame_index
        ));
    }
    Ok(FiscalLine {
        name,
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

/// The line's name with its extra name (`FINF`) after it, and whether it had to
/// be cut to the longest name a line itself can carry.
fn full_name(line: &Line) -> (String, bool) {
    let extra = line.long_name.as_deref().map_or("", str::trim);
    if extra.is_empty() {
        return (line.goods_name.clone(), false);
    }
    let whole = format!("{} {extra}", line.goods_name);
    let kept: String = whole.trim_start().chars().take(LINE_NAME_MAX).collect();
    let cut = kept.len() < whole.trim_start().len();
    (kept.trim_end().to_string(), cut)
}

/// Discounts and markups added up: the first name, the signed sum (below zero:
/// off the total).
#[derive(Debug, Clone, Default)]
struct Netted {
    name: String,
    sum: i128,
}

impl Netted {
    fn add(&mut self, sum: i128, name: &str) {
        if self.name.is_empty() {
            self.name = name.to_string();
        }
        self.sum += sum;
    }

    /// `None` when nothing is left.
    fn discount(self) -> Option<Discount> {
        let direction = if self.sum < 0 {
            DiscountDirection::Discount
        } else {
            DiscountDirection::Markup
        };
        let amount_kopecks = u64::try_from(self.sum.unsigned_abs()).unwrap_or(u64::MAX);
        (amount_kopecks > 0).then_some(Discount {
            direction,
            name: self.name,
            amount_kopecks,
        })
    }
}

/// What a kind of adjustment is called: (in a note, on the receipt when the
/// device was given no description).
fn adjustment_words(kind: AdjustmentKind) -> (&'static str, &'static str) {
    match kind {
        AdjustmentKind::Discount => ("discount", "Знижка"),
        AdjustmentKind::GiftCertificate => ("gift certificate", "Подарунковий сертифікат"),
        AdjustmentKind::Bonus => ("bonuses", "Бонуси"),
        AdjustmentKind::ClubCard => ("club card", "Клубна картка"),
        AdjustmentKind::Advance => ("advance", "Аванс"),
        AdjustmentKind::GoodsReceived => ("advance refund: goods received", "Аванс"),
        AdjustmentKind::AdvanceRefund => ("advance refund", "Аванс"),
    }
}

/// The receipt's adjustments (see the module documentation): those on tax
/// letters go into the discounts of `goods` (one per line of `parsed`), the
/// others are returned as the receipt's own.
fn adjust(
    parsed: &Receipt,
    goods: &mut [FiscalLine],
    notes: &mut Vec<String>,
    at: At<'_>,
) -> Result<Option<Discount>, Refusal> {
    if parsed.adjustments.is_empty() {
        return Ok(None);
    }
    let mut on_receipt = Netted::default();
    let mut on_lines: Vec<Option<Netted>> = vec![None; parsed.lines.len()];
    // What each line comes to, the adjustments so far included.
    let mut sums: Vec<i128> = parsed.lines.iter().map(Line::net).collect();
    let mut said: Vec<String> = Vec::new();
    for adjustment in &parsed.adjustments {
        let letters: String = adjustment.taxes.iter().map(|tax| tax.as_char()).collect();
        let (kind, word) = adjustment_words(adjustment.kind);
        said.push(if letters.is_empty() {
            format!("{} ({kind})", adjustment.opcode)
        } else {
            format!("{} ({kind}, on tax letters {letters})", adjustment.opcode)
        });
        if adjustment.amount == 0 {
            continue;
        }
        let name = match adjustment.description.trim() {
            "" => word,
            description => description,
        };
        if letters.is_empty() {
            on_receipt.add(adjustment.signed_amount(), name);
            continue;
        }
        for (index, share) in line_shares(parsed, &sums, adjustment, &letters, at)? {
            sums[index] += share;
            on_lines[index]
                .get_or_insert_with(|| own_discount(&parsed.lines[index]))
                .add(share, name);
        }
    }
    notes.push(format!(
        "the receipt had adjustments on the device: {}",
        said.join(", ")
    ));
    for (line, netted) in goods.iter_mut().zip(on_lines) {
        if let Some(netted) = netted {
            line.discount = netted.discount();
        }
    }
    Ok(on_receipt.discount())
}

/// The line's own discount or markup, to net others with.
fn own_discount(line: &Line) -> Netted {
    line.adjustment
        .as_ref()
        .filter(|own| own.amount > 0)
        .map_or_else(Netted::default, |own| Netted {
            name: own.name.clone(),
            sum: line.net() - i128::from(line.sum),
        })
}

/// Whether two groups of tax letters are the same letters, in whatever order.
fn same_letters(one: &str, other: &str) -> bool {
    let sorted = |letters: &str| {
        let mut letters: Vec<char> = letters.chars().collect();
        letters.sort_unstable();
        letters
    };
    sorted(one) == sorted(other)
}

/// An adjustment on tax letters, spread over the lines with those letters in
/// proportion to what they come to (`sums`), by the largest remainder: (line,
/// signed share), the shares adding up to the adjustment.
fn line_shares(
    parsed: &Receipt,
    sums: &[i128],
    adjustment: &ReceiptAdjustment,
    letters: &str,
    at: At<'_>,
) -> Result<Vec<(usize, i128)>, Refusal> {
    let lines: Vec<(usize, i128)> = parsed
        .lines
        .iter()
        .zip(sums)
        .enumerate()
        .filter(|(_, (line, sum))| {
            **sum > 0 && tax_key(line).is_ok_and(|key| same_letters(&key, letters))
        })
        .map(|(index, (_, sum))| (index, *sum))
        .collect();
    let total: i128 = lines.iter().map(|(_, sum)| sum).sum();
    if total == 0 {
        return Err(at.refuse(
            adjustment.frame_index,
            "tax_group",
            RefusalReason::AdjustmentGroupHasNoLines(letters.to_string()),
        ));
    }
    let amount = i128::from(adjustment.amount);
    if adjustment.negative && amount > total {
        return Err(at.refuse(
            adjustment.frame_index,
            "amount",
            RefusalReason::AdjustmentExceedsGroup {
                amount: adjustment.amount,
                lines: total,
            },
        ));
    }
    let mut shares: Vec<(usize, i128)> = lines
        .iter()
        .map(|(index, sum)| (*index, amount * sum / total))
        .collect();
    let left = amount - shares.iter().map(|(_, share)| share).sum::<i128>();
    // Fewer kopecks are left than there are lines; the sort is stable, so the
    // earlier line wins a tie.
    let mut order: Vec<usize> = (0..lines.len()).collect();
    order.sort_by_key(|&position| std::cmp::Reverse(amount * lines[position].1 % total));
    for &position in order
        .iter()
        .take(usize::try_from(left).unwrap_or(usize::MAX))
    {
        shares[position].1 += 1;
    }
    if adjustment.negative {
        for (_, share) in &mut shares {
            *share = -*share;
        }
    }
    Ok(shares)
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
    // `comp` names only the forms paid; one named with nothing is no payment.
    for payment in close.payments.iter().filter(|payment| payment.amount > 0) {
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
        cash_rounded: false,
    })
}
