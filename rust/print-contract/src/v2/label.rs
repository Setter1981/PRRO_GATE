//! # Labels
//!
//! `POST /v2/label` prints a label on a label printer: a printer that speaks TSPL or ZPL, not the
//! ESC/POS of a receipt printer. A label is a list of items, each put at its place in millimetres
//! from the label's top left corner, and each sent as **the printer's own command**: the printer
//! draws the letters, the bar codes and the QR codes. A picture is one more item, sent as dots inside
//! the same label, and so is a text that asks for it. A label as a whole is never sent as a picture.
//!
//! ```json
//! {"schema_version": 2,
//!  "printer": {"connection": {"kind": "tcp", "address": "192.0.2.10:9100"},
//!              "label_profile": {"language": "tspl", "dpi": 203, "code_page": "cp1251"}},
//!  "mode": "wait", "job_id": "label-7",
//!  "label": {"width_mm": 58, "height_mm": 40, "media": "gap", "gap_mm": 2, "copies": 1,
//!    "items": [
//!      {"kind": "text", "x_mm": 2, "y_mm": 2, "text": "Bread", "font": "3"},
//!      {"kind": "barcode", "x_mm": 2, "y_mm": 10, "symbology": "ean13", "data": "482000000001"},
//!      {"kind": "qr", "x_mm": 40, "y_mm": 10, "data": "https://shop.example/1"}]}}
//! ```
//!
//! The service makes the label's bytes and hands them to the queue as it does a raw job's
//! (`/v2/raw`): the modes, the waits, the outcomes and the `job_id` are the same (a repeat: the same id
//! and the same bytes), and labels, raw jobs and jobs of items of one printer print in the order they
//! came. The answer is a [`JobAnswer`](super::JobAnswer), with `substituted` when letters were replaced.
//!
//! ## The printer
//!
//! `connection` is any but `windows_driver`, which is refused
//! [`RAW_NEEDS_A_BYTE_CONNECTION`](super::reason::RAW_NEEDS_A_BYTE_CONNECTION): a driver draws pages.
//! `label_profile`:
//!
//! | field | values | default |
//! |---|---|---|
//! | `language` | `tspl`, `zpl` | required: a wrong guess prints rubbish |
//! | `dpi` | 203, 300, 600: the printer's dots per inch | 203 |
//! | `code_page` | `cp1251`, `cp866`, `utf8`: how the letters are sent | `tspl`: `cp1251`. `zpl`: `utf8`, and nothing else |
//! | `density` | how dark: `tspl` 0 to 15, `zpl` 0 to 30 | not sent: the printer's own |
//! | `speed` | inches per second: `tspl` 1 to 18, `zpl` 1 to 14 | not sent: the printer's own |
//! | `unencodable` | `substitute`, `refuse`: a letter the code page lacks, as in a receipt printer's profile (its `draw` is refused here: a label's `text` says itself who draws it, by `render`) | `substitute` |
//! | `check_before_print` | `true`: as in a receipt printer's profile, of a `windows_raw`, `serial` or `usb` connection; a `tcp` label printer is not asked | `false` |
//! | `queue_stuck_job` | `leave`, `cancel`: as in a receipt printer's profile | `leave` |
//!
//! What is wrong in it is refused `bad_printer`.
//!
//! **A printer by its name.** The service's settings may name label printers (`[[label_printer]]`), and on
//! every route of a label `"printer": "shelf"` is then one of them; a name that is not there is refused
//! [`UNKNOWN_PRINTER`](super::reason::UNKNOWN_PRINTER) (404). Such a printer has its connection and its
//! `label_profile` in the settings, and there may be its stock too ([`Stock`]): the label's size, `media`,
//! `gap_mm`, the offsets, `direction`, `after_print`, `cut`, `cut_every`, `print_mode`. The request's own
//! `label` goes first, key by key, and the size may then be left out of it. A default goes with the one it
//! belongs to: the request's `after_print`, if it is another, puts aside the settings' `cut` and
//! `cut_every`, and its `media` their `gap_mm`. `GET /v2/printers` lists them
//! ([`LabelPrinterInfo`](super::LabelPrinterInfo)). A service that takes no described printers
//! (`allow_described_printer`) prints on the named ones.
//!
//! ## The label
//!
//! | field | values | default |
//! |---|---|---|
//! | `width_mm`, `height_mm` | 10 to 300, one decimal at most | the settings' for a named printer; else required |
//! | `media` | `gap` (labels with a gap between them), `black_mark`, `continuous` | `gap` |
//! | `gap_mm` | 0 to 20, one decimal at most: the gap, or the height of the mark. Refused with `continuous`. ZPL has no command for it: the printer measures it itself | 2 |
//! | `feed_mm` | `continuous` only: 0 to 100, one decimal at most, the empty paper after the label. It makes the label longer; an item has no place on it | 0 |
//! | `copies` | 1 to 999 | 1 |
//! | `offset_x_mm`, `offset_y_mm` | -20 to 20: everything moved to the right and down, or back | not sent |
//! | `direction` | 0, 1: which end of the label comes out first; 1 is turned by 180 degrees | not sent |
//! | `after_print` | `tear`, `peel`, `cut` | not sent |
//! | `cut` | with `after_print` `cut` only: `full`, `partial` (the label hangs on by a bit). `partial` is not for ZPL | `full` |
//! | `cut_every` | with `after_print` `cut` only: 1 to 999, a cut after so many labels | 1 |
//! | `print_mode` | `direct_thermal`, `thermal_transfer` (with a ribbon) | not sent |
//! | `items` | 1 to 200 of them | required |
//! | `records` | "A batch of labels by one template" below | one label |
//!
//! What is not sent stays as the printer has it, **and what was sent once stays too**: a printer keeps
//! these settings for the labels that come next. ZPL moves a label back up by 120 dots at most (240 at
//! 600 dpi): a further `offset_y_mm` is refused.
//!
//! ## The items
//!
//! Every item has `x_mm` and `y_mm`, its corner; it must be on the label. `rotate` is 0 (default), 90,
//! 180 or 270 degrees clockwise. Millimetres are made into dots by rounding.
//!
//! | kind | fields | |
//! |---|---|---|
//! | `text` | `text`, `font`, `scale_x`, `scale_y`, `height_mm`, `rotate` | one line, not wrapped. `font` is the printer's own name of it: in TSPL `"0"` to `"8"`, or that of a font loaded into the printer (default `"2"`); in ZPL one character, `A` to `Z` or `0` to `9` (default `"0"`). `scale_x`, `scale_y`: 1 to 10 (default 1); in ZPL that many times 20 dots. `height_mm` (ZPL only, instead of the scales): the height of the letters, 1.5 to 100 |
//! | `text` in a TrueType font | besides: `size_pt` | "A font loaded into the printer" below |
//! | `text` drawn by the service | besides: `render`, `overflow` | "A text drawn by the service" below |
//! | `text` in a box | besides: `width_mm`, `lines`, `align` | with `width_mm` **the printer** wraps the text to that width. `lines`: 1 to 50 (default: as many as there is place for down to the label's end; required with a `rotate`). `align`: `left` (default), `center`, `right` |
//! | `barcode` | `symbology`, `data`, `height_mm`, `text`, `module`, `rotate` | "Bar codes" below. `height_mm`: 1 to 300 (default 10). `text`: `below` (default), `none`. `module`: the narrow bar, 1 to 10 dots (default 2) |
//! | `qr` | `data`, `cell`, `ecc`, `rotate` | `cell`: 1 to 10 dots a module (default 4). `ecc`: `L`, `M` (default), `Q`, `H`. ZPL cannot turn one: another `rotate` than 0 is refused |
//! | `datamatrix` | `data`, `module`, `rotate` | 1 to 1556 characters of ASCII, space to `~`, and the separator GS ("GS1" below). `module`: 1 to 10 dots (default 4) |
//! | `pdf417` | `data`, `module`, `height_mm`, `rotate` | 1 to 1000 characters of ASCII, space to `~`. `module`: 2 to 9 dots (default 2). `height_mm`: about how high the code as a whole is, 1 to 300 (default 10) |
//! | `image` | `data`, `width_mm`, `rotate` | a PNG in base64, as an `image` of a receipt: black and white, 256 KiB at most, made smaller by a whole number of times to at most `width_mm` (default: what is left of the label), never larger |
//! | `line` | `width_mm`, `height_mm` | a filled bar |
//! | `box` | `width_mm`, `height_mm`, `thickness_mm` | a frame. `thickness_mm`: 0.1 to 30 (default 0.3) |
//!
//! A `line`, a `box` and an `image` must be on the label whole: their size is known here. How long a
//! text or a bar code is, only the printer knows; what does not fit is cut by it.
//!
//! A label that comes to more bytes than a raw job may have ([`MAX_RAW_BYTES`](super::MAX_RAW_BYTES))
//! is refused `bad_request`: its pictures are too large.
//!
//! What is wrong in an item is refused `bad_request`, and the text names the item and the field; a kind
//! that is not there is `unknown_item`. A control character in a `text` is refused
//! `char_not_in_code_page` (a line feed in one the service draws is not). In TSPL a text or a code's data
//! with `\[` in it is refused: with these two characters the language begins its own signs.
//!
//! ### Bar codes
//!
//! | symbology | data |
//! |---|---|
//! | `code128` | 1 to 48 characters of ASCII, space to `~` |
//! | `code39`, `code93` | 1 to 48: digits, capital Latin letters, space, `-.$/+%` |
//! | `ean13`, `ean8`, `upca`, `itf14` | 12, 7, 11 or 13 digits; or with the check digit 13, 8, 12 or 14, which must be right |
//! | `itf` | 2 to 48 digits, an even number of them |
//! | `gs1_128` | 3 to 48 characters of ASCII, space to `~`, and GS ("GS1" below); the first two are digits. With `tspl` no `!` |
//!
//! With `tspl` the `module` of `ean13`, `ean8` and `upca` is 8 at most.
//!
//! ### GS1: the separator and the beginning
//!
//! GS1 data is written without the brackets round its application identifiers, and a value of no fixed
//! length that is not the last is ended by the character GS, in JSON `\u001d`:
//! `"010482000000001810LOT7\u001d21A1"`. A `gs1_128` gets its sign FNC1 at the beginning from the
//! service, and an FNC1 for each GS. A `datamatrix` is a GS1 one if its data **begins** with a GS: that
//! one is sent as FNC1, and every other as the character itself. Without it the code has just these
//! characters.
//!
//! ## A batch of labels by one template
//!
//! With `records` one request prints many labels that differ in their contents alone. An item then says
//! `field` instead of its `text` or `data`: the name of the value each record has for it.
//!
//! ```json
//! {"width_mm": 58, "height_mm": 40,
//!  "items": [
//!    {"kind": "text", "x_mm": 2, "y_mm": 2, "field": "name"},
//!    {"kind": "barcode", "x_mm": 2, "y_mm": 10, "symbology": "ean13", "field": "code"}],
//!  "records": [
//!    {"values": {"name": "Bread", "code": "482000000001"}},
//!    {"copies": 3, "values": {"name": "Milk", "code": "482000000002"}}]}
//! ```
//!
//! | field of a record | values | default |
//! |---|---|---|
//! | `values` | the values by their names, all of them strings; of an `image` it is the PNG in base64 | required |
//! | `copies` | 1 to 999 | 1 |
//!
//! There are 1 to 1000 records ([`RECORDS`]). Refused `bad_request`: an item with both `field` and its
//! own content, or with neither; a `field` without `records`; `records` when no item has a `field`;
//! `label.copies` with `records`; a record without a value that an item names. A value an item cannot take
//! is refused by the same reason as in a single label, and the answer has the
//! [`record_index`](super::JobAnswer::record_index) beside the `item_index`, both from 0. A value that no
//! item names is passed over: one set of data may serve several templates. All records are checked before
//! anything is sent.
//!
//! A batch is **one job**: one `job_id`, one outcome, and the same batch sent again is not printed again. One
//! that broke off in the middle is `failed`, and how many labels came out is not known. It comes to
//! [`MAX_BATCH_BYTES`] at most. The printer has more time for it than for a single label: its paper moves
//! while it is sent (`label_time_ms` of the service's settings for each copy).
//!
//! ## A font loaded into the printer
//!
//! The fonts a printer comes with often have no Ukrainian letters. `POST /v2/label/font` puts a
//! TrueType font into the printer's memory, or deletes one:
//!
//! ```json
//! {"schema_version": 2,
//!  "printer": {"connection": {"kind": "tcp", "address": "192.0.2.10:9100"},
//!              "label_profile": {"language": "tspl"}},
//!  "mode": "wait", "job_id": "font-1",
//!  "font": {"action": "load", "name": "SANS.TTF", "memory": "flash", "data": "AAEAAAA="}}
//! ```
//!
//! | field | values | default |
//! |---|---|---|
//! | `action` | `load`, `delete` | required |
//! | `name` | what it is called in the printer: 1 to 8 of `A` to `Z`, `0` to `9` and `_`, and `.TTF`; capitals only. ZPL loads no name with a `_` | required |
//! | `memory` | `flash` (it stays when the printer is switched off), `ram` | `flash` |
//! | `data` | with `load` only, and required there: the font's file in base64, at most 4 MiB ([`MAX_FONT_BYTES`]) | |
//!
//! A file is taken by its first four bytes, `00 01 00 00` or `true`. A font of the other kind of outlines
//! (`OTTO`), a collection (`ttcf`) and anything else are refused, all of it `bad_request`. No more of it
//! is looked at.
//!
//! The job goes the way of a label, by the same `job_id` rule, and its answer is a
//! [`JobAnswer`](super::JobAnswer): `printed` says that the printer's side took the bytes, **not** that
//! the font fitted into its memory. A service whose settings leave out raw jobs refuses it
//! [`RAW_DISABLED`](super::reason::RAW_DISABLED): the file is the caller's bytes, and the printer keeps
//! them. The request may be longer than others, [`MAX_FONT_BODY_BYTES`].
//!
//! The printer has more time for a font than for any other job (`font_write_timeout_ms` of the
//! service's settings): one cut off in the middle may make it take the next label for the rest. The
//! caller's wait, `wait_ms`, is bounded as for every job; past it the answer is
//! `accepted_not_finished`, and the same request, sent again, tells how it ended. On a `serial`
//! connection the time it needs is known beforehand, and a font that needs more than it has is refused
//! [`CONNECTION_TOO_SLOW`](super::reason::CONNECTION_TOO_SLOW) before anything is sent.
//!
//! `POST /v2/label/font/preview` takes the same body and answers as the preview below, the file as
//! `<4096 bytes>`.
//!
//! A `text` names it: in TSPL `"font": "SANS.TTF"`, in ZPL with its memory, `"E:SANS.TTF"` (`E:` is the
//! flash, `R:` the ram, `B:` a card). The size is `size_pt`, 4 to 200 points of 1/72 inch, or in ZPL
//! `height_mm`; there is no default, and the scales are refused. `size_pt` is for such a font only (and
//! for a text drawn by the service).
//!
//! ## A text drawn by the service
//!
//! The way out for a printer on which the letters cannot be had: neither a code page of its own has them,
//! nor does it take a font. With `"render": "service"` the service draws this one text and sends it as a
//! picture, by the same command as an `image`; every other item stays the printer's own command. It takes
//! more bytes and more time than a text the printer makes (`"render": "printer"`, the default).
//!
//! ```json
//! {"kind": "text", "x_mm": 2, "y_mm": 2, "render": "service", "font": "sans", "size_pt": 9,
//!  "width_mm": 54, "lines": 2, "text": "Сир «Їжак» єдиний"}
//! ```
//!
//! | field | values | default |
//! |---|---|---|
//! | `font` | `sans`, `sans-bold`, `mono`, `mono-bold` (built in: DejaVu Sans, DejaVu Sans Mono), or the name of a TrueType file in the fonts folder of the service's settings (`fonts_dir`), `NAME.ttf`. `GET /v2/printers` lists them | `sans` |
//! | `size_pt` | 4 to 200 points of 1/72 inch. `scale_x`, `scale_y` and `height_mm` are refused | required |
//! | `width_mm` | the box **the service** wraps the text to: at spaces, and a word that is wider than it anywhere | none: a line for each line of the text, as wide as it is |
//! | `lines` | with `width_mm` only: 1 to 50, the most there may be | as many as there is place for on the label |
//! | `align` | with `width_mm` only | `left` |
//! | `overflow` | with `width_mm` only, for a text with more lines than that: `cut` (its first lines are printed, and [`texts_cut`](super::JobAnswer::texts_cut) of the answer counts such texts), `refuse` | `cut` |
//! | `rotate` | the picture turned clockwise | 0 |
//!
//! `x_mm` and `y_mm` are **the top left corner of the picture as it lies on the label**, whichever way it
//! is turned. The picture must be on the label whole, and is as wide as the box. A line feed in the text
//! begins a new line; another control character is refused. A letter the font lacks is replaced or
//! refused as `unencodable` of the profile says, as one a code page lacks. A letter wider than the box is
//! refused.
//!
//! ## A test label
//!
//! `POST /v2/label/test` prints a label that shows whether a printer is set up right:
//!
//! ```json
//! {"schema_version": 2, "printer": "shelf", "mode": "wait", "job_id": "test-1",
//!  "label": {"width_mm": 58, "height_mm": 40}, "fonts": ["SANS.TTF"]}
//! ```
//!
//! `label` is the [`Stock`], without items; it may be left out for a printer whose size the service's
//! settings say. `fonts`: TrueType fonts loaded into the printer, by the names a `text` has them by, at most
//! 4 ([`MAX_TEST_FONTS`]). From the top down it has, as far as there is place, and nothing after what does
//! not fit:
//!
//! 1. a frame a millimetre inside every edge;
//! 2. the size, the `dpi` and the language, as the request has them;
//! 3. four Ukrainian words in the code page of the profile; with `tspl` also in each page there is, with its
//!    name before them;
//! 4. the same drawn by the service in `sans`, 10 points high, after the word «служба»;
//! 5. the same in each of `fonts`, 10 points high;
//! 6. a Code 128 (`TEST-128`), a DataMatrix and a QR code (`TEST`).
//!
//! A line that is too long has fewer of the words. A label on which not even the second fits is refused
//! `bad_request`. It is a job like any label, and `POST /v2/label/test/preview` has its commands. What a
//! page lacks is replaced, also with `unencodable` `refuse`; `substituted` tells of the profile's page only.
//!
//! ## Preview
//!
//! `POST /v2/label/preview` takes the same body and answers what the printer would get
//! ([`LabelPreview`]), a picture's dots as `<1024 bytes>`. Of a batch it has the first two records, and
//! how many more there are. Nothing is printed, queued or remembered.

