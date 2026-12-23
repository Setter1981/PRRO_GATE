//! Parser of one fiscal receipt, as the vendor's client library sends it.
//!
//! The session keeps the command frames of an open receipt verbatim as
//! [`RawFrame`] values (opcode + body; the body is already decoded from
//! CP866).  [`parse_receipt`] turns the frames of ONE receipt into a typed
//! [`Receipt`]; [`Receipt::check`] lists what does not add up.  Both are pure:
//! no I/O, no session state, and no input makes them panic.
//!
//! # Characters, not bytes
//!
//! Every offset and width below counts characters of the decoded body,
//! starting right after the four-character command name.  On the wire one
//! CP866 byte is one character, so a Cyrillic name or a tax letter `А`…`З`
//! takes one position here exactly as on the device, although it takes two
//! bytes in UTF-8.
//!
//! # What the next slice does with this
//!
//! [`super::canonical`] translates what this module parses; the dispatcher
//! does not call either yet.  It still ships the frames as
//! `raw_frames` with empty goods and payments; it keeps `PREP` / `BCHN`
//! outside that list and does not store `comp`, `FOPL` or the receipt-level
//! adjustment commands at all.  The next slice stores those frames too, calls
//! [`parse_receipt`] when the receipt closes, decides which [`Issue`]s refuse
//! the receipt, and maps the [`Receipt`] onto the gateway's canonical goods,
//! payments and tax codes.
//!
//! # Frame sequence
//!
//! The input is the frames of one receipt in arrival order: optional `BCHN`
//! and `PREP`, then lines with their modifiers, receipt-level adjustments,
//! card slips, then `FOPL` and the `COMP` / `comp` close, and a `CANC` if the
//! receipt was aborted.  `PREP` is optional because the session does not keep
//! it among the frames today.
//!
//! Modifiers attach to the NEXT line: `NLPR` (order of the two taxes),
//! `ACLD` (excise stamps; several frames add up), `FINF` (long name) and
//! `TGCD` (barcode).  A second `NLPR`, `FINF` or `TGCD` before the same line
//! replaces the first; the replaced frame, and every modifier with no line
//! after it, is listed in [`Receipt::unattached`].
//!
//! Goods groups (`GRBG` … `GREN`) carry names only, no amounts: they change
//! what is printed, not what is owed.  They are recorded
//! ([`Receipt::goods_groups`], [`Line::goods_group`]) and play no part in any
//! sum.
//!
//! Recorded and otherwise ignored (kept in [`Receipt::other`]): `CTXT`,
//! `TEXT`, `PCOD`, `GCPR`, `SZKR`, `CVAL`, `ARFI` / `ARBF` (lines of an
//! article mode the library refuses to use), a `PSDt` with no body (the
//! library's support probe), a `GREN` with no open group, a repeated close
//! identical to the first, and every unknown opcode.
//!
//! # Line, article mode 2: `FICD` (sale) / `BFCD` (return)
//!
//! | at | width | field |
//! |---:|---:|---|
//! | 0 | 24 | name, its first 24 characters, padded with spaces |
//! | 24 | 9 | line sum in kopecks, before the line discount |
//! | 33 | 9 | price in kopecks |
//! | 42 | 6 | quantity: pieces, or thousandths when divisible; `000000` = one |
//! | 48 | 1 | `1` indivisible, `0` divisible |
//! | 49 | 1 | always `0` from the library, meaning unknown; kept as is |
//! | 50 | 1 | first tax letter, `0` = none |
//! | 51 | 1 | second tax letter, `0` = none |
//! | 52 | 9 | article code |
//! | 61 | 1 | `0` nothing, `-` discount, `+` markup |
//! | 62 | 13 | discount / markup name, padded |
//! | 75 | 9 | discount / markup amount in kopecks |
//! | 84 | 0–104 | the rest of the name, raw |
//!
//! # Line, article mode 0: `FISC` (sale) / `BFIS` (return)
//!
//! | at | width | field |
//! |---:|---:|---|
//! | 0 | 12 | name, its first 12 characters, padded |
//! | 12 | 9 | line sum |
//! | 21 | 9 | price |
//! | 30 | 5 | quantity, units as in mode 2 |
//! | 35 | 1 | indivisible flag |
//! | 36 | 1 | constant, kept as is |
//! | 37 | 8 × 6 | one slot per group `А`…`З`: `000000` when unused, else the letter, a kind digit (`0` included, `1` added on top, `2` taken off) and the rate × 100 in 4 digits |
//! | 85 | 4 | article: one of `0-9A-Z` for the thousands, then 3 digits |
//! | 89 | 1 | discount kind |
//! | 90 | 13 | discount name |
//! | 103 | 9 | discount amount |
//! | 112 | 0–31 | the rest of the name, raw |
//!
//! # Other bodies
//!
//! - `NLPR`: two tax letters, first and second in calculation order.
//! - `ACLD`: repeated (2-digit length, stamp text).
//! - Receipt-level adjustments `mDIS`, `SERT`, `mSRT`, `BONS`, `mBNS`, `CLCR`, `mCLC`, `AVNS`, `mAVN`, `BAAR`, `BAAV`: 9-digit amount, two tax letters (`0` = none), description.  The `m…` commands and `BAAR` take the amount off the total; the others add it.
//! - `PSDt`: slip number (1 digit), payment form (2), seven length-prefixed fields (merchant, terminal, operation type, PAN, approval code, payment system, transaction code), fee (10), two signature-line digits.
//! - `CSHG`: amount (9), fee (9), six length-prefixed fields (acquirer, terminal, card, payment system, auth code, RRN), two signature-line digits, then a constant tail kept as text.
//! - `FOPL`: one 2-digit extended payment id per payment form, from form 0 up (`00` = none).
//! - `COMP`: sale total (10), return total (10), then forms 3, 2, 1 and 0 (cash), 10 digits each, then the RRN, raw.
//! - `comp`: sale total (10), return total (10), then a 2-digit form and a 10-digit amount per non-zero form, then optionally `TR`, a 2-digit length and the RRN.
//!
//! A length-prefixed field is two decimal digits giving the length in
//! characters, then that many characters.

use crate::bridge::dto::DiscountDirection;
use crate::bridge::{RawFrame, ReceiptDirection};
use crate::protocol::uktzed::split_uktzed_prefix;

// ── Tax letters ──────────────────────────────────────────────────────────

/// One of the eight programmable tax groups, `А` … `З`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum TaxGroup {
    /// `А`
    A,
    /// `Б`
    B,
    /// `В`
    V,
    /// `Г`
    G,
    /// `Д`
    D,
    /// `Е`
    E,
    /// `Ж`
    Zh,
    /// `З`
    Z,
}

impl TaxGroup {
    /// The groups in device order; the position in this array is also the
    /// slot of the group in a mode-0 line.
    pub const ALL: [Self; 8] = [
        Self::A,
        Self::B,
        Self::V,
        Self::G,
        Self::D,
        Self::E,
        Self::Zh,
        Self::Z,
    ];

    /// The group a Cyrillic capital letter names, if any.
    #[must_use]
    pub fn from_letter(letter: char) -> Option<Self> {
        Self::ALL.into_iter().find(|group| group.letter() == letter)
    }

    /// The Cyrillic capital letter of the group.
    #[must_use]
    pub fn letter(self) -> char {
        match self {
            Self::A => 'А',
            Self::B => 'Б',
            Self::V => 'В',
            Self::G => 'Г',
            Self::D => 'Д',
            Self::E => 'Е',
            Self::Zh => 'Ж',
            Self::Z => 'З',
        }
    }

    /// 1 for `А` … 8 for `З`: the numbering of the OLE interface.
    #[must_use]
    pub fn number(self) -> u8 {
        match self {
            Self::A => 1,
            Self::B => 2,
            Self::V => 3,
            Self::G => 4,
            Self::D => 5,
            Self::E => 6,
            Self::Zh => 7,
            Self::Z => 8,
        }
    }
}

/// A tax letter as it stood in a field: a known group or anything else.
/// The parser keeps unknown letters; [`Receipt::check`] reports them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaxLetter {
    /// One of `А` … `З`.
    Group(TaxGroup),
    /// Any other character in a tax-letter position.
    Unknown(char),
}

impl TaxLetter {
    /// Classify one character of a tax-letter field.
    #[must_use]
    pub fn from_char(letter: char) -> Self {
        TaxGroup::from_letter(letter).map_or(Self::Unknown(letter), Self::Group)
    }

    /// The character as it stood on the wire.
    #[must_use]
    pub fn as_char(self) -> char {
        match self {
            Self::Group(group) => group.letter(),
            Self::Unknown(letter) => letter,
        }
    }
}

