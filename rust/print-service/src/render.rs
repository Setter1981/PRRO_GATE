//! Laying a job out for one printer, and turning the layout into ESC/POS bytes.
//!
//! This happens when the service ACCEPTS a job, so what the printer cannot print is refused
//! before anything is queued: a character outside the printer's code page, a QR on a printer
//! without QR, an invalid item. `cut` and `drawer` on a printer without them are skipped and
//! reported.
//!
//! Two steps, one layout:
//!
//! * **the layout** ([`layout`], [`Layout`]) — the job on the printer's character grid, the
//!   same for every output method: `text` word-wrapped to the line (half the line for double
//!   width), `pair` with its parts at the two edges, `rule` filling the line, the QR items, the
//!   feeds, the cut and drawer the printer has, and the items it skipped. Every letter is one
//!   character of the grid.
//! * **the output** — [`render`] turns the layout into ESC/POS bytes (the methods that send the
//!   printer's own commands; the code page is checked here, character by character, and a line the
//!   service draws goes as a picture, with every letter at its place of the grid); the drawing
//!   plan of a Windows driver (`crate::plan`) draws the same layout on the driver's page.
//!
//! [`render`] lays out and encodes item by item, so the refusal names the first item that cannot
//! be printed, whichever of the two steps refuses it.
//!
//! The items are version 2's, which has all of version 1's; the functions that take version 1's
//! ([`layout`], [`render`], [`drawing_layout`]) print them as they are, with nothing around them.

use print_contract::v2::{
    self, Barcode, BarcodeText, Beep, Images, StoredLogo, DEFAULT_BARCODE_HEIGHT,
};
use print_contract::{reason, Align, Cut, Item, Method, Qr, Size, SkippedItem, MAX_QR_DATA_BYTES};

use crate::caps::Capabilities;
use crate::codepage::CodePage;
use crate::drawn::GridLine;
use crate::picture::{self, Picture, Way};
use crate::plan::qr_matrix;
use crate::{code128, image, table};

/// The ESC/POS commands the service emits.
///
/// Init, code page, alignment, print mode, feed and the drawer pulse are the common ESC/POS
/// commands that receipt printers' command tables (an Epson TM-T88 class printer's, for one)
/// have: init 1B40, code page 1B74nn, left / center / right 1B61nn, print mode (normal, bold,
/// double height, double width) 1B21nn, feed n lines 1B64nn, drawer pulse 1B70005000. They are
/// constants here, not looked up in a printer profile: the dozen bytes are clearer that way. The
/// cut and the QR need more care — see [`cut`] and [`qr`].
pub mod esc {
    use print_contract::v2::{Beep, DensityCommand, StoredLogo};
    use print_contract::{Align, Cut, Size};

    /// `ESC @` — reset the printer to its defaults.
    pub const INIT: [u8; 2] = [0x1B, 0x40];
    /// Line feed: prints the line.
    pub const LF: u8 = 0x0A;
    /// `ESC p 0 80 0` — a pulse on drawer pin 2: 160 ms on (`t2 < t1`: the off time is `t1`).
    pub const DRAWER: [u8; 5] = [0x1B, 0x70, 0x00, 0x50, 0x00];

    /// `GS W nL nH` — the width of the print area in dots, the low byte first (in the printer's
    /// horizontal motion units, which `ESC @` makes a dot). It counts from the start of a line.
    pub fn print_area(dots: u16) -> [u8; 4] {
        let [low, high] = dots.to_le_bytes();
        [0x1D, 0x57, low, high]
    }

    /// The bytes of a job that told the printer this print area, as they would be had it not; `None`:
    /// the job does not begin with it.
    pub fn without_print_area(job: &[u8], dots: u16) -> Option<Vec<u8>> {
        let rest = job.strip_prefix(&INIT)?.strip_prefix(&print_area(dots))?;
        Some([&INIT[..], rest].concat())
    }

    /// `ESC t n` — select the character code table.
    pub fn code_page(n: u8) -> [u8; 3] {
        [0x1B, 0x74, n]
    }

    /// `ESC a n` — justification (applies from the start of the next line).
    pub fn align(a: Align) -> [u8; 3] {
        let n = match a {
            Align::Left => 0,
            Align::Center => 1,
            Align::Right => 2,
        };
        [0x1B, 0x61, n]
    }

    /// `ESC ! n` — print mode: bit 3 emphasized (bold), bit 4 double height, bit 5 double
    /// width; font A.
    pub fn mode(bold: bool, size: Size) -> [u8; 3] {
        let mut n = if bold { 0x08 } else { 0x00 };
        n |= match size {
            Size::Normal => 0x00,
            Size::DoubleHeight => 0x10,
            Size::DoubleWidth => 0x20,
            Size::Double => 0x30,
        };
        [0x1B, 0x21, n]
    }

    /// `ESC d n` — print and feed `n` lines.
    pub fn feed(n: u8) -> [u8; 3] {
        [0x1B, 0x64, n]
    }

    /// `GS V 66 0` (partial) / `GS V 65 0` (full): function B — the printer first feeds the
    /// paper to its cutting position, then cuts, so the last printed line is not left under
    /// the cutter. (Function A, `GS V 1`, cuts where the paper is and leaves the job's last
    /// lines inside the printer; a form like `1D 56 00 01` adds a stray byte.) `None` for a
    /// printer without a cutter.
    pub fn cut(kind: Cut) -> Option<[u8; 4]> {
        match kind {
            Cut::None => None,
            Cut::Partial => Some([0x1D, 0x56, 0x42, 0x00]),
            Cut::Full => Some([0x1D, 0x56, 0x41, 0x00]),
        }
    }