use std::collections::BTreeMap;
use std::ops::RangeInclusive;

use serde::{Deserialize, Serialize};

pub use super::BarcodeText;
use super::{Connection, Mode, StuckJob, Substituted, Unencodable};
use crate::Align;

/// How many items a label may have.
pub const ITEMS: RangeInclusive<usize> = 1..=200;

/// How many records a batch may have.
pub const RECORDS: RangeInclusive<usize> = 1..=1000;

/// The most bytes a batch may come to, all its labels together.
pub const MAX_BATCH_BYTES: usize = 4 * 1024 * 1024;

/// The item kinds (the `kind` of a [`LabelItem`]).
pub const ITEM_KINDS: &[&str] = &[
    "text",
    "barcode",
    "qr",
    "datamatrix",
    "pdf417",
    "image",
    "line",
    "box",
];

/// What the width and the height of a label may be, in millimetres.
pub const SIDE_MM: RangeInclusive<f64> = 10.0..=300.0;

pub const GAP_MM: RangeInclusive<f64> = 0.0..=20.0;

/// `gap_mm` when it is left out.
pub const DEFAULT_GAP_MM: f64 = 2.0;

/// What `feed_mm` may be.
pub const FEED_MM: RangeInclusive<f64> = 0.0..=100.0;

/// What `offset_x_mm` and `offset_y_mm` may be.
pub const OFFSET_MM: RangeInclusive<f64> = -20.0..=20.0;