/// How a mode-0 tax parameter applies the rate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaxKind {
    /// Included in the price (kind digit `0`).
    Included,
    /// Added on top of the price (kind digit `1`).
    OverlaidAdded,
    /// Taken off the price (kind digit `2`).
    OverlaidSubtracted,
}

/// One filled tax slot of a mode-0 line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaxParam {
    /// The group the slot position stands for.
    pub slot: TaxGroup,
    /// The letter written in the slot (normally the same group).
    pub letter: TaxLetter,
    /// Included / added / taken off.
    pub kind: TaxKind,
    /// Rate × 100 (`2000` = 20.00 %).
    pub rate: u16,
}

/// `NLPR`: the order in which the two taxes of the next line are calculated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CalcOrder {
    /// Index of the `NLPR` frame.
    pub frame_index: usize,
    /// The tax calculated first.
    pub first: TaxLetter,
    /// The tax calculated second.
    pub second: TaxLetter,
}

// ── Lines ────────────────────────────────────────────────────────────────

/// Which line command carried the line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineFormat {
    /// `FICD` / `BFCD`: article mode 2, 9-digit article codes.
    Mode2,
    /// `FISC` / `BFIS`: article mode 0, 4-character article codes.
    Mode0,
}

/// A line quantity exactly as the wire gives it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Quantity {
    /// The quantity field: pieces, or thousandths when divisible.
    pub raw: u32,
    /// The divisible flag of the line (wire `0` = divisible).
    pub divisible: bool,
}

impl Quantity {
    /// The quantity in thousandths of the unit, exactly.
    ///
    /// A zero field means one whole unit ("one, do not print the
    /// quantity"), divisible or not.
    #[must_use]
    pub fn thousandths(self) -> u64 {
        // LAYOUT-OPEN: for a divisible line, does `000000` mean one whole
        // unit (chosen here) or one thousandth?  The reference only says
        // "zero counts as one", without saying before or after the /1000.
        if self.raw == 0 {
            1000
        } else if self.divisible {
            u64::from(self.raw)
        } else {
            u64::from(self.raw) * 1000
        }
    }

    /// True when the field was `0…0`, i.e. an implied quantity of one.
    #[must_use]
    pub fn is_implicit_one(self) -> bool {
        self.raw == 0
    }
}

/// `round(quantity × price)` in kopecks, a half rounded away from zero, in
/// integer arithmetic.  This is how the library computes the line sum.
#[must_use]
pub fn line_sum(quantity: Quantity, price: u64) -> u64 {
    let thousandths_of_kopeck = u128::from(quantity.thousandths()) * u128::from(price);
    u64::try_from(round_thousandths(thousandths_of_kopeck)).unwrap_or(u64::MAX)
}

/// Divide a non-negative amount kept in thousandths of a kopeck by 1000,
/// rounding an exact half away from zero (that is, up: the value is never
/// negative).
fn round_thousandths(value: u128) -> u128 {
    (value + 500) / 1000
}

/// A discount or markup carried by the line itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineAdjustment {
    /// Discount (`-`) or markup (`+`).
    pub kind: DiscountDirection,
    /// The name, without the right padding.
    pub name: String,
    /// Amount in kopecks.
    pub amount: u64,
}

/// One excise stamp from an `ACLD` frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExciseStamp {
    /// Index of the `ACLD` frame the stamp came in.
    pub frame_index: usize,
    /// The length the prefix announced, in characters.
    pub declared_len: usize,
    /// The stamp text (shorter than `declared_len` only when the prefix
    /// ran past the end of the frame; [`Receipt::check`] reports that).
    pub text: String,
}

/// One sale or return line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    /// Index of the line frame.
    pub frame_index: usize,
    /// Mode 2 or mode 0 layout.
    pub format: LineFormat,
    /// Sale (`FICD` / `FISC`) or return (`BFCD` / `BFIS`).
    pub direction: ReceiptDirection,
    /// The full name as the device rebuilds it: head + tail; the head's
    /// right padding is dropped only when there is no tail.  Still carries
    /// any UKTZED prefix.
    pub name: String,
    /// The UKTZED code split off the front of `name`, if it had one.
    pub uktzed: Option<String>,
    /// `name` without the UKTZED prefix (equal to `name` when there is none).
    pub goods_name: String,
    /// Line sum on the wire, kopecks, before the line discount.
    pub sum: u64,
    /// Price, kopecks.
    pub price: u64,
    /// Quantity and the divisible flag.
    pub quantity: Quantity,
    /// The constant character after the divisible flag, kept as sent.
    pub reserved: char,
    /// 0–2 tax letters in the order the line gives them (mode 0: slot order).
    pub taxes: Vec<TaxLetter>,
    /// Mode 0 only: the filled tax slots with kind and rate.
    pub tax_params: Vec<TaxParam>,
    /// From an `NLPR` just before the line.
    pub calc_order: Option<CalcOrder>,
    /// Article code (mode 0: decoded from the 4-character form).
    pub article: u32,
    /// The line's own discount or markup.
    pub adjustment: Option<LineAdjustment>,
    /// From a `TGCD` just before the line.
    pub barcode: Option<String>,
    /// From a `FINF` just before the line.
    pub long_name: Option<String>,
    /// From the `ACLD` frames since the previous line.
    pub excise_stamps: Vec<ExciseStamp>,
    /// Index into [`Receipt::goods_groups`] of the group open at this line.
    pub goods_group: Option<usize>,
}

impl Line {
    /// The sum the library would have computed from quantity and price.
    #[must_use]
    pub fn computed_sum(&self) -> u64 {
        line_sum(self.quantity, self.price)
    }

    /// The line's contribution to its side's total: the wire sum minus the
    /// discount or plus the markup.
    #[must_use]
    pub fn net(&self) -> i128 {
        let sum = i128::from(self.sum);
        match &self.adjustment {
            None => sum,
            Some(adjustment) => match adjustment.kind {
                DiscountDirection::Discount => sum - i128::from(adjustment.amount),
                DiscountDirection::Markup => sum + i128::from(adjustment.amount),
            },
        }
    }
}

// ── Receipt-level records ────────────────────────────────────────────────

/// What a receipt-level adjustment command stands for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdjustmentKind {
    /// `mDIS`
    Discount,
    /// `SERT` / `mSRT`
    GiftCertificate,
    /// `BONS` / `mBNS`
    Bonus,
    /// `CLCR` / `mCLC`
    ClubCard,
    /// `AVNS` / `mAVN`
    Advance,
    /// `BAAR`
    GoodsReceived,
    /// `BAAV`
    AdvanceRefund,
}

/// A receipt-level adjustment (`AddDiscount` and its relatives).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceiptAdjustment {
    /// Index of the frame.
    pub frame_index: usize,
    /// The command name as sent.
    pub opcode: String,
    /// What the command stands for.
    pub kind: AdjustmentKind,
    /// True for the commands that take the amount off the total.
    pub negative: bool,
    /// The side whose total the amount goes into: that of the last line
    /// before it; before any line, return if the receipt has a `BCHN`,
    /// else sale.
    pub direction: ReceiptDirection,
    /// Absolute amount, kopecks.
    pub amount: u64,
    /// 0–2 tax letters (`0` on the wire = none).
    pub taxes: Vec<TaxLetter>,
    /// Description, raw.
    pub description: String,
}

impl ReceiptAdjustment {
    /// The amount with its sign, as added to the side's total.
    #[must_use]
    pub fn signed_amount(&self) -> i128 {
        if self.negative {
            -i128::from(self.amount)
        } else {
            i128::from(self.amount)
        }
    }
}

/// `PSDt`: details of a card payment slip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CardSlip {
    /// Index of the frame.
    pub frame_index: usize,
    /// 1 + the number of slips before it in the receipt.
    pub number: u8,
    /// The payment form the slip belongs to.
    pub payment_form: u8,
    /// Merchant id.
    pub merchant_id: String,
    /// Terminal id.
    pub terminal_id: String,
    /// Operation type.
    pub operation_type: String,
    /// Card number as printed.
    pub pan: String,
    /// Approval code.
    pub approval_code: String,
    /// Payment system.
    pub payment_system: String,
    /// Transaction code.
    pub transaction_code: String,
    /// Fee, kopecks.
    pub fee: u64,
    /// Print the cashier-signature line (digit as sent).
    pub cashier_signature: u8,
    /// Print the cardholder-signature line (digit as sent).
    pub cardholder_signature: u8,
    /// Anything after the known fields, raw.
    pub rest: String,
}