    /// A QR code with the printer's own QR engine (`GS ( k`, Epson's function codes 165, 167,
    /// 169, 180, 181): model 2, module size `size` dots, error correction M, store `data`,
    /// print. The commands are Epson's ESC/POS reference; older printer command tables often
    /// lack them.
    pub fn qr(data: &[u8], size: u8) -> Vec<u8> {
        let mut v = Vec::with_capacity(data.len() + 40);
        v.extend_from_slice(&[0x1D, 0x28, 0x6B, 0x04, 0x00, 0x31, 0x41, 0x32, 0x00]);
        v.extend_from_slice(&[0x1D, 0x28, 0x6B, 0x03, 0x00, 0x31, 0x43, size]);
        v.extend_from_slice(&[0x1D, 0x28, 0x6B, 0x03, 0x00, 0x31, 0x45, 0x31]);
        let n = data.len() + 3;
        v.extend_from_slice(&[
            0x1D,
            0x28,
            0x6B,
            (n & 0xFF) as u8,
            (n >> 8) as u8,
            0x31,
            0x50,
            0x30,
        ]);
        v.extend_from_slice(data);
        v.extend_from_slice(&[0x1D, 0x28, 0x6B, 0x03, 0x00, 0x31, 0x51, 0x30]);
        v
    }

    /// `ESC M 1` — the small font, font B.
    pub const FONT_B: [u8; 3] = [0x1B, 0x4D, 1];
    /// `ESC M 0` — the usual one. `ESC !` chooses a font too: sent after it.
    pub const FONT_A: [u8; 3] = [0x1B, 0x4D, 0];

    /// `GS ! n` — letters `width` times as wide and `height` times as high, 1 to 8 each: one less
    /// in the high and in the low four bits. Each of these four settings is taken back after its
    /// item: a printer may not count `ESC !` as the end of it.
    pub fn scale(width: u8, height: u8) -> [u8; 3] {
        [0x1D, 0x21, (width - 1) << 4 | (height - 1)]
    }

    /// `ESC - n` — underlining on, one dot thick, or off.
    pub fn underline(on: bool) -> [u8; 3] {
        [0x1B, 0x2D, u8::from(on)]
    }

    /// `GS B n` — white letters on black, or not.
    pub fn inverse(on: bool) -> [u8; 3] {
        [0x1D, 0x42, u8::from(on)]
    }

    /// `ESC E n` — bold, or not, inside a line.
    pub fn bold(on: bool) -> [u8; 3] {
        [0x1B, 0x45, u8::from(on)]
    }

    /// The logo `number` (1 to 255) of the printer's memory, at its own size. `FS p n 0`; or
    /// `GS ( L 6 0 48 69 kc1 kc2 1 1`, where a logo is kept under two characters, each of space to
    /// `~`: they are counted from two spaces up, the second one first (1 is 32 32, 2 is 32 33,
    /// 95 is 32 126, 96 is 33 32).
    pub fn logo(how: StoredLogo, number: u8) -> Vec<u8> {
        let n = number.saturating_sub(1);
        match how {
            StoredLogo::None => Vec::new(),
            StoredLogo::FsP => vec![0x1C, 0x70, number, 0],
            StoredLogo::GsParenL => {
                let key = [32 + n / 95, 32 + n % 95];
                vec![0x1D, 0x28, 0x4C, 6, 0, 48, 69, key[0], key[1], 1, 1]
            }
        }
    }

    /// A Code 128 bar code with the printer's own engine: `GS H n` (the data below the bars, or
    /// not), `GS h n` (the height), `GS w n` (the dots of a module), `GS k 73 n d…` with `data` as
    /// `code128::native` writes it.
    pub fn barcode(data: &[u8], size: u8, height: u8, text: bool) -> Vec<u8> {
        let mut v = vec![0x1D, 0x48, if text { 2 } else { 0 }];
        v.extend([0x1D, 0x68, height, 0x1D, 0x77, size]);
        v.extend([0x1D, 0x6B, 73, data.len() as u8]);
        v.extend_from_slice(data);
        v
    }

    /// A beep the printer's way: the character BEL, or `ESC B n t` (two beeps, each 2 × 50 ms or
    /// 2 × 100 ms long, as the printer has it).
    pub fn beep(how: Beep) -> &'static [u8] {
        match how {
            Beep::None => &[],
            Beep::Bel => &[0x07],
            Beep::EscB => &[0x1B, 0x42, 2, 2],
        }
    }

    /// How dark to print: `GS ( K 2 0 49 m`, where `m` below zero is 256 less, or `DC2 # n`.
    pub fn density(command: DensityCommand, n: i16) -> Vec<u8> {
        let n = n.to_le_bytes()[0];
        match command {
            DensityCommand::None => Vec::new(),
            DensityCommand::GsParenK => vec![0x1D, 0x28, 0x4B, 2, 0, 49, n],
            DensityCommand::Dc2Hash => vec![0x12, 0x23, n],
        }
    }
}

/// Why a job is refused at acceptance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub code: &'static str,
    pub text: String,
    pub item_index: Option<usize>,
    pub character: Option<char>,
    /// Of a batch of labels, which has at most a thousand.
    pub record_index: Option<u16>,
}

impl Refusal {
    pub fn new(code: &'static str, text: impl Into<String>) -> Refusal {
        Refusal {
            code,
            text: text.into(),
            item_index: None,
            record_index: None,
            character: None,
        }
    }

    pub(crate) fn item(code: &'static str, index: usize, text: impl Into<String>) -> Refusal {
        Refusal {
            item_index: Some(index),
            ..Refusal::new(code, format!("item {index}: {}", text.into()))
        }
    }

    /// This refusal, of the record `index` of a batch of labels.
    pub(crate) fn in_record(self, index: usize) -> Refusal {
        Refusal {
            text: format!("record {index}: {}", self.text),
            record_index: u16::try_from(index).ok(),
            ..self
        }
    }
}

/// A job laid out for a printer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rendered {
    pub bytes: Vec<u8>,
    pub skipped: Vec<SkippedItem>,
}

/// QR module sizes `GS ( k` accepts.
pub const QR_SIZES: std::ops::RangeInclusive<u8> = 1..=16;