/// What `direction` may be.
pub const DIRECTIONS: RangeInclusive<u8> = 0..=1;

pub const COPIES: RangeInclusive<u16> = 1..=999;

/// What `cut_every` may be.
pub const CUT_EVERY: RangeInclusive<u16> = 1..=999;

/// The dots per inch a label printer may have.
pub const DPI: &[u16] = &[203, 300, 600];

pub const DEFAULT_DPI: u16 = 203;

/// What the `rotate` of an item may be.
pub const ROTATIONS: &[u16] = &[0, 90, 180, 270];

/// What `scale_x` and `scale_y` of a `text` may be.
pub const SCALES: RangeInclusive<u8> = 1..=10;

/// What `height_mm` of a `text` may be.
pub const LETTER_MM: RangeInclusive<f64> = 1.5..=100.0;

/// What `size_pt` of a `text` may be.
pub const SIZE_PT: RangeInclusive<u8> = 4..=200;

/// The longest file of a font that is loaded into a printer.
pub const MAX_FONT_BYTES: usize = 4 * 1024 * 1024;

/// The longest body of `POST /v2/label/font`: such a file in base64, and the rest of the request.
pub const MAX_FONT_BODY_BYTES: usize = 6 * 1024 * 1024;

/// How many loaded fonts a test label shows.
pub const MAX_TEST_FONTS: usize = 4;