/// `CSHG`: cash withdrawal by card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CashWithdrawal {
    /// Index of the frame.
    pub frame_index: usize,
    /// Amount, kopecks.
    pub amount: u64,
    /// Fee, kopecks.
    pub fee: u64,
    /// Acquirer.
    pub acquirer: String,
    /// Terminal id.
    pub terminal_id: String,
    /// Card number as printed.
    pub card_number: String,
    /// Payment system.
    pub payment_system: String,
    /// Authorisation code.
    pub auth_code: String,
    /// RRN.
    pub rrn: String,
    /// Print the cashier-signature line (digit as sent).
    pub cashier_signature: u8,
    /// Print the cardholder-signature line (digit as sent).
    pub cardholder_signature: u8,
    /// The constant tail after the known fields (meaning unknown), raw.
    pub rest: String,
}

/// A goods group opened by `GRBG` and closed by `GREN`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoodsGroup {
    /// Index of the `GRBG` frame.
    pub frame_index: usize,
    /// Group name.
    pub name: String,
    /// Index of the `GREN` frame, if the group was closed.
    pub closed_by: Option<usize>,
    /// Name printed for the group's discount total (padding dropped).
    pub discount_total_name: String,
    /// Name printed for the group's markup total, raw.
    pub markup_total_name: String,
}

/// One payment of the close.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Payment {
    /// Payment form: 0 = cash, 1…19 = non-cash forms.
    pub form: u8,
    /// Amount, kopecks.
    pub amount: u64,
    /// The extended id `FOPL` gave this form, if any (non-zero).
    pub extended_id: Option<u8>,
}

impl Payment {
    /// Form 0 is cash.
    #[must_use]
    pub fn is_cash(&self) -> bool {
        self.form == 0
    }
}

/// Which close command was used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseCommand {
    /// `COMP`: fixed fields for forms 0–3.
    Comp,
    /// `comp`: a list of (form, amount) for any of forms 0–19.
    Extended,
}

/// The close of the receipt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Close {
    /// Index of the close frame.
    pub frame_index: usize,
    /// `COMP` or `comp`.
    pub command: CloseCommand,
    /// Declared sale total, kopecks (overlaid taxes not included).
    pub sale_total: u64,
    /// Declared return total, kopecks.
    pub return_total: u64,
    /// Non-zero payments, ascending by form for `COMP`, in wire order for
    /// `comp`.
    pub payments: Vec<Payment>,
    /// The RRN text, if one was sent.
    pub rrn: Option<String>,
}

/// A frame kept as it came.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OtherFrame {
    /// Index of the frame.
    pub frame_index: usize,
    /// Opcode.
    pub opcode: String,
    /// Body.
    pub body: String,
}

impl OtherFrame {
    fn of(frame_index: usize, frame: &RawFrame) -> Self {
        Self {
            frame_index,
            opcode: frame.opcode.clone(),
            body: frame.body.clone(),
        }
    }
}

/// One receipt, parsed.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Receipt {
    /// Department from `PREP`; `None` when no `PREP` frame was given.
    pub department: Option<String>,
    /// Return references from `BCHN`, in order.
    pub return_refs: Vec<String>,
    /// Sale and return lines, in order.
    pub lines: Vec<Line>,
    /// Receipt-level adjustments, in order.
    pub adjustments: Vec<ReceiptAdjustment>,
    /// Card slips (`PSDt`).
    pub slips: Vec<CardSlip>,
    /// Cash withdrawals by card (`CSHG`).
    pub cash_withdrawals: Vec<CashWithdrawal>,
    /// Goods groups (`GRBG` / `GREN`).
    pub goods_groups: Vec<GoodsGroup>,
    /// Extended payment ids from `FOPL`, one per form index from 0.
    pub payment_ids: Option<Vec<u8>>,
    /// The close (`COMP` / `comp`), if one was given.
    pub close: Option<Close>,
    /// Set by `CANC`.
    pub cancelled: bool,
    /// Modifier frames that never reached a line.
    pub unattached: Vec<OtherFrame>,
    /// Frames recorded and otherwise ignored.
    pub other: Vec<OtherFrame>,
}

/// Totals computed from the lines and the receipt-level adjustments.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ComputedTotals {
    /// Sale side, kopecks.
    pub sale: i128,
    /// Return side, kopecks.
    pub returns: i128,
}

impl ComputedTotals {
    fn side_mut(&mut self, direction: ReceiptDirection) -> &mut i128 {
        match direction {
            ReceiptDirection::Sale => &mut self.sale,
            ReceiptDirection::Return => &mut self.returns,
        }
    }
}

// ── Errors and issues ────────────────────────────────────────────────────

/// What went wrong in a field.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ParseErrorKind {
    /// The frame list was empty.
    #[error("no frames to parse")]
    NoFrames,
    /// The field runs past the end of the body.
    #[error("needs {width} character(s) at {offset}, the body has {available}")]
    Truncated {
        /// Character offset of the field.
        offset: usize,
        /// Width of the field.
        width: usize,
        /// Length of the body in characters.
        available: usize,
    },
    /// A numeric field holds something other than decimal digits.
    #[error("expected {width} decimal digit(s) at {offset}, found {found:?}")]
    NotDigits {
        /// Character offset of the field.
        offset: usize,
        /// Width of the field.
        width: usize,
        /// The text found.
        found: String,
    },
    /// A one-character code outside its set.
    #[error("unexpected value {found:?} at {offset}")]
    BadValue {
        /// Character offset of the field.
        offset: usize,
        /// The text found.
        found: String,
    },
    /// Text after the last field where nothing may follow.
    #[error("unexpected text {found:?} after the last field, at {offset}")]
    TrailingData {
        /// Character offset of the extra text.
        offset: usize,
        /// The extra text.
        found: String,
    },
    /// A second `PREP` or `FOPL`, or a second close that differs from the
    /// first.
    #[error("a second frame of this kind in one receipt")]
    Duplicate,
    /// Receipt content after the close.
    #[error("receipt content after the close")]
    AfterClose,
}

/// A frame that could not be parsed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("receipt frame {frame_index} ({opcode}), field {field}: {kind}")]
pub struct ReceiptParseError {
    /// Index of the frame in the input.
    pub frame_index: usize,
    /// Its opcode.
    pub opcode: String,
    /// The field that failed.
    pub field: &'static str,
    /// What went wrong.
    pub kind: ParseErrorKind,
}

/// An inconsistency found by [`Receipt::check`].  Reported, never acted on:
/// the caller decides.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Issue {
    /// The line sum on the wire is not `round(quantity × price)`.
    LineSumMismatch {
        /// Line frame.
        frame_index: usize,
        /// Sum on the wire.
        declared: u64,
        /// Sum from quantity × price.
        computed: u64,
    },
    /// A line with a zero sum (the library never sends one).
    ZeroLineSum {
        /// Line frame.
        frame_index: usize,
    },
    /// A tax letter outside `А`…`З`, on a line, in `NLPR` or on an
    /// adjustment.
    UnknownTaxLetter {
        /// Frame carrying the letter.
        frame_index: usize,
        /// The letter.
        letter: char,
    },
    /// Mode 0: a tax slot holding the letter of another group.
    TaxSlotMismatch {
        /// Line frame.
        frame_index: usize,
        /// The group the slot position stands for.
        slot: TaxGroup,
        /// The letter written in it.
        letter: char,
    },
    /// Mode 0: more than two tax slots filled on one line.
    TooManyTaxGroups {
        /// Line frame.
        frame_index: usize,
        /// Number of filled slots.
        count: usize,
    },
    /// An excise stamp's length runs past the end of its `ACLD` frame.
    StampOverrun {
        /// `ACLD` frame.
        frame_index: usize,
        /// Announced length.
        declared: usize,
        /// Characters actually there.
        available: usize,
    },
    /// A declared total differs from lines ± line adjustments ± receipt
    /// adjustments.
    TotalMismatch {
        /// Which side.
        direction: ReceiptDirection,
        /// Total in the close.
        declared: u64,
        /// Total computed.
        computed: i128,
    },
    /// The payments do not cover the amount due, or the non-cash payments
    /// exceed it (only cash may exceed: the excess is change).
    PaymentMismatch {
        /// |sale total − return total|.
        due: u64,
        /// Cash paid.
        cash: u64,
        /// Non-cash paid.
        non_cash: u64,
    },
    /// Something is due and nothing is paid.
    NoPayment {
        /// |sale total − return total|.
        due: u64,
    },
    /// A payment form outside 0–19.
    PaymentFormOutOfRange {
        /// Close frame.
        frame_index: usize,
        /// The form.
        form: u8,
    },
    /// Neither a close nor a cancel.
    NotClosed,
    /// A modifier frame that never reached a line.
    UnattachedModifier {
        /// The modifier frame.
        frame_index: usize,
        /// Its opcode.
        opcode: String,
    },
}

/// Highest payment form the device accepts.
const MAX_PAYMENT_FORM: u8 = 19;