/// A job on the printer's character grid: what every output method prints.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Layout {
    /// The grid's width in characters (the printer's `chars_per_line`).
    pub chars_per_line: u16,
    pub blocks: Vec<Block>,
    /// The items the printer cannot do and that were left out (`cut`, `drawer`).
    pub skipped: Vec<SkippedItem>,
}

/// What a version 2 `text` may have beside its size.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Look {
    /// How many times as wide and as high the letters are; the block's `size` is `normal` then.
    pub scale: Option<(u8, u8)>,
    pub underline: bool,
    pub inverse: bool,
}

impl Look {
    /// How many times as wide and as high the letters are, by the scale or by `size`.
    pub fn times(&self, size: Size) -> (u8, u8) {
        self.scale.unwrap_or(match size {
            Size::Normal => (1, 1),
            Size::DoubleHeight => (1, 2),
            Size::DoubleWidth => (2, 1),
            Size::Double => (2, 2),
        })
    }
}

/// One item, laid out. `index` is the item's index in the job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Block {
    /// Lines of the grid in one print mode: a `text` item (wrapped to the line, half the line
    /// for double width; the alignment is applied when the line is printed), or a `pair` (its
    /// lines are full-width, left-aligned, normal size).
    Lines {
        index: usize,
        align: Align,
        bold: bool,
        size: Size,
        /// In the small font: how many of its characters the line has.
        condensed: Option<u16>,
        look: Look,
        lines: Vec<String>,
    },
    /// A `table` item, line by line; `condensed` as above.
    Table {
        index: usize,
        condensed: Option<u16>,
        lines: Vec<table::Line>,
    },
    /// An `image` item in its dots.
    Image { align: Align, picture: Picture },
    /// A logo of the printer's memory.
    Logo { number: u8 },
    /// A `rule`: `line` is `ch` the grid's whole width.
    Rule {
        index: usize,
        ch: char,
        line: String,
    },
    /// A `qr` item: its data and module size (the item's, or the printer's default).
    Qr {
        index: usize,
        data: String,
        size: u8,
    },
    /// A `barcode` item: its data, the dots of a module, the height in dots, and what is printed
    /// as letters under the bars, line by line.
    Barcode {
        index: usize,
        data: String,
        size: u8,
        height: u8,
        text: Vec<String>,
    },
    /// The printer beeps.
    Beep,
    /// Paper feed, in lines.
    Feed { lines: u8 },
    /// A cut of a printer that has a cutter (`kind` is never `none`).
    Cut { kind: Cut },
    /// A drawer pulse of a printer that has a drawer.
    Drawer,
    /// A few words in every code page, for a test sheet ([`Frame::code_pages_before`]).
    CodePages,
}

/// Lay `items` out for a printer with `caps`, without a code page: the grid, as every method
/// prints it. Invalid items are refused (with their index); the characters are not checked
/// against a code page here — [`render`] does that for the methods that send bytes.
pub fn layout(items: &[Item], caps: &Capabilities) -> Result<Layout, Refusal> {
    lay_out(&of_version_2(items), caps, &Frame::default(), |_| Ok(()))
}

/// Version 1's items as version 2 has them.
fn of_version_2(items: &[Item]) -> Vec<v2::Item> {
    items.iter().cloned().map(v2::Item::from).collect()
}

/// What is added around a job's items, never instead of them: by a described printer's profile,
/// paper fed before its first item and after its last, and a cut at the very end; by the request, a
/// beep; on a test sheet, the code pages.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Frame {
    pub feed_before: u8,
    pub feed_after: u8,
    pub cut_after: bool,
    /// After the last item that prints something. A printer without a beep does nothing for it.
    pub beep: bool,
    /// [`Block::CodePages`] before the item of this index.
    pub code_pages_before: Option<usize>,
}

/// Whether an item puts something on the paper of a printer with `caps`.
fn prints(item: &v2::Item, caps: &Capabilities) -> bool {
    use v2::Item::{Barcode, Cut, Drawer, Feed, Image, Logo, Pair, Qr, Rule, Table, Text};
    match item {
        Text { .. } | Pair { .. } | Rule { .. } | Table { .. } | Qr { .. } | Barcode { .. } => true,
        Image { .. } => caps.image == Images::Picture,
        Logo { .. } => caps.stored_logo != StoredLogo::None,
        Feed { .. } | Cut {} | Drawer {} => false,
    }
}

/// Lay `items` out with `frame` around them. A cut the printer cannot do is skipped as a `cut`
/// item is, with the index after the last item.
///
/// `each` is called on every block as soon as it is laid out: a refusal of `each` is the job's
/// refusal, so an output step that refuses item by item names the first item it cannot print,
/// before a later item's layout refusal.
fn lay_out(
    items: &[v2::Item],
    caps: &Capabilities,
    frame: &Frame,
    mut each: impl FnMut(&Block) -> Result<(), Refusal>,
) -> Result<Layout, Refusal> {
    let mut blocks = Vec::with_capacity(items.len());
    let mut skipped = Vec::new();
    let mut put = |block: Block| -> Result<(), Refusal> {
        each(&block)?;
        blocks.push(block);
        Ok(())
    };
    let mut add = |index: usize, item: &v2::Item| -> Result<Option<Block>, Refusal> {
        let block = lay_out_item(index, item, caps)?;
        if block.is_none() {
            skipped.push(SkippedItem {
                index,
                kind: item.kind().into(),
            });
        }
        Ok(block)
    };
    // The beep comes before the item of this index.
    let after_the_last = || {
        let last = items.iter().rposition(|item| prints(item, caps));
        last.map_or(0, |last| last + 1)
    };
    let beep_at = (frame.beep && caps.beep != Beep::None).then(after_the_last);
    if frame.feed_before > 0 {
        put(Block::Feed {
            lines: frame.feed_before,
        })?;
    }
    for (index, item) in items.iter().enumerate() {
        if beep_at == Some(index) {
            put(Block::Beep)?;
        }
        if frame.code_pages_before == Some(index) {
            put(Block::CodePages)?;
        }
        if let Some(block) = add(index, item)? {
            put(block)?;
        }
    }
    let after = items.len();
    if beep_at == Some(after) {
        put(Block::Beep)?;
    }
    if frame.feed_after > 0 {
        put(Block::Feed {
            lines: frame.feed_after,
        })?;
    }
    if frame.cut_after {
        if let Some(block) = add(after, &v2::Item::Cut {})? {
            put(block)?;
        }
    }
    Ok(Layout {
        chars_per_line: caps.chars_per_line,
        blocks,
        skipped,
    })
}