/// What `lines` of a `text` may be.
pub const LINES: RangeInclusive<u16> = 1..=50;

/// What `height_mm` of a `barcode` and of a `pdf417` may be.
pub const BARCODE_MM: RangeInclusive<f64> = 1.0..=300.0;

pub const DEFAULT_BARCODE_MM: f64 = 10.0;

/// What the `module` of a `barcode` may be, in dots.
pub const MODULES: RangeInclusive<u8> = 1..=10;

/// The `module` of a `barcode` and of a `pdf417`.
pub const DEFAULT_MODULE: u8 = 2;

/// What the `module` of a `pdf417` may be, in dots.
pub const PDF417_MODULES: RangeInclusive<u8> = 2..=9;

/// How many characters a `pdf417` may have: of any of them so many fit.
pub const PDF417_CHARS: RangeInclusive<usize> = 1..=1000;

/// How many characters a `datamatrix` may have: of any of them so many fit.
pub const DATAMATRIX_CHARS: RangeInclusive<usize> = 1..=1556;

/// The separator of GS1 data.
pub const GS: char = '\u{1D}';

/// What the `cell` of a `qr` and the `module` of a `datamatrix` may be, in dots.
pub const CELLS: RangeInclusive<u8> = 1..=10;

pub const DEFAULT_CELL: u8 = 4;