impl Receipt {
    /// Sale and return totals from the lines (sum ∓ line adjustment) and the
    /// receipt-level adjustments.  Goods groups play no part.
    #[must_use]
    pub fn computed_totals(&self) -> ComputedTotals {
        let mut totals = ComputedTotals::default();
        for line in &self.lines {
            *totals.side_mut(line.direction) += line.net();
        }
        for adjustment in &self.adjustments {
            *totals.side_mut(adjustment.direction) += adjustment.signed_amount();
        }
        totals
    }

    /// Everything that does not add up, in a stable order: per line, per
    /// adjustment, unattached modifiers, then the close.
    ///
    /// The payment rule compares against the declared totals only, so a
    /// receipt with taxes added on top (kind `1`) or with cash rounding will
    /// show a payment mismatch.
    #[must_use]
    pub fn check(&self) -> Vec<Issue> {
        let mut issues = Vec::new();
        for line in &self.lines {
            check_line(line, &mut issues);
        }
        for adjustment in &self.adjustments {
            unknown_letters(adjustment.frame_index, &adjustment.taxes, &mut issues);
        }
        issues.extend(
            self.unattached
                .iter()
                .map(|frame| Issue::UnattachedModifier {
                    frame_index: frame.frame_index,
                    opcode: frame.opcode.clone(),
                }),
        );
        match &self.close {
            Some(close) => self.check_close(close, &mut issues),
            None if !self.cancelled => issues.push(Issue::NotClosed),
            None => {}
        }
        issues
    }

    fn check_close(&self, close: &Close, issues: &mut Vec<Issue>) {
        let computed = self.computed_totals();
        for (direction, declared, computed) in [
            (ReceiptDirection::Sale, close.sale_total, computed.sale),
            (
                ReceiptDirection::Return,
                close.return_total,
                computed.returns,
            ),
        ] {
            if i128::from(declared) != computed {
                issues.push(Issue::TotalMismatch {
                    direction,
                    declared,
                    computed,
                });
            }
        }
        for payment in &close.payments {
            if payment.form > MAX_PAYMENT_FORM {
                issues.push(Issue::PaymentFormOutOfRange {
                    frame_index: close.frame_index,
                    form: payment.form,
                });
            }
        }
        // LAYOUT-OPEN: what the device does with an all-zero close (the
        // reference guesses "paid in cash") and whether a cash surplus on a
        // RETURN is also treated as change.  Both are reported/accepted here
        // by the same rule as for a sale.
        // LAYOUT-OPEN: the declared totals exclude taxes added on top (kind
        // `1`/`2`); whether the payments include them, and where cash
        // rounding (`SZKR` / `PZKR`) shows, is not known.  Such receipts
        // will show a payment mismatch here.
        let due = close.sale_total.abs_diff(close.return_total);
        let (cash, non_cash) = close
            .payments
            .iter()
            .fold((0u64, 0u64), |(cash, other), p| {
                if p.is_cash() {
                    (cash.saturating_add(p.amount), other)
                } else {
                    (cash, other.saturating_add(p.amount))
                }
            });
        let paid = cash.saturating_add(non_cash);
        if paid == 0 && due > 0 {
            issues.push(Issue::NoPayment { due });
        } else if non_cash > due || paid < due {
            issues.push(Issue::PaymentMismatch {
                due,
                cash,
                non_cash,
            });
        }
    }
}

fn check_line(line: &Line, issues: &mut Vec<Issue>) {
    let computed = line.computed_sum();
    if computed != line.sum {
        issues.push(Issue::LineSumMismatch {
            frame_index: line.frame_index,
            declared: line.sum,
            computed,
        });
    }
    if line.sum == 0 {
        issues.push(Issue::ZeroLineSum {
            frame_index: line.frame_index,
        });
    }
    if let Some(order) = &line.calc_order {
        unknown_letters(order.frame_index, &[order.first, order.second], issues);
    }
    unknown_letters(line.frame_index, &line.taxes, issues);
    for param in &line.tax_params {
        if matches!(param.letter, TaxLetter::Group(group) if group != param.slot) {
            issues.push(Issue::TaxSlotMismatch {
                frame_index: line.frame_index,
                slot: param.slot,
                letter: param.letter.as_char(),
            });
        }
    }
    if line.taxes.len() > 2 {
        issues.push(Issue::TooManyTaxGroups {
            frame_index: line.frame_index,
            count: line.taxes.len(),
        });
    }
    for stamp in &line.excise_stamps {
        let available = stamp.text.chars().count();
        if available < stamp.declared_len {
            issues.push(Issue::StampOverrun {
                frame_index: stamp.frame_index,
                declared: stamp.declared_len,
                available,
            });
        }
    }
}

fn unknown_letters(frame_index: usize, letters: &[TaxLetter], issues: &mut Vec<Issue>) {
    for letter in letters {
        if let TaxLetter::Unknown(letter) = *letter {
            issues.push(Issue::UnknownTaxLetter {
                frame_index,
                letter,
            });
        }
    }
}

// ── Parser ───────────────────────────────────────────────────────────────

/// Parse the frames of one receipt (see the module documentation for the
/// sequence and the layouts).
///
/// # Errors
///
/// A [`ReceiptParseError`] naming the frame index, its opcode and the field:
/// an empty frame list, a field running past the end of its body, a
/// non-digit in a numeric field, a code outside its set, text after the last
/// field where nothing may follow, a second `PREP` or `FOPL`, a second close
/// that differs from the first, or receipt content after the close.
pub fn parse_receipt(frames: &[RawFrame]) -> Result<Receipt, ReceiptParseError> {
    if frames.is_empty() {
        return Err(ReceiptParseError {
            frame_index: 0,
            opcode: String::new(),
            field: "frames",
            kind: ParseErrorKind::NoFrames,
        });
    }
    let mut parser = Parser::default();
    for (index, frame) in frames.iter().enumerate() {
        parser.frame(index, frame)?;
    }
    Ok(parser.finish(frames))
}

/// Opcodes that only make sense before the close.
const CONTENT_OPCODES: [&str; 26] = [
    "BCHN", "PREP", "FICD", "BFCD", "FISC", "BFIS", "NLPR", "ACLD", "FINF", "TGCD", "GRBG", "GREN",
    "PSDt", "CSHG", "FOPL", "mDIS", "SERT", "mSRT", "BONS", "mBNS", "CLCR", "mCLC", "AVNS", "mAVN",
    "BAAR", "BAAV",
];

/// Kind and sign of a receipt-level adjustment command.
fn adjustment_kind(opcode: &str) -> Option<(AdjustmentKind, bool)> {
    let kind = match opcode {
        "mDIS" => (AdjustmentKind::Discount, true),
        "SERT" => (AdjustmentKind::GiftCertificate, false),
        "mSRT" => (AdjustmentKind::GiftCertificate, true),
        "BONS" => (AdjustmentKind::Bonus, false),
        "mBNS" => (AdjustmentKind::Bonus, true),
        "CLCR" => (AdjustmentKind::ClubCard, false),
        "mCLC" => (AdjustmentKind::ClubCard, true),
        "AVNS" => (AdjustmentKind::Advance, false),
        "mAVN" => (AdjustmentKind::Advance, true),
        "BAAR" => (AdjustmentKind::GoodsReceived, true),
        "BAAV" => (AdjustmentKind::AdvanceRefund, false),
        _ => return None,
    };
    Some(kind)
}

#[derive(Default)]
struct Pending {
    calc_order: Option<CalcOrder>,
    stamps: Vec<ExciseStamp>,
    stamp_frames: Vec<usize>,
    long_name: Option<(usize, String)>,
    barcode: Option<(usize, String)>,
}

#[derive(Default)]
struct Parser {
    receipt: Receipt,
    pending: Pending,
    unattached: Vec<usize>,
    open_group: Option<usize>,
    last_direction: Option<ReceiptDirection>,
    close_frame: Option<(String, String)>,
}