/// One item on the grid; `None`: the printer cannot do it and it is skipped (`cut`, `drawer`,
/// `image`, `logo`).
fn lay_out_item(
    index: usize,
    item: &v2::Item,
    caps: &Capabilities,
) -> Result<Option<Block>, Refusal> {
    use v2::Item;
    let full = usize::from(caps.chars_per_line);
    let small = |condensed: &bool| condensed.then_some(caps.chars_per_line_condensed);
    let block = match item {
        Item::Text {
            text,
            align,
            bold,
            size,
            condensed,
            width,
            height,
            underline,
            inverse,
        } => {
            let condensed = small(condensed);
            let full = condensed.map_or(full, usize::from);
            let scaled = width.is_some() || height.is_some();
            let look = Look {
                scale: scaled.then(|| (width.unwrap_or(1), height.unwrap_or(1))),
                underline: *underline,
                inverse: *inverse,
            };
            let size = size.unwrap_or_default();
            let wide = usize::from(look.times(size).0);
            Block::Lines {
                index,
                align: *align,
                bold: *bold,
                size,
                condensed,
                look,
                lines: text_lines(text, full / wide),
            }
        }
        Item::Table {
            columns,
            rows,
            condensed,
        } => {
            let condensed = small(condensed);
            let lines = table::lines(columns, rows, condensed.map_or(full, usize::from));
            Block::Table {
                index,
                condensed,
                lines: lines.map_err(|e| Refusal::item(reason::BAD_REQUEST, index, e))?,
            }
        }
        Item::Image {
            data,
            align,
            width_dots,
        } => {
            // Read for every printer: a bad one is the caller's mistake wherever it goes.
            let width = width_dots.map_or(caps.dots_per_line, |n| n.min(caps.dots_per_line));
            let picture = image::picture(data, width)
                .map_err(|e| Refusal::item(reason::BAD_REQUEST, index, e))?;
            if caps.image == Images::None {
                return Ok(None);
            }
            Block::Image {
                align: *align,
                picture,
            }
        }
        Item::Logo { number } => {
            if caps.stored_logo == StoredLogo::None {
                return Ok(None);
            }
            Block::Logo {
                number: number.unwrap_or(1),
            }
        }
        Item::Pair {
            left,
            right,
            bold,
            condensed,
        } => {
            let condensed = small(condensed);
            Block::Lines {
                index,
                align: Align::Left,
                bold: *bold,
                size: Size::Normal,
                condensed,
                look: Look::default(),
                lines: pair_lines(left, right, condensed.map_or(full, usize::from)),
            }
        }
        Item::Rule { ch } => {
            let mut chars = ch.chars();
            let c = match (chars.next(), chars.next()) {
                (Some(c), None) => c,
                _ => {
                    return Err(Refusal::item(
                        reason::BAD_ITEM,
                        index,
                        format!("rule.ch must be exactly one character, got {ch:?}"),
                    ))
                }
            };
            Block::Rule {
                index,
                ch: c,
                line: c.to_string().repeat(full),
            }
        }
        Item::Qr { data, size } => {
            if caps.qr == Qr::None {
                return Err(Refusal::item(
                    reason::QR_NOT_SUPPORTED,
                    index,
                    "this printer has no QR (qr = none)",
                ));
            }
            if data.is_empty() || data.len() > MAX_QR_DATA_BYTES {
                return Err(Refusal::item(
                    reason::BAD_ITEM,
                    index,
                    format!(
                        "qr.data must be 1 to {MAX_QR_DATA_BYTES} bytes, got {}",
                        data.len()
                    ),
                ));
            }
            let size = size.unwrap_or(caps.qr_size);
            if !QR_SIZES.contains(&size) {
                return Err(Refusal::item(
                    reason::BAD_ITEM,
                    index,
                    format!("qr.size must be 1 to 16, got {size}"),
                ));
            }
            Block::Qr {
                index,
                data: data.clone(),
                size,
            }
        }
        Item::Barcode { data, height, text } => {
            let size = barcode_size(data, caps).ok_or_else(|| {
                let why = "the bar code does not fit this printer's paper";
                Refusal::item(reason::BAD_ITEM, index, why)
            })?;
            Block::Barcode {
                index,
                data: data.clone(),
                size,
                height: height.unwrap_or(DEFAULT_BARCODE_HEIGHT),
                text: match text.unwrap_or_default() {
                    BarcodeText::None => Vec::new(),
                    // The printer's own letters: how it breaks a long line is its matter.
                    BarcodeText::Below if caps.barcode == Barcode::Native => vec![data.clone()],
                    BarcodeText::Below => pieces(data, full),
                },
            }
        }
        Item::Feed { lines } => Block::Feed { lines: *lines },
        Item::Cut {} => match caps.cut {
            Cut::None => return Ok(None),
            kind => Block::Cut { kind },
        },
        Item::Drawer {} => {
            if !caps.drawer {
                return Ok(None);
            }
            Block::Drawer
        }
    };
    Ok(Some(block))
}

/// The dots of a module the bar code of `data` is printed at; `None`: the printer has no bar codes,
/// or it does not fit the paper.
pub(crate) fn barcode_size(data: &str, caps: &Capabilities) -> Option<u8> {
    let modules = match caps.barcode {
        Barcode::Native => code128::native_modules(data),
        Barcode::Raster => code128::modules(data).len() as u32,
        Barcode::None => return None,
    };
    picture::barcode_size(modules, caps.dots_per_line)
}