/// What `thickness_mm` of a `box` may be.
pub const THICKNESS_MM: RangeInclusive<f64> = 0.1..=30.0;

pub const DEFAULT_THICKNESS_MM: f64 = 0.3;

// ── the request: strict ──────────────────────────────────────────────────────

/// `POST /v2/label` and `POST /v2/label/preview`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LabelRequest {
    pub schema_version: u32,
    pub printer: LabelPrinterRef,
    pub mode: Mode,
    /// As [`super::PrintRequest::wait_ms`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_ms: Option<u64>,
    /// As [`super::PrintRequest::job_id`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
    pub label: Label,
}

/// `POST /v2/label/font` and `POST /v2/label/font/preview`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FontRequest {
    pub schema_version: u32,
    pub printer: LabelPrinterRef,
    pub mode: Mode,
    /// As [`super::PrintRequest::wait_ms`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_ms: Option<u64>,
    /// As [`super::PrintRequest::job_id`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
    pub font: Font,
}

/// `POST /v2/label/test` and `POST /v2/label/test/preview`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TestLabelRequest {
    pub schema_version: u32,
    pub printer: LabelPrinterRef,
    pub mode: Mode,
    /// As [`super::PrintRequest::wait_ms`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_ms: Option<u64>,
    /// As [`super::PrintRequest::job_id`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
    /// It may be left out for a printer whose size the service's settings say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<Stock>,
    /// TrueType fonts loaded into the printer, by the names a `text` has them by: at most
    /// [`MAX_TEST_FONTS`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fonts: Option<Vec<String>>,
}