impl Parser {
    fn frame(&mut self, index: usize, frame: &RawFrame) -> Result<(), ReceiptParseError> {
        if self.receipt.close.is_some() {
            return self.after_close(index, frame);
        }
        let mut body = Body::new(index, frame);
        if let Some((kind, negative)) = adjustment_kind(&frame.opcode) {
            let direction = self.adjustment_direction();
            let adjustment = parse_adjustment(&body, kind, negative, direction)?;
            self.receipt.adjustments.push(adjustment);
            return Ok(());
        }
        match frame.opcode.as_str() {
            "BCHN" => self.receipt.return_refs.push(frame.body.clone()),
            "PREP" => {
                if self.receipt.department.is_some() {
                    return Err(body.err("department", ParseErrorKind::Duplicate));
                }
                self.receipt.department = Some(frame.body.clone());
            }
            "FICD" | "BFCD" | "FISC" | "BFIS" => {
                let line = parse_line(&body)?;
                self.push_line(line);
            }
            "NLPR" => {
                let order = parse_calc_order(&body)?;
                if let Some(replaced) = self.pending.calc_order.replace(order) {
                    self.unattached.push(replaced.frame_index);
                }
            }
            "ACLD" => {
                let stamps = parse_stamps(&mut body)?;
                self.pending.stamps.extend(stamps);
                self.pending.stamp_frames.push(index);
            }
            "FINF" => {
                let long_name = (index, frame.body.clone());
                if let Some((replaced, _)) = self.pending.long_name.replace(long_name) {
                    self.unattached.push(replaced);
                }
            }
            "TGCD" => {
                let barcode = (index, frame.body.clone());
                if let Some((replaced, _)) = self.pending.barcode.replace(barcode) {
                    self.unattached.push(replaced);
                }
            }
            "GRBG" => {
                self.open_group = Some(self.receipt.goods_groups.len());
                self.receipt.goods_groups.push(GoodsGroup {
                    frame_index: index,
                    name: frame.body.clone(),
                    closed_by: None,
                    discount_total_name: String::new(),
                    markup_total_name: String::new(),
                });
            }
            "GREN" => self.close_group(&body, frame),
            "PSDt" => {
                if frame.body.is_empty() {
                    // The library's "are slips supported" probe.
                    self.receipt.other.push(OtherFrame::of(index, frame));
                } else {
                    let slip = parse_slip(&mut body)?;
                    self.receipt.slips.push(slip);
                }
            }
            "CSHG" => {
                let withdrawal = parse_cash_withdrawal(&mut body)?;
                self.receipt.cash_withdrawals.push(withdrawal);
            }
            "FOPL" => {
                if self.receipt.payment_ids.is_some() {
                    return Err(body.err("payment_ids", ParseErrorKind::Duplicate));
                }
                self.receipt.payment_ids = Some(parse_payment_ids(&mut body)?);
            }
            "COMP" | "comp" => {
                let close = if frame.opcode == "COMP" {
                    parse_comp(&body)?
                } else {
                    parse_comp_extended(&mut body)?
                };
                self.receipt.close = Some(close);
                self.close_frame = Some((frame.opcode.clone(), frame.body.clone()));
            }
            "CANC" => self.receipt.cancelled = true,
            _ => self.receipt.other.push(OtherFrame::of(index, frame)),
        }
        Ok(())
    }

    /// After the close only a cancel, an identical repeat of the close, a
    /// support probe and frames we ignore anyway may follow.
    fn after_close(&mut self, index: usize, frame: &RawFrame) -> Result<(), ReceiptParseError> {
        let opcode = frame.opcode.as_str();
        let body = Body::new(index, frame);
        if opcode == "CANC" {
            self.receipt.cancelled = true;
            return Ok(());
        }
        let probe = opcode == "PSDt" && frame.body.is_empty();
        if matches!(opcode, "COMP" | "comp") {
            let same = self
                .close_frame
                .as_ref()
                .is_some_and(|(first_opcode, first_body)| {
                    first_opcode == opcode && *first_body == frame.body
                });
            if !same {
                return Err(body.err("close", ParseErrorKind::Duplicate));
            }
        } else if CONTENT_OPCODES.contains(&opcode) && !probe {
            return Err(body.err("opcode", ParseErrorKind::AfterClose));
        }
        self.receipt.other.push(OtherFrame::of(index, frame));
        Ok(())
    }

    // LAYOUT-OPEN: the wire has no direction marker for a receipt-level
    // adjustment; it goes into the receipt's "current" direction, which we
    // infer from the last line (or from `BCHN` before any line).
    fn adjustment_direction(&self) -> ReceiptDirection {
        match self.last_direction {
            Some(direction) => direction,
            None if self.receipt.return_refs.is_empty() => ReceiptDirection::Sale,
            None => ReceiptDirection::Return,
        }
    }

    fn push_line(&mut self, mut line: Line) {
        // LAYOUT-OPEN: `NLPR` is taken to apply to the next line only (the
        // library sends it before every line where the order matters);
        // whether the device keeps it for later lines is not known.
        let pending = std::mem::take(&mut self.pending);
        line.calc_order = pending.calc_order;
        line.excise_stamps = pending.stamps;
        line.long_name = pending.long_name.map(|(_, text)| text);
        line.barcode = pending.barcode.map(|(_, text)| text);
        line.goods_group = self.open_group;
        self.last_direction = Some(line.direction);
        self.receipt.lines.push(line);
    }

    fn close_group(&mut self, body: &Body<'_>, frame: &RawFrame) {
        let Some(group_index) = self.open_group.take() else {
            self.receipt.other.push(OtherFrame::of(body.index, frame));
            return;
        };
        let discount: String = body.chars.iter().take(GREN_DISCOUNT_NAME).collect();
        let markup = body.tail(GREN_DISCOUNT_NAME);
        if let Some(group) = self.receipt.goods_groups.get_mut(group_index) {
            group.closed_by = Some(body.index);
            group.discount_total_name = discount.trim_end_matches(' ').to_string();
            group.markup_total_name = markup;
        }
    }

    fn finish(mut self, frames: &[RawFrame]) -> Receipt {
        let pending = std::mem::take(&mut self.pending);
        self.unattached
            .extend(pending.calc_order.map(|order| order.frame_index));
        self.unattached.extend(pending.stamp_frames);
        self.unattached
            .extend(pending.long_name.map(|(index, _)| index));
        self.unattached
            .extend(pending.barcode.map(|(index, _)| index));
        self.unattached.sort_unstable();
        self.receipt.unattached = self
            .unattached
            .iter()
            .filter_map(|&index| frames.get(index).map(|frame| OtherFrame::of(index, frame)))
            .collect();
        if let (Some(ids), Some(close)) = (&self.receipt.payment_ids, &mut self.receipt.close) {
            for payment in &mut close.payments {
                payment.extended_id = ids
                    .get(usize::from(payment.form))
                    .copied()
                    .filter(|&id| id != 0);
            }
        }
        self.receipt
    }
}

// ── Field access ─────────────────────────────────────────────────────────

/// A field position in characters after the command name.
#[derive(Clone, Copy)]
struct Span {
    at: usize,
    len: usize,
}

const fn span(at: usize, len: usize) -> Span {
    Span { at, len }
}

/// The body of one frame as characters, with a cursor for the
/// variable-length layouts.
struct Body<'a> {
    index: usize,
    opcode: &'a str,
    chars: Vec<char>,
    pos: usize,
}

impl<'a> Body<'a> {
    fn new(index: usize, frame: &'a RawFrame) -> Self {
        Self {
            index,
            opcode: &frame.opcode,
            chars: frame.body.chars().collect(),
            pos: 0,
        }
    }
}

impl Body<'_> {
    fn len(&self) -> usize {
        self.chars.len()
    }

    fn remaining(&self) -> usize {
        self.len().saturating_sub(self.pos)
    }

    fn err(&self, field: &'static str, kind: ParseErrorKind) -> ReceiptParseError {
        ReceiptParseError {
            frame_index: self.index,
            opcode: self.opcode.to_string(),
            field,
            kind,
        }
    }

    fn bad_value(&self, offset: usize, field: &'static str, found: char) -> ReceiptParseError {
        self.err(
            field,
            ParseErrorKind::BadValue {
                offset,
                found: found.to_string(),
            },
        )
    }

    fn slice(&self, field_span: Span, field: &'static str) -> Result<&[char], ReceiptParseError> {
        let end = field_span.at.saturating_add(field_span.len);
        self.chars.get(field_span.at..end).ok_or_else(|| {
            self.err(
                field,
                ParseErrorKind::Truncated {
                    offset: field_span.at,
                    width: field_span.len,
                    available: self.len(),
                },
            )
        })
    }

    fn text(&self, field_span: Span, field: &'static str) -> Result<String, ReceiptParseError> {
        Ok(self.slice(field_span, field)?.iter().collect())
    }

    fn char_at(&self, at: usize, field: &'static str) -> Result<char, ReceiptParseError> {
        Ok(self
            .slice(span(at, 1), field)?
            .first()
            .copied()
            .unwrap_or(' '))
    }

    fn digits(&self, field_span: Span, field: &'static str) -> Result<u64, ReceiptParseError> {
        let raw = self.slice(field_span, field)?;
        if !raw.iter().all(char::is_ascii_digit) {
            return Err(self.err(
                field,
                ParseErrorKind::NotDigits {
                    offset: field_span.at,
                    width: field_span.len,
                    found: raw.iter().collect(),
                },
            ));
        }
        Ok(raw.iter().fold(0u64, |value, digit| {
            value
                .saturating_mul(10)
                .saturating_add(u64::from(digit.to_digit(10).unwrap_or(0)))
        }))
    }

    fn tail(&self, from: usize) -> String {
        self.chars
            .get(from..)
            .map_or_else(String::new, |rest| rest.iter().collect())
    }

    fn trailing(&self, from: usize, field: &'static str) -> ReceiptParseError {
        self.err(
            field,
            ParseErrorKind::TrailingData {
                offset: from,
                found: self.tail(from),
            },
        )
    }

    fn next_text(&mut self, len: usize, field: &'static str) -> Result<String, ReceiptParseError> {
        let text = self.text(span(self.pos, len), field)?;
        self.pos += len;
        Ok(text)
    }

    fn next_digits(&mut self, len: usize, field: &'static str) -> Result<u64, ReceiptParseError> {
        let value = self.digits(span(self.pos, len), field)?;
        self.pos += len;
        Ok(value)
    }

    /// Two decimal digits of length, then that many characters.
    fn next_prefixed(&mut self, field: &'static str) -> Result<String, ReceiptParseError> {
        let len = to_usize(self.next_digits(2, field)?);
        self.next_text(len, field)
    }

    fn rest(&mut self) -> String {
        let rest = self.tail(self.pos);
        self.pos = self.len();
        rest
    }
}