/// `text` in lines of `width` characters, every character kept.
pub(crate) fn pieces(text: &str, width: usize) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    chars.chunks(width).map(|c| c.iter().collect()).collect()
}

/// Lay `items` out for a printer with `caps` and encode the layout as ESC/POS bytes. Every job
/// starts with `ESC @`, the width of the print area if the printer is told it, and its code page.
pub fn render(items: &[Item], caps: &Capabilities) -> Result<Rendered, Refusal> {
    let (bytes, layout) = render_framed(&of_version_2(items), caps, &Frame::default())?;
    Ok(Rendered {
        bytes,
        skipped: layout.skipped,
    })
}

/// [`render`] with `frame` around the items (after the job's opening commands, the print area and the
/// density among them), and the layout the bytes are of.
pub fn render_framed(
    items: &[v2::Item],
    caps: &Capabilities,
    frame: &Frame,
) -> Result<(Vec<u8>, Layout), Refusal> {
    let mut out = Vec::with_capacity(256);
    out.extend_from_slice(&esc::INIT);
    if let Some(dots) = caps.print_area_dots {
        out.extend_from_slice(&esc::print_area(dots));
    }
    if let Some((command, n)) = caps.density {
        out.extend(esc::density(command, n));
    }
    out.extend_from_slice(&esc::code_page(caps.code_page_number));
    let layout = lay_out(items, caps, frame, |block| {
        escpos_block(&mut out, block, caps)
    })?;
    Ok((out, layout))
}

/// A line of text the service draws, as a picture that goes the way the printer takes pictures.
fn draw_into(
    out: &mut Vec<u8>,
    index: usize,
    line: &GridLine<'_>,
    caps: &Capabilities,
) -> Result<(), Refusal> {
    let mut letters = line.spans.iter().flat_map(|(text, _)| text.chars());
    if let Some(c) = letters.find(|c| !caps.prints(*c)) {
        let lacks = "a line the service draws";
        return Err(cannot_be_printed(index, c, lacks));
    }
    let picture = caps.mono.line(line, caps.dots_per_line);
    out.extend_from_slice(&esc::align(Align::Left));
    out.extend(picture.commands(way(caps)));
    Ok(())
}

/// How a picture other than a QR code goes.
fn way(caps: &Capabilities) -> Way {
    caps.picture.unwrap_or_default()
}

/// A line of the usual letters and nothing else.
fn plain_line<'t>(text: &'t str, align: Align, caps: &Capabilities) -> GridLine<'t> {
    GridLine {
        spans: vec![(text, false)],
        align,
        chars: caps.chars_per_line,
        times: (1, 1),
        underline: false,
        inverse: false,
    }
}