/// A TrueType font in the printer's memory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Font {
    pub action: FontAction,
    /// What the printer calls it: `SANS.TTF`.
    pub name: String,
    /// Default `flash`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory: Option<FontMemory>,
    /// With `load` only: its file in base64, at most [`MAX_FONT_BYTES`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FontAction {
    Load,
    Delete,
}

/// Where in the printer a font is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FontMemory {
    /// It stays when the printer is switched off.
    #[default]
    Flash,
    Ram,
}

/// The printer of a label: one the service's settings name, or a description.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum LabelPrinterRef {
    Name(String),
    Described(LabelPrinter),
}

/// A label printer, described whole.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LabelPrinter {
    /// Any but `windows_driver`.
    pub connection: Connection,
    pub label_profile: LabelProfile,
}

/// What a label printer understands (the table is in the module's docs).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LabelProfile {
    pub language: LabelLanguage,
    /// One of [`DPI`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dpi: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code_page: Option<LabelCodePage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub density: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speed: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unencodable: Option<Unencodable>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check_before_print: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_stuck_job: Option<StuckJob>,
}

impl LabelProfile {
    /// The language, and nothing else said.
    pub fn of(language: LabelLanguage) -> LabelProfile {
        LabelProfile {
            language,
            dpi: None,
            code_page: None,
            density: None,
            speed: None,
            unencodable: None,
            check_before_print: None,
            queue_stuck_job: None,
        }
    }
}

/// The language a label printer speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LabelLanguage {
    Tspl,
    Zpl,
}

impl LabelLanguage {
    /// The language as it is written in JSON and in the service's settings.
    pub fn name(self) -> &'static str {
        match self {
            LabelLanguage::Tspl => "tspl",
            LabelLanguage::Zpl => "zpl",
        }
    }
}