fn to_u8(value: u64) -> u8 {
    u8::try_from(value).unwrap_or(u8::MAX)
}

fn to_u16(value: u64) -> u16 {
    u16::try_from(value).unwrap_or(u16::MAX)
}

fn to_u32(value: u64) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

fn to_usize(value: u64) -> usize {
    usize::try_from(value).unwrap_or(usize::MAX)
}

// ── Line layouts ─────────────────────────────────────────────────────────

/// The fields both line layouts share, at their mode-specific offsets.
struct LineLayout {
    name_head: Span,
    sum: Span,
    price: Span,
    quantity: Span,
    indivisible: usize,
    reserved: usize,
    discount_kind: usize,
    discount_name: Span,
    discount_amount: Span,
    /// Length of the fixed part; the name tail starts here.
    fixed: usize,
}

const MODE2: LineLayout = LineLayout {
    name_head: span(0, 24),
    sum: span(24, 9),
    price: span(33, 9),
    quantity: span(42, 6),
    indivisible: 48,
    reserved: 49,
    discount_kind: 61,
    discount_name: span(62, 13),
    discount_amount: span(75, 9),
    fixed: 84,
};
const MODE2_TAX_1: usize = 50;
const MODE2_TAX_2: usize = 51;
const MODE2_ARTICLE: Span = span(52, 9);

const MODE0: LineLayout = LineLayout {
    name_head: span(0, 12),
    sum: span(12, 9),
    price: span(21, 9),
    quantity: span(30, 5),
    indivisible: 35,
    reserved: 36,
    discount_kind: 89,
    discount_name: span(90, 13),
    discount_amount: span(103, 9),
    fixed: 112,
};
/// First of the eight 6-character tax slots of a mode-0 line.
const MODE0_TAX_SLOTS: usize = 37;
const MODE0_TAX_SLOT_WIDTH: usize = 6;
const MODE0_ARTICLE: usize = 85;

/// The longest goods name a line carries, in characters: article mode 2, 24 in
/// the head and at most 104 in the tail.
pub const LINE_NAME_MAX: usize = 24 + 104;

/// `GREN`: width of the padded discount-total name.
const GREN_DISCOUNT_NAME: usize = 22;

fn parse_line(body: &Body<'_>) -> Result<Line, ReceiptParseError> {
    let (format, layout) = if matches!(body.opcode, "FICD" | "BFCD") {
        (LineFormat::Mode2, &MODE2)
    } else {
        (LineFormat::Mode0, &MODE0)
    };
    let direction = if matches!(body.opcode, "BFCD" | "BFIS") {
        ReceiptDirection::Return
    } else {
        ReceiptDirection::Sale
    };
    let head = body.text(layout.name_head, "name_head")?;
    let sum = body.digits(layout.sum, "sum")?;
    let price = body.digits(layout.price, "price")?;
    let raw_quantity = body.digits(layout.quantity, "quantity")?;
    let divisible = match body.char_at(layout.indivisible, "indivisible")? {
        '1' => false,
        '0' => true,
        other => return Err(body.bad_value(layout.indivisible, "indivisible", other)),
    };
    // LAYOUT-OPEN: the meaning of this constant (always `0` from the
    // library) is unknown; it is kept, not checked.
    let reserved = body.char_at(layout.reserved, "reserved")?;
    let (taxes, tax_params, article) = match format {
        LineFormat::Mode2 => mode2_taxes_and_article(body)?,
        LineFormat::Mode0 => mode0_taxes_and_article(body)?,
    };
    let adjustment = line_adjustment(body, layout)?;
    let name = join_name(&head, &body.tail(layout.fixed));
    // LAYOUT-OPEN: the documented prefix is exactly ten digits and `#`; the
    // cash-register program also sends four (a real recording, 2026-12), so
    // 4, 6, 8 and 10 digits are a code (the crate's splitter).  Whether the
    // device itself strips a shorter code from the printed name is not known.
    let split = split_uktzed_prefix(&name);
    let uktzed = split.uktzed.map(str::to_string);
    let goods_name = split.name.to_string();
    Ok(Line {
        frame_index: body.index,
        format,
        direction,
        name,
        uktzed,
        goods_name,
        sum,
        price,
        quantity: Quantity {
            raw: to_u32(raw_quantity),
            divisible,
        },
        reserved,
        taxes,
        tax_params,
        calc_order: None,
        article,
        adjustment,
        barcode: None,
        long_name: None,
        excise_stamps: Vec::new(),
        goods_group: None,
    })
}

/// The device's view of the name: the head is padded only when the name is
/// shorter than the head, so its right padding is dropped only when there is
/// no tail; with a tail, the head's characters are all real.
///
/// LAYOUT-OPEN: a name that itself ends in spaces and fits the head loses
/// them; whether the device keeps them is not known (it cannot tell either).
fn join_name(head: &str, tail: &str) -> String {
    if tail.is_empty() {
        head.trim_end_matches(' ').to_string()
    } else {
        format!("{head}{tail}")
    }
}

type TaxesAndArticle = (Vec<TaxLetter>, Vec<TaxParam>, u32);

fn mode2_taxes_and_article(body: &Body<'_>) -> Result<TaxesAndArticle, ReceiptParseError> {
    let first = body.char_at(MODE2_TAX_1, "tax_group_1")?;
    let second = body.char_at(MODE2_TAX_2, "tax_group_2")?;
    let taxes = tax_letters(first, second);
    let article = body.digits(MODE2_ARTICLE, "article")?;
    Ok((taxes, Vec::new(), to_u32(article)))
}

fn mode0_taxes_and_article(body: &Body<'_>) -> Result<TaxesAndArticle, ReceiptParseError> {
    let mut params = Vec::new();
    for (slot_number, slot) in TaxGroup::ALL.into_iter().enumerate() {
        let at = MODE0_TAX_SLOTS + slot_number * MODE0_TAX_SLOT_WIDTH;
        let raw = body.slice(span(at, MODE0_TAX_SLOT_WIDTH), "tax_param")?;
        if raw.iter().all(|&c| c == '0') {
            continue;
        }
        let letter = TaxLetter::from_char(body.char_at(at, "tax_param")?);
        let kind = match body.char_at(at + 1, "tax_kind")? {
            '0' => TaxKind::Included,
            '1' => TaxKind::OverlaidAdded,
            '2' => TaxKind::OverlaidSubtracted,
            other => return Err(body.bad_value(at + 1, "tax_kind", other)),
        };
        let rate = to_u16(body.digits(span(at + 2, 4), "tax_rate")?);
        params.push(TaxParam {
            slot,
            letter,
            kind,
            rate,
        });
    }
    let thousands = match body.char_at(MODE0_ARTICLE, "article")? {
        digit @ ('0'..='9' | 'A'..='Z') => digit.to_digit(36).unwrap_or(0),
        other => return Err(body.bad_value(MODE0_ARTICLE, "article", other)),
    };
    let units = to_u32(body.digits(span(MODE0_ARTICLE + 1, 3), "article")?);
    let taxes = params.iter().map(|param| param.letter).collect();
    Ok((taxes, params, thousands * 1000 + units))
}