/// One block as ESC/POS bytes: the print mode once per item, then its lines. Of an item with lines the
/// service draws, those between them have the print mode of their own.
fn escpos_block(out: &mut Vec<u8>, block: &Block, caps: &Capabilities) -> Result<(), Refusal> {
    match block {
        Block::Lines {
            index,
            align,
            bold,
            size,
            condensed,
            look,
            lines,
        } => {
            for lines in lines.chunk_by(|a, b| caps.draws(a) == caps.draws(b)) {
                if caps.draws(&lines[0]) {
                    for line in lines {
                        let line = GridLine {
                            spans: vec![(line, *bold)],
                            align: *align,
                            chars: condensed.unwrap_or(caps.chars_per_line),
                            times: look.times(*size),
                            underline: look.underline,
                            inverse: look.inverse,
                        };
                        draw_into(out, *index, &line, caps)?;
                    }
                    continue;
                }
                out.extend_from_slice(&esc::align(*align));
                out.extend_from_slice(&esc::mode(*bold, *size));
                if condensed.is_some() {
                    out.extend_from_slice(&esc::FONT_B);
                }
                if let Some((width, height)) = look.scale {
                    out.extend_from_slice(&esc::scale(width, height));
                }
                if look.underline {
                    out.extend_from_slice(&esc::underline(true));
                }
                if look.inverse {
                    out.extend_from_slice(&esc::inverse(true));
                }
                for line in lines {
                    encode_into(out, *index, line, caps)?;
                    out.push(esc::LF);
                }
                if look.inverse {
                    out.extend_from_slice(&esc::inverse(false));
                }
                if look.underline {
                    out.extend_from_slice(&esc::underline(false));
                }
                if look.scale.is_some() {
                    out.extend_from_slice(&esc::scale(1, 1));
                }
                if condensed.is_some() {
                    out.extend_from_slice(&esc::FONT_A);
                }
            }
        }
        Block::Table {
            index,
            condensed,
            lines,
        } => {
            let draws = |line: &table::Line| caps.draws(&table::letters(line));
            for lines in lines.chunk_by(|a, b| draws(a) == draws(b)) {
                if draws(&lines[0]) {
                    for line in lines {
                        let spans = line.iter().map(|span| (&*span.text, span.bold));
                        let line = GridLine {
                            spans: spans.collect(),
                            chars: condensed.unwrap_or(caps.chars_per_line),
                            ..plain_line("", Align::Left, caps)
                        };
                        draw_into(out, *index, &line, caps)?;
                    }
                    continue;
                }
                out.extend_from_slice(&esc::align(Align::Left));
                out.extend_from_slice(&esc::mode(false, Size::Normal));
                if condensed.is_some() {
                    out.extend_from_slice(&esc::FONT_B);
                }
                for line in lines {
                    for span in line {
                        if span.bold {
                            out.extend_from_slice(&esc::bold(true));
                        }
                        encode_into(out, *index, &span.text, caps)?;
                        if span.bold {
                            out.extend_from_slice(&esc::bold(false));
                        }
                    }
                    out.push(esc::LF);
                }
                if condensed.is_some() {
                    out.extend_from_slice(&esc::FONT_A);
                }
            }
        }
        Block::Image { align, picture } => {
            let placed = picture.clone().placed(*align, caps.dots_per_line);
            out.extend_from_slice(&esc::align(Align::Left));
            out.extend(placed.commands(way(caps)));
        }
        Block::Logo { number } => {
            out.extend_from_slice(&esc::align(Align::Center));
            out.extend(esc::logo(caps.stored_logo, *number));
            out.extend_from_slice(&esc::align(Align::Left));
        }
        Block::Rule { index, line, .. } if caps.draws(line) => {
            draw_into(out, *index, &plain_line(line, Align::Left, caps), caps)?;
        }
        Block::Rule { index, line, .. } => {
            out.extend_from_slice(&esc::align(Align::Left));
            out.extend_from_slice(&esc::mode(false, Size::Normal));
            encode_into(out, *index, line, caps)?;
            out.push(esc::LF);
        }
        Block::Qr { index, data, size } => match caps.picture {
            None => {
                out.extend_from_slice(&esc::align(Align::Center));
                out.extend_from_slice(&esc::qr(data.as_bytes(), *size));
                out.extend_from_slice(&esc::align(Align::Left));
            }
            Some(way) => {
                let code =
                    qr_matrix(data).map_err(|t| Refusal::item(reason::BAD_ITEM, *index, t))?;
                let drawn = Picture::of_qr(&code, *size, caps.dots_per_line);
                out.extend_from_slice(&esc::align(Align::Left));
                out.extend(drawn.commands(way));
            }
        },
        Block::Barcode {
            index,
            data,
            size,
            height,
            text,
        } => {
            if caps.barcode == Barcode::Native {
                let native = code128::native(data);
                out.extend_from_slice(&esc::align(Align::Center));
                out.extend(esc::barcode(&native, *size, *height, !text.is_empty()));
                out.extend_from_slice(&esc::align(Align::Left));
                return Ok(());
            }
            let drawn = Picture::of_barcode(data, *size, *height, caps.dots_per_line);
            out.extend_from_slice(&esc::align(Align::Left));
            out.extend(drawn.commands(way(caps)));
            // Its letters are ASCII: all of its lines are drawn or none.
            if text.iter().any(|line| caps.draws(line)) {
                for line in text {
                    let line = plain_line(line, Align::Center, caps);
                    draw_into(out, *index, &line, caps)?;
                }
                return Ok(());
            }
            if !text.is_empty() {
                out.extend_from_slice(&esc::align(Align::Center));
                out.extend_from_slice(&esc::mode(false, Size::Normal));
            }
            for line in text {
                encode_into(out, *index, line, caps)?;
                out.push(esc::LF);
            }
        }
        Block::Beep => out.extend_from_slice(esc::beep(caps.beep)),
        Block::Feed { lines } => out.extend_from_slice(&esc::feed(*lines)),
        Block::Cut { kind } => {
            if let Some(bytes) = esc::cut(*kind) {
                out.extend_from_slice(&bytes);
            }
        }
        Block::Drawer => out.extend_from_slice(&esc::DRAWER),
        Block::CodePages => {
            out.extend(code_pages(caps));
            if caps.image == Images::Picture {
                for line in text_lines(DRAWN_SAMPLE, caps.chars_per_line.into()) {
                    let line = plain_line(&line, Align::Left, caps);
                    let picture = caps.mono.line(&line, caps.dots_per_line);
                    out.extend(picture.commands(way(caps)));
                }
            }
        }
    }
    Ok(())
}

/// After the code pages on a test sheet, drawn by the service: "service: " and words with the letters
/// that a printer lacks most often.
const DRAWN_SAMPLE: &str = "служба: Їжак, ґава, єдність, зʼїзд";

/// Words that all the pages have, with the letters `Є є Ї ї`: the two DOS pages differ in where
/// those four are, and `cp1251` in every letter.
const IN_EVERY_PAGE: &str = "Її щастя: є їжа, Єва";

/// [`Block::CodePages`]: the same words in each page the service knows, by the page's usual number
/// and after the page's name, no line longer than 32 characters; then the printer's own page again.
/// The line a person can read is the page the printer has. ([`DRAWN_SAMPLE`] comes after them.)
fn code_pages(caps: &Capabilities) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&esc::align(Align::Left));
    out.extend_from_slice(&esc::mode(false, Size::Normal));
    out.extend_from_slice(b"which code page can you read?\n");
    for page in CodePage::ALL {
        let number = page.default_number();
        out.extend_from_slice(&esc::code_page(number));
        let line = format!("{}/{number} {IN_EVERY_PAGE}", page.name());
        out.extend(line.chars().filter_map(|c| page.encode(c)));
        out.push(esc::LF);
    }
    out.extend_from_slice(&esc::code_page(caps.code_page_number));
    out
}

/// The letters of a block with the item it belongs to (`Lines`, `Table` and `Rule`).
fn block_text(block: &Block) -> Option<(usize, String)> {
    match block {
        Block::Lines { index, lines, .. } => Some((*index, lines.concat())),
        Block::Table { index, lines, .. } => {
            Some((*index, lines.iter().map(table::letters).collect()))
        }
        Block::Rule { index, line, .. } => Some((*index, line.clone())),
        // A bar code's data is ASCII.
        Block::Qr { .. }
        | Block::Barcode { .. }
        | Block::Image { .. }
        | Block::Logo { .. }
        | Block::Beep
        | Block::Feed { .. }
        | Block::Cut { .. }
        | Block::Drawer
        | Block::CodePages => None,
    }
}

/// Whether a character keeps to the character grid a Windows driver draws (control characters
/// aside).
pub(crate) fn is_drawn(c: char) -> bool {
    u32::from(c) <= 0xFFFF
}