/// How the letters of a label are sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LabelCodePage {
    Cp1251,
    Cp866,
    Utf8,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Label {
    /// One of [`SIDE_MM`]. It may be left out for a printer whose stock the service's settings say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width_mm: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height_mm: Option<f64>,
    /// Default `gap`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media: Option<Media>,
    /// One of [`GAP_MM`] (default [`DEFAULT_GAP_MM`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gap_mm: Option<f64>,
    /// `continuous` only: one of [`FEED_MM`] (default 0).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feed_mm: Option<f64>,
    /// One of [`COPIES`] (default 1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copies: Option<u16>,
    /// One of [`OFFSET_MM`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset_x_mm: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset_y_mm: Option<f64>,
    /// One of [`DIRECTIONS`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direction: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_print: Option<AfterPrint>,
    /// With `after_print` `cut` only (default `full`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cut: Option<LabelCut>,
    /// With `after_print` `cut` only: one of [`CUT_EVERY`] (default 1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cut_every: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub print_mode: Option<PrintMode>,
    /// [`ITEMS`] of them.
    pub items: Vec<LabelItem>,
    /// [`RECORDS`] of them: a batch, with a label for each. Without `copies`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub records: Option<Vec<Record>>,
}

/// The labels that are in a printer and how it handles them: each field as that of a [`Label`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Stock {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width_mm: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height_mm: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media: Option<Media>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gap_mm: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset_x_mm: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset_y_mm: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direction: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_print: Option<AfterPrint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cut: Option<LabelCut>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cut_every: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub print_mode: Option<PrintMode>,
}

impl Stock {
    /// One label of it with these items.
    pub fn label(self, items: Vec<LabelItem>) -> Label {
        Label {
            width_mm: self.width_mm,
            height_mm: self.height_mm,
            media: self.media,
            gap_mm: self.gap_mm,
            feed_mm: None,
            copies: None,
            offset_x_mm: self.offset_x_mm,
            offset_y_mm: self.offset_y_mm,
            direction: self.direction,
            after_print: self.after_print,
            cut: self.cut,
            cut_every: self.cut_every,
            print_mode: self.print_mode,
            items,
            records: None,
        }
    }
}

/// What one label of a batch has in the `field`s of the items.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Record {
    /// One of [`COPIES`] (default 1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copies: Option<u16>,
    /// By the names the items call them by. One that no item names is passed over.
    pub values: BTreeMap<String, String>,
}

/// How a printer sees where a label ends.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Media {
    #[default]
    Gap,
    BlackMark,
    /// It does not: the paper has no end of a label.
    Continuous,
}

/// What a printer does when a label is printed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AfterPrint {
    /// It stops where the label is torn off.
    Tear,
    /// It takes the label off its backing, and waits until the label is taken.
    Peel,
    /// It cuts.
    Cut,
}

/// How a label is cut off.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LabelCut {
    #[default]
    Full,
    /// It hangs on by a bit. TSPL only.
    Partial,
}

/// What makes the letters black.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrintMode {
    /// The paper itself.
    DirectThermal,
    /// A ribbon.
    ThermalTransfer,
}