fn line_adjustment(
    body: &Body<'_>,
    layout: &LineLayout,
) -> Result<Option<LineAdjustment>, ReceiptParseError> {
    let kind = match body.char_at(layout.discount_kind, "discount_kind")? {
        '0' => None,
        '-' => Some(DiscountDirection::Discount),
        '+' => Some(DiscountDirection::Markup),
        other => return Err(body.bad_value(layout.discount_kind, "discount_kind", other)),
    };
    // Read (and so validate) name and amount even with kind `0`; their
    // content is then dropped.
    let name = body.text(layout.discount_name, "discount_name")?;
    let amount = body.digits(layout.discount_amount, "discount_amount")?;
    Ok(kind.map(|kind| LineAdjustment {
        kind,
        name: name.trim_end_matches(' ').to_string(),
        amount,
    }))
}

/// Two tax-letter positions; `0` means "none".
fn tax_letters(first: char, second: char) -> Vec<TaxLetter> {
    [first, second]
        .into_iter()
        .filter(|&letter| letter != '0')
        .map(TaxLetter::from_char)
        .collect()
}

// ── Other bodies ─────────────────────────────────────────────────────────

fn parse_calc_order(body: &Body<'_>) -> Result<CalcOrder, ReceiptParseError> {
    let first = body.char_at(0, "tax_1")?;
    let second = body.char_at(1, "tax_2")?;
    if body.len() > 2 {
        return Err(body.trailing(2, "tax_2"));
    }
    Ok(CalcOrder {
        frame_index: body.index,
        first: TaxLetter::from_char(first),
        second: TaxLetter::from_char(second),
    })
}

/// A length that runs past the frame is kept (and reported by
/// [`Receipt::check`]); a lone length digit is an error.
fn parse_stamps(body: &mut Body<'_>) -> Result<Vec<ExciseStamp>, ReceiptParseError> {
    // LAYOUT-OPEN: each frame is parsed on its own, on the reading that
    // the library only ever closes a frame after a whole stamp.  A stamp
    // split across two frames would show as an overrun here and a garbled
    // next frame.  How the device ties stamps to units is not known.
    let mut stamps = Vec::new();
    while body.remaining() > 0 {
        let declared_len = to_usize(body.next_digits(2, "stamp_length")?);
        let available = declared_len.min(body.remaining());
        let text = body.next_text(available, "stamp")?;
        stamps.push(ExciseStamp {
            frame_index: body.index,
            declared_len,
            text,
        });
    }
    Ok(stamps)
}

fn parse_adjustment(
    body: &Body<'_>,
    kind: AdjustmentKind,
    negative: bool,
    direction: ReceiptDirection,
) -> Result<ReceiptAdjustment, ReceiptParseError> {
    let amount = body.digits(span(0, 9), "amount")?;
    let first = body.char_at(9, "tax_group_1")?;
    let second = body.char_at(10, "tax_group_2")?;
    Ok(ReceiptAdjustment {
        frame_index: body.index,
        opcode: body.opcode.to_string(),
        kind,
        negative,
        direction,
        amount,
        taxes: tax_letters(first, second),
        description: body.tail(11),
    })
}

fn parse_slip(body: &mut Body<'_>) -> Result<CardSlip, ReceiptParseError> {
    // LAYOUT-OPEN: the slip number is plain decimal with no width; one
    // digit is read (the device allows at most 3 slips per receipt).
    Ok(CardSlip {
        frame_index: body.index,
        number: to_u8(body.next_digits(1, "slip_number")?),
        payment_form: to_u8(body.next_digits(2, "payment_form")?),
        merchant_id: body.next_prefixed("merchant_id")?,
        terminal_id: body.next_prefixed("terminal_id")?,
        operation_type: body.next_prefixed("operation_type")?,
        pan: body.next_prefixed("pan")?,
        approval_code: body.next_prefixed("approval_code")?,
        payment_system: body.next_prefixed("payment_system")?,
        transaction_code: body.next_prefixed("transaction_code")?,
        fee: body.next_digits(10, "fee")?,
        cashier_signature: to_u8(body.next_digits(1, "cashier_signature")?),
        cardholder_signature: to_u8(body.next_digits(1, "cardholder_signature")?),
        rest: body.rest(),
    })
}

fn parse_cash_withdrawal(body: &mut Body<'_>) -> Result<CashWithdrawal, ReceiptParseError> {
    Ok(CashWithdrawal {
        frame_index: body.index,
        amount: body.next_digits(9, "amount")?,
        fee: body.next_digits(9, "fee")?,
        acquirer: body.next_prefixed("acquirer")?,
        terminal_id: body.next_prefixed("terminal_id")?,
        card_number: body.next_prefixed("card_number")?,
        payment_system: body.next_prefixed("payment_system")?,
        auth_code: body.next_prefixed("auth_code")?,
        rrn: body.next_prefixed("rrn")?,
        cashier_signature: to_u8(body.next_digits(1, "cashier_signature")?),
        cardholder_signature: to_u8(body.next_digits(1, "cardholder_signature")?),
        rest: body.rest(),
    })
}

/// LAYOUT-OPEN: the library pads `FOPL` "until the frame is 12 characters";
/// whether that counts the command name does not matter here, every pair
/// is read.
fn parse_payment_ids(body: &mut Body<'_>) -> Result<Vec<u8>, ReceiptParseError> {
    let mut ids = Vec::new();
    while body.remaining() > 0 {
        ids.push(to_u8(body.next_digits(2, "extended_id")?));
    }
    Ok(ids)
}

const COMP_SALE: Span = span(0, 10);
const COMP_RETURN: Span = span(10, 10);
/// `COMP` payment fields: (form, position, field name), in wire order.
const COMP_FORMS: [(u8, Span, &str); 4] = [
    (3, span(20, 10), "form_3"),
    (2, span(30, 10), "form_2"),
    (1, span(40, 10), "form_1"),
    (0, span(50, 10), "form_0"),
];
const COMP_RRN: usize = 60;

fn parse_comp(body: &Body<'_>) -> Result<Close, ReceiptParseError> {
    let sale_total = body.digits(COMP_SALE, "sale_total")?;
    let return_total = body.digits(COMP_RETURN, "return_total")?;
    let mut payments = Vec::new();
    for (form, field_span, field) in COMP_FORMS {
        let amount = body.digits(field_span, field)?;
        if amount > 0 {
            payments.push(Payment {
                form,
                amount,
                extended_id: None,
            });
        }
    }
    payments.sort_unstable_by_key(|payment| payment.form);
    let rrn = body.tail(COMP_RRN);
    Ok(Close {
        frame_index: body.index,
        command: CloseCommand::Comp,
        sale_total,
        return_total,
        payments,
        rrn: (!rrn.is_empty()).then_some(rrn),
    })
}

fn parse_comp_extended(body: &mut Body<'_>) -> Result<Close, ReceiptParseError> {
    let sale_total = body.next_digits(10, "sale_total")?;
    let return_total = body.next_digits(10, "return_total")?;
    let mut payments = Vec::new();
    let mut rrn = None;
    while body.remaining() > 0 {
        if body.chars.get(body.pos) == Some(&'T') {
            let at = body.pos;
            let tag = body.next_text(2, "rrn_tag")?;
            if tag != "TR" {
                return Err(body.err(
                    "rrn_tag",
                    ParseErrorKind::BadValue {
                        offset: at,
                        found: tag,
                    },
                ));
            }
            let len = to_usize(body.next_digits(2, "rrn_length")?);
            rrn = Some(body.next_text(len, "rrn")?);
            if body.remaining() > 0 {
                return Err(body.trailing(body.pos, "rrn"));
            }
        } else {
            let form = to_u8(body.next_digits(2, "payment_form")?);
            let amount = body.next_digits(10, "payment_amount")?;
            payments.push(Payment {
                form,
                amount,
                extended_id: None,
            });
        }
    }
    Ok(Close {
        frame_index: body.index,
        command: CloseCommand::Extended,
        sale_total,
        return_total,
        payments,
        rrn,
    })
}

#[cfg(test)]
mod tests {
    //! Golden bodies written out by hand from the layout tables (no
    //! encoder), so each test pins the offsets of the fields it names.

    use super::*;

    fn frame(opcode: &str, body: &str) -> RawFrame {
        RawFrame {
            opcode: opcode.to_string(),
            body: body.to_string(),
        }
    }

    fn only_line(frames: &[RawFrame]) -> Line {
        let receipt = parse_receipt(frames).expect("parses");
        assert_eq!(receipt.lines.len(), 1);
        receipt.lines[0].clone()
    }

    /// `FICD`: "Хліб житній" (11 chars) padded to 24, sum 25.00, price
    /// 12.50, quantity 2 pieces, groups А + Г, article 42, discount
    /// "Знижка" 1.00, no tail.
    const FICD_BODY: &str = concat!(
        "Хліб житній             ",
        "000002500",
        "000001250",
        "000002",
        "1",
        "0",
        "АГ",
        "000000042",
        "-",
        "Знижка       ",
        "000000100",
    );