/// The layout of a job for a printer whose Windows driver draws the page (`windows_driver`).
/// Not limited to a code page — the driver draws any letter — but a control character (other
/// than the `"\n"` that ends a line of `text`) is refused as for every printer, and so is a
/// character beyond U+FFFF (an emoji, for one): it is two UTF-16 units to Windows and would not
/// keep to the character grid. Same reason code as a character outside a code page.
pub fn drawing_layout(items: &[Item], caps: &Capabilities) -> Result<Layout, Refusal> {
    drawing_layout_framed(&of_version_2(items), caps, &Frame::default())
}

/// [`drawing_layout`] with `frame` around the items.
pub fn drawing_layout_framed(
    items: &[v2::Item],
    caps: &Capabilities,
    frame: &Frame,
) -> Result<Layout, Refusal> {
    lay_out(items, caps, frame, |block| {
        let Some((index, letters)) = block_text(block) else {
            return Ok(());
        };
        for c in letters.chars() {
            let why = if c.is_control() {
                format!(
                    "U+{:04X} (a control character) cannot be printed",
                    u32::from(c)
                )
            } else if !is_drawn(c) {
                format!(
                    "'{c}' (U+{:04X}) cannot be printed: the driver's character grid holds \
                     characters up to U+FFFF",
                    u32::from(c)
                )
            } else {
                continue;
            };
            let mut r = Refusal::item(reason::CHAR_NOT_IN_CODE_PAGE, index, why);
            r.character = Some(c);
            return Err(r);
        }
        Ok(())
    })
}

/// Encode one laid-out line; the first character the code page cannot print refuses the job.
fn encode_into(
    out: &mut Vec<u8>,
    index: usize,
    line: &str,
    caps: &Capabilities,
) -> Result<(), Refusal> {
    for c in line.chars() {
        match caps.code_page.encode(c) {
            Some(b) => out.push(b),
            None => return Err(not_in_code_page(index, c, caps.code_page.name())),
        }
    }
    Ok(())
}

/// The refusal of an item with `c` in its text, which the code page `page` cannot print.
pub(crate) fn not_in_code_page(index: usize, c: char, page: &str) -> Refusal {
    cannot_be_printed(index, c, &format!("code page {page}"))
}

/// The refusal of a character that `lacks`, a code page or a font, has not.
pub(crate) fn cannot_be_printed(index: usize, c: char, lacks: &str) -> Refusal {
    let what = if c.is_control() {
        format!("U+{:04X} (a control character)", u32::from(c))
    } else {
        format!("'{c}' (U+{:04X})", u32::from(c))
    };
    let mut r = Refusal::item(
        reason::CHAR_NOT_IN_CODE_PAGE,
        index,
        format!("{what} cannot be printed in {lacks}"),
    );
    r.character = Some(c);
    r
}

pub(crate) fn char_len(s: &str) -> usize {
    s.chars().count()
}

/// Word-wrap `text` to `width` characters. A text that fits is kept as it is; otherwise it
/// breaks at spaces, and a word longer than the line is cut into line-long pieces. Never empty;
/// no piece is longer than `width` (a `width` of 0 is taken as 1).
pub fn wrap(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    if char_len(text) <= width {
        return vec![text.to_string()];
    }
    let mut lines: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut cur_len = 0usize;
    for word in text.split(' ').filter(|w| !w.is_empty()) {
        let wlen = char_len(word);
        if wlen > width {
            if cur_len > 0 {
                lines.push(std::mem::take(&mut cur));
            }
            let chars: Vec<char> = word.chars().collect();
            let mut pieces: Vec<String> = chars.chunks(width).map(|c| c.iter().collect()).collect();
            // The last piece stays open: the next word may still fit after it.
            cur = pieces.pop().unwrap_or_default();
            cur_len = char_len(&cur);
            lines.extend(pieces);
        } else if cur_len == 0 {
            cur = word.to_string();
            cur_len = wlen;
        } else if cur_len + 1 + wlen <= width {
            cur.push(' ');
            cur.push_str(word);
            cur_len += 1 + wlen;
        } else {
            lines.push(std::mem::replace(&mut cur, word.to_string()));
            cur_len = wlen;
        }
    }
    if cur_len > 0 || lines.is_empty() {
        lines.push(cur);
    }
    lines
}

/// The lines of a `text` item: `"\n"` starts a new line, each line is wrapped to `width`.
pub fn text_lines(text: &str, width: usize) -> Vec<String> {
    text.split('\n').flat_map(|p| wrap(p, width)).collect()
}

/// The lines of a `pair` item at `width`: `left` at the left edge, `right` at the right edge of
/// the same line, at least one space between. A `left` that does not fit wraps and `right`
/// stays on the last line (that line is wrapped narrower when needed). Only when `right` is too
/// long to share a line with one character of `left` and a space does it go right-aligned on
/// its own line(s).
pub fn pair_lines(left: &str, right: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let (ll, rl) = (char_len(left), char_len(right));
    if rl == 0 {
        return wrap(left, width);
    }
    if ll == 0 {
        return wrap(right, width)
            .into_iter()
            .map(|r| right_aligned(&r, width))
            .collect();
    }
    if rl + 2 > width {
        let mut out = wrap(left, width);
        out.extend(
            wrap(right, width)
                .into_iter()
                .map(|r| right_aligned(&r, width)),
        );
        return out;
    }
    // A left that fits comes back from `wrap` as it is: then this is the one-line case.
    let mut out = wrap(left, width);
    let mut last = out.pop().unwrap_or_default();
    if char_len(&last) + 1 + rl > width {
        let mut tail = wrap(&last, width - rl - 1);
        last = tail.pop().unwrap_or_default();
        out.extend(tail);
    }
    let gap = width - char_len(&last) - rl;
    out.push(format!("{last}{}{right}", " ".repeat(gap)));
    out
}

fn right_aligned(s: &str, width: usize) -> String {
    format!("{}{s}", " ".repeat(width.saturating_sub(char_len(s))))
}