/// One thing on a label. Its corner is at `x_mm`, `y_mm`. What a `line` and a `box` have not, the others
/// have one of: their own `text` or `data`, or in a batch the `field` it is in.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum LabelItem {
    Text {
        x_mm: f64,
        y_mm: f64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        field: Option<String>,
        /// Who makes the letters (default `printer`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        render: Option<TextRender>,
        /// The printer's own name of it; with `render` `service`, one of the service's fonts.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        font: Option<String>,
        /// One of [`SCALES`] (default 1).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scale_x: Option<u8>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scale_y: Option<u8>,
        /// ZPL only, instead of the scales: one of [`LETTER_MM`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        height_mm: Option<f64>,
        /// Of a TrueType font and with `render` `service` only, instead of the scales: one of
        /// [`SIZE_PT`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        size_pt: Option<u8>,
        /// The text is wrapped to it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        width_mm: Option<f64>,
        /// With `width_mm` only: one of [`LINES`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lines: Option<u16>,
        /// With `width_mm` only (default `left`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        align: Option<Align>,
        /// With `render` `service` and `width_mm` only (default `cut`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        overflow: Option<Overflow>,
        /// One of [`ROTATIONS`] (default 0).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rotate: Option<u16>,
    },
    Barcode {
        x_mm: f64,
        y_mm: f64,
        symbology: Symbology,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        data: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        field: Option<String>,
        /// One of [`BARCODE_MM`] (default [`DEFAULT_BARCODE_MM`]).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        height_mm: Option<f64>,
        /// Default `below`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<BarcodeText>,
        /// One of [`MODULES`] (default [`DEFAULT_MODULE`]).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        module: Option<u8>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rotate: Option<u16>,
    },
    Qr {
        x_mm: f64,
        y_mm: f64,
        /// At most [`Ecc::max_bytes`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        data: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        field: Option<String>,
        /// One of [`CELLS`] (default [`DEFAULT_CELL`]).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cell: Option<u8>,
        /// Default `M`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ecc: Option<Ecc>,
        /// With ZPL 0 only.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rotate: Option<u16>,
    },
    Datamatrix {
        x_mm: f64,
        y_mm: f64,
        /// [`DATAMATRIX_CHARS`] of them. A [`GS`] at the beginning makes it a GS1 code.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        data: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        field: Option<String>,
        /// One of [`CELLS`] (default [`DEFAULT_CELL`]).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        module: Option<u8>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rotate: Option<u16>,
    },
    Pdf417 {
        x_mm: f64,
        y_mm: f64,
        /// [`PDF417_CHARS`] of them.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        data: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        field: Option<String>,
        /// One of [`PDF417_MODULES`] (default [`DEFAULT_MODULE`]).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        module: Option<u8>,
        /// The whole code: one of [`BARCODE_MM`] (default [`DEFAULT_BARCODE_MM`]).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        height_mm: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rotate: Option<u16>,
    },
    Image {
        x_mm: f64,
        y_mm: f64,
        /// As [`super::Item::Image`]'s.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        data: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        field: Option<String>,
        /// The widest it may be, before it is turned (default: what is left of the label).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        width_mm: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rotate: Option<u16>,
    },
    Line {
        x_mm: f64,
        y_mm: f64,
        width_mm: f64,
        height_mm: f64,
    },
    Box {
        x_mm: f64,
        y_mm: f64,
        width_mm: f64,
        height_mm: f64,
        /// One of [`THICKNESS_MM`] (default [`DEFAULT_THICKNESS_MM`]).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thickness_mm: Option<f64>,
    },
}

impl LabelItem {
    /// The item's `kind` as it is written in JSON.
    pub fn kind(&self) -> &'static str {
        match self {
            LabelItem::Text { .. } => "text",
            LabelItem::Barcode { .. } => "barcode",
            LabelItem::Qr { .. } => "qr",
            LabelItem::Datamatrix { .. } => "datamatrix",
            LabelItem::Pdf417 { .. } => "pdf417",
            LabelItem::Image { .. } => "image",
            LabelItem::Line { .. } => "line",
            LabelItem::Box { .. } => "box",
        }
    }
}

/// Who makes the letters: of a `text` of a label, or of a receipt's lines
/// ([`Profile::text`](super::Profile::text)).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TextRender {
    /// The printer, in a font of its own or one loaded into it.
    #[default]
    Printer,
    /// The service: the text goes as a picture.
    Service,
}

/// What becomes of a text with more lines than there is place for.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Overflow {
    /// The first lines are printed, and the answer says so ([`super::JobAnswer::texts_cut`]).
    #[default]
    Cut,
    /// The label is refused.
    Refuse,
}

/// The bar codes of a label.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Symbology {
    Code128,
    Code39,
    Ean13,
    Ean8,
    Upca,
    /// Interleaved 2 of 5.
    Itf,
    Code93,
    /// The code of a box of goods, 14 digits.
    Itf14,
    /// Code 128 with the data of GS1.
    #[serde(rename = "gs1_128")]
    Gs1128,
}

/// How much of a QR code may be spoilt before it cannot be read, from the least to the most.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Ecc {
    L,
    #[default]
    M,
    Q,
    H,
}

impl Ecc {
    /// The most bytes a QR code of this level holds.
    pub fn max_bytes(self) -> usize {
        match self {
            Ecc::L => 2953,
            Ecc::M => 2331,
            Ecc::Q => 1663,
            Ecc::H => 1273,
        }
    }
}

// ── the answer: open ─────────────────────────────────────────────────────────

/// What a label printer would get (`POST /v2/label/preview`, `POST /v2/label/font/preview`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LabelPreview {
    pub schema_version: u32,
    /// The commands, with the letters as they are printed; the dots of a picture and the file of a font
    /// are only counted: `<1024 bytes>`. Of a batch, the first two records and a line about the others:
    /// `… 198 more records`.
    pub commands: String,
    /// How many bytes it is; of a batch, the whole of it.
    pub bytes: usize,
    /// As [`super::JobAnswer::substituted`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub substituted: Option<Substituted>,
    /// As [`super::JobAnswer::texts_cut`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub texts_cut: Option<usize>,
}