    #[test]
    fn golden_ficd_fields() {
        assert_eq!(FICD_BODY.chars().count(), 84);
        let line = only_line(&[frame("FICD", FICD_BODY)]);
        assert_eq!(line.format, LineFormat::Mode2);
        assert_eq!(line.direction, ReceiptDirection::Sale);
        assert_eq!(line.name, "Хліб житній");
        assert_eq!(line.sum, 2500);
        assert_eq!(line.price, 1250);
        assert_eq!(
            line.quantity,
            Quantity {
                raw: 2,
                divisible: false
            }
        );
        assert_eq!(line.reserved, '0');
        assert_eq!(
            line.taxes,
            vec![TaxLetter::Group(TaxGroup::A), TaxLetter::Group(TaxGroup::G)]
        );
        assert_eq!(line.article, 42);
        assert_eq!(
            line.adjustment,
            Some(LineAdjustment {
                kind: DiscountDirection::Discount,
                name: "Знижка".to_string(),
                amount: 100,
            })
        );
        assert_eq!(line.net(), 2400);
    }

    #[test]
    fn golden_bfcd_is_a_return_line_with_a_tail() {
        // 30-character name: 24 in the head, 6 in the tail.
        let body = concat!(
            "Молоко ультрапастеризова",
            "000004890",
            "000004890",
            "000000",
            "1",
            "0",
            "А0",
            "000000007",
            "0",
            "             ",
            "000000000",
            "не 2.5"
        );
        let line = only_line(&[frame("BFCD", body)]);
        assert_eq!(line.direction, ReceiptDirection::Return);
        assert_eq!(line.name, "Молоко ультрапастеризоване 2.5");
        assert!(line.quantity.is_implicit_one());
        assert_eq!(line.taxes, vec![TaxLetter::Group(TaxGroup::A)]);
        assert_eq!(line.adjustment, None);
    }

    /// `FISC`: head "4813201200#Ц" (12), sum 100.00, price 50.00, quantity
    /// 2, slots: А included 20.00 %, Г included 5.00 %; article 12 345
    /// (`C` = 12, then `345`), markup "Націнка" 3.00, tail "игарки".
    const FISC_BODY: &str = concat!(
        "4813201200#Ц",
        "000010000",
        "000005000",
        "00002",
        "1",
        "0",
        "А02000",
        "000000",
        "000000",
        "Г00500",
        "000000",
        "000000",
        "000000",
        "000000",
        "C345",
        "+",
        "Націнка      ",
        "000000300",
        "игарки",
    );

    #[test]
    fn golden_fisc_fields() {
        let line = only_line(&[frame("FISC", FISC_BODY)]);
        assert_eq!(line.format, LineFormat::Mode0);
        assert_eq!(line.name, "4813201200#Цигарки");
        assert_eq!(line.uktzed.as_deref(), Some("4813201200"));
        assert_eq!(line.goods_name, "Цигарки");
        assert_eq!(line.sum, 10_000);
        assert_eq!(line.price, 5000);
        assert_eq!(line.quantity.raw, 2);
        assert_eq!(
            line.tax_params,
            vec![
                TaxParam {
                    slot: TaxGroup::A,
                    letter: TaxLetter::Group(TaxGroup::A),
                    kind: TaxKind::Included,
                    rate: 2000,
                },
                TaxParam {
                    slot: TaxGroup::G,
                    letter: TaxLetter::Group(TaxGroup::G),
                    kind: TaxKind::Included,
                    rate: 500,
                },
            ]
        );
        assert_eq!(line.article, 12_345);
        assert_eq!(
            line.adjustment,
            Some(LineAdjustment {
                kind: DiscountDirection::Markup,
                name: "Націнка".to_string(),
                amount: 300,
            })
        );
    }

    #[test]
    fn golden_comp_fields() {
        let body = concat!(
            "0000012345", // sale
            "0000000000", // return
            "0000000003", // form 3
            "0000000002", // form 2
            "0000000001", // form 1
            "0000012339", // form 0 = cash
            "RRN-77"
        );
        let receipt = parse_receipt(&[frame("COMP", body)]).expect("parses");
        let close = receipt.close.expect("closed");
        assert_eq!(close.command, CloseCommand::Comp);
        assert_eq!(close.sale_total, 12_345);
        assert_eq!(close.return_total, 0);
        let pairs: Vec<(u8, u64)> = close.payments.iter().map(|p| (p.form, p.amount)).collect();
        assert_eq!(pairs, vec![(0, 12_339), (1, 1), (2, 2), (3, 3)]);
        assert_eq!(close.rrn.as_deref(), Some("RRN-77"));
    }

    #[test]
    fn golden_comp_extended_fields() {
        let body = concat!(
            "0000001000",
            "0000000000",
            "00",
            "0000000400",
            "07",
            "0000000600",
            "TR",
            "05",
            "ab-12"
        );
        let receipt = parse_receipt(&[frame("comp", body)]).expect("parses");
        let close = receipt.close.expect("closed");
        assert_eq!(close.command, CloseCommand::Extended);
        let pairs: Vec<(u8, u64)> = close.payments.iter().map(|p| (p.form, p.amount)).collect();
        assert_eq!(pairs, vec![(0, 400), (7, 600)]);
        assert_eq!(close.rrn.as_deref(), Some("ab-12"));
    }

    #[test]
    fn golden_psdt_and_cshg_fields() {
        let slip = concat!(
            "1",
            "02",
            "03M42",
            "04T001",
            "04SALE",
            "08****1111",
            "06A1B2C3",
            "04VISA",
            "03TX9",
            "0000000150",
            "1",
            "0"
        );
        let withdrawal = concat!(
            "000050000",
            "000000500",
            "04BANK",
            "04T002",
            "08****2222",
            "02MC",
            "03AUT",
            "05R7788",
            "0",
            "1",
            "0000"
        );
        let receipt =
            parse_receipt(&[frame("PSDt", slip), frame("CSHG", withdrawal)]).expect("parses");
        let slip = &receipt.slips[0];
        assert_eq!((slip.number, slip.payment_form), (1, 2));
        assert_eq!(slip.merchant_id, "M42");
        assert_eq!(slip.pan, "****1111");
        assert_eq!(slip.transaction_code, "TX9");
        assert_eq!(slip.fee, 150);
        assert_eq!((slip.cashier_signature, slip.cardholder_signature), (1, 0));
        let cash = &receipt.cash_withdrawals[0];
        assert_eq!((cash.amount, cash.fee), (50_000, 500));
        assert_eq!(cash.card_number, "****2222");
        assert_eq!(cash.rrn, "R7788");
        assert_eq!(cash.rest, "0000");
    }

    #[test]
    fn golden_acld_stamps_from_two_frames_go_to_the_next_line() {
        let receipt = parse_receipt(&[
            frame("ACLD", "03AB104ЯКЛМ"),
            frame("ACLD", "02Z9"),
            frame("FICD", FICD_BODY),
        ])
        .expect("parses");
        let texts: Vec<(usize, &str)> = receipt.lines[0]
            .excise_stamps
            .iter()
            .map(|s| (s.frame_index, s.text.as_str()))
            .collect();
        assert_eq!(texts, vec![(0, "AB1"), (0, "ЯКЛМ"), (1, "Z9")]);
    }

    #[test]
    fn line_sum_rounds_a_half_away_from_zero() {
        let piece = |raw| Quantity {
            raw,
            divisible: false,
        };
        let weight = |raw| Quantity {
            raw,
            divisible: true,
        };
        assert_eq!(line_sum(weight(2500), 1), 3); // 2.5 → 3 (not 2)
        assert_eq!(line_sum(weight(500), 1), 1); // 0.5 → 1
        assert_eq!(line_sum(weight(499), 1), 0); // 0.499 → 0
        assert_eq!(line_sum(weight(1500), 333), 500); // 499.5 → 500
        assert_eq!(line_sum(weight(1234), 2599), 3207); // 3207.166 → 3207
        assert_eq!(line_sum(piece(3), 1999), 5997);
        assert_eq!(line_sum(piece(0), 1999), 1999); // implied one
        assert_eq!(line_sum(weight(0), 1999), 1999); // implied one
        assert_eq!(line_sum(piece(999_999), 999_999_999), 999_998_999_000_001);
    }

    #[test]
    fn tax_letters_round_trip_through_their_numbers() {
        for (number, group) in (1u8..).zip(TaxGroup::ALL) {
            assert_eq!(group.number(), number);
            assert_eq!(TaxGroup::from_letter(group.letter()), Some(group));
        }
        assert_eq!(TaxLetter::from_char('A'), TaxLetter::Unknown('A')); // Latin
        assert_eq!(TaxLetter::from_char('И'), TaxLetter::Unknown('И'));
    }
}