/// The Ukrainian alphabet, capitals then small letters.
const UKRAINIAN_UPPER: &str = "АБВГҐДЕЄЖЗИІЇЙКЛМНОПРСТУФХЦЧШЩЬЮЯ";
const UKRAINIAN_LOWER: &str = "абвгґдеєжзиіїйклмнопрстуфхцчшщьюя";

/// The line version 2 puts on a test sheet: every Ukrainian letter and the money, quote and dash
/// characters of receipts, printed as a receipt's own text is. A wrong code page is seen here.
pub fn sample() -> Item {
    Item::Text {
        text: format!("{UKRAINIAN_UPPER} {UKRAINIAN_LOWER} ₴ € № « » „ “ ” ‘ ’ ʼ – — …"),
        align: Align::Left,
        bold: false,
        size: Size::Normal,
    }
}

/// The test sheet of a printer: its name and capabilities, a ruler of the full width, the
/// Ukrainian alphabet in its code page (the letters it lacks are listed by code), the code
/// page's upper half byte by byte, each text size, a pair, a QR if it has one, and a cut (skipped
/// and reported on a printer without a cutter). Only characters the page has are used.
pub fn test_sheet(name: &str, method: Method, caps: &Capabilities) -> Vec<Item> {
    let w = usize::from(caps.chars_per_line);
    let page = caps.code_page;
    let text = |t: String| Item::Text {
        text: t,
        align: Align::Left,
        bold: false,
        size: Size::Normal,
    };
    let rule = |c: &str| Item::Rule { ch: c.to_string() };
    let method = method.name();
    let base = match caps.base {
        print_contract::Base::Mm58 => "58mm",
        print_contract::Base::Mm80 => "80mm",
    };
    let cut = match caps.cut {
        Cut::None => "none",
        Cut::Partial => "partial",
        Cut::Full => "full",
    };
    let qr = match (caps.qr, caps.picture) {
        (Qr::None, _) => "none",
        (Qr::Native, None) => "native",
        (Qr::Native, Some(Way::Raster)) => "raster",
        (Qr::Native, Some(Way::BitImage)) => "bit_image",
    };
    let mut items = vec![
        Item::Text {
            text: "PRINT TEST".into(),
            align: Align::Center,
            bold: true,
            size: Size::Double,
        },
        Item::Text {
            text: name.to_string(),
            align: Align::Center,
            bold: false,
            size: Size::Normal,
        },
        rule("="),
        text(format!("method: {method}")),
        text(format!("base: {base}")),
        text(format!("chars per line: {w}")),
        text(format!(
            "code page: {}, number {}",
            page.name(),
            caps.code_page_number
        )),
        text(format!("cut: {cut}")),
        text(format!("qr: {qr}")),
        text(format!(
            "drawer: {}",
            if caps.drawer { "yes" } else { "no" }
        )),
        rule("-"),
        text("ruler:".into()),
        text(ruler_tens(w)),
        text(ruler_units(w)),
        rule("-"),
        text("Ukrainian:".into()),
    ];
    let mut missing = Vec::new();
    for alphabet in [UKRAINIAN_UPPER, UKRAINIAN_LOWER] {
        let mut have = String::new();
        for c in alphabet.chars() {
            if page.encode(c).is_some() {
                have.push(c);
            } else {
                missing.push(format!("U+{:04X}", u32::from(c)));
            }
        }
        items.push(text(have));
    }
    if !missing.is_empty() {
        items.push(text(format!(
            "not in {}: {}",
            page.name(),
            missing.join(" ")
        )));
    }
    items.push(text(format!("{} bytes 80-FF:", page.name())));
    for (row, chunk) in page.high_half().chunks(16).enumerate() {
        let chars: String = chunk
            .iter()
            .map(|&c| if page.encode(c).is_some() { c } else { '.' })
            .collect();
        items.push(text(format!("{:X}x {chars}", row + 8)));
    }
    items.push(rule("-"));
    for (label, size) in [
        ("normal", Size::Normal),
        ("double height", Size::DoubleHeight),
        ("double width", Size::DoubleWidth),
        ("double", Size::Double),
    ] {
        items.push(Item::Text {
            text: label.into(),
            align: Align::Left,
            bold: false,
            size,
        });
    }
    items.push(Item::Text {
        text: "bold".into(),
        align: Align::Left,
        bold: true,
        size: Size::Normal,
    });
    items.push(Item::Pair {
        left: "pair: left".into(),
        right: "right 123.45".into(),
        bold: false,
    });
    if caps.qr == Qr::Native {
        items.push(Item::Qr {
            data: format!("print-service test: {name}"),
            size: None,
        });
    }
    items.push(Item::Feed { lines: 3 });
    items.push(Item::Cut {});
    items
}

/// `         1         2   …` — the tens of the ruler.
pub fn ruler_tens(width: usize) -> String {
    (1..=width)
        .map(|i| {
            if i % 10 == 0 {
                char::from(b'0' + ((i / 10) % 10) as u8)
            } else {
                ' '
            }
        })
        .collect()
}

/// `1234567890123…` — the units of the ruler.
pub fn ruler_units(width: usize) -> String {
    (1..=width)
        .map(|i| char::from(b'0' + (i % 10) as u8))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrap_keeps_fitting_text_and_cuts_long_words() {
        assert_eq!(wrap("a  b", 10), vec!["a  b"]);
        assert_eq!(wrap("one two three", 7), vec!["one two", "three"]);
        assert_eq!(wrap("abcdefghij k", 4), vec!["abcd", "efgh", "ij k"]);
        assert_eq!(wrap("", 5), vec![""]);
    }

    #[test]
    fn text_lines_break_at_newline() {
        assert_eq!(text_lines("a\n\nb", 5), vec!["a", "", "b"]);
    }

    #[test]
    fn ruler_is_the_full_width() {
        assert_eq!(ruler_units(12), "123456789012");
        assert_eq!(ruler_tens(12), "         1  ");
        assert_eq!(ruler_tens(32).chars().count(), 32);
    }
}
