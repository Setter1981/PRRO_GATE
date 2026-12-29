//! A label for a label printer (`POST /v2/label`): checked and measured in the printer's dots
//! ([`sheet`]), then written in its language ([`crate::tspl`], [`crate::zpl`]). Pure: a label and what
//! its printer understands in, the printer's bytes out ([`ready`]).
//!
//! What a language writes in another way is decided in its module; what is wrong whatever the language
//! is refused here.

use std::collections::BTreeMap;
use std::fmt::Display;
use std::ops::RangeInclusive;
use std::time::Duration;

use print_contract::v2::label::{
    self as wire, AfterPrint, BarcodeText, Ecc, Label, LabelCodePage, LabelCut, LabelItem,
    LabelLanguage, LabelProfile, Media, Overflow, PrintMode, Record, Stock, Symbology, TextRender,
    MAX_BATCH_BYTES,
};
use print_contract::v2::{reason, Unencodable, BARCODE_CHARS, MAX_RAW_BYTES};
use print_contract::Align;

use crate::codepage::CodePage;
use crate::drawn::{self, Area, Fonts};
use crate::image;
use crate::label_font::is_truetype;
use crate::picture::Picture;
use crate::render::{cannot_be_printed, Refusal};
use crate::substitute::Substituted;
use crate::{test_label, tspl, zpl};

/// Millimetres in the dots of a printer: every length and place on a label comes through here.
pub fn dots(mm: f64, dpi: u16) -> u32 {
    (mm * f64::from(dpi) / 25.4).round() as u32
}

/// Points, of 1/72 inch, in the dots of a printer.
pub fn points(pt: u8, dpi: u16) -> u32 {
    (f64::from(pt) * f64::from(dpi) / 72.0).round() as u32
}

/// How the letters go to the printer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Page {
    /// A byte each.
    Single(CodePage),
    Utf8,
}

impl Page {
    fn of(page: LabelCodePage) -> Page {
        match page {
            LabelCodePage::Cp1251 => Page::Single(CodePage::Cp1251),
            LabelCodePage::Cp866 => Page::Single(CodePage::Cp866),
            LabelCodePage::Utf8 => Page::Utf8,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Page::Single(page) => page.name(),
            Page::Utf8 => "utf8",
        }
    }

    fn prints(self, c: char) -> bool {
        match self {
            Page::Single(page) => page.encode(c).is_some(),
            Page::Utf8 => !c.is_control(),
        }
    }

    /// The bytes of a command; the texts in it have only what the page prints. ASCII is itself on every
    /// page, the ends of the lines too, which no page prints.
    pub fn encode(self, command: &str) -> Vec<u8> {
        match self {
            Page::Single(page) => {
                let byte = |c: char| match u8::try_from(c) {
                    Ok(ascii) if ascii.is_ascii() => ascii,
                    _ => page.encode(c).unwrap_or(b'?'),
                };
                command.chars().map(byte).collect()
            }
            Page::Utf8 => command.as_bytes().to_vec(),
        }
    }

    /// The text of bytes that [`Page::encode`] and the commands are made of.
    fn decode(self, bytes: &[u8]) -> String {
        let Page::Single(page) = self else {
            return String::from_utf8_lossy(bytes).into_owned();
        };
        let letter = |b: &u8| match b.checked_sub(0x80) {
            Some(high) => page.high_half()[usize::from(high)],
            None => char::from(*b),
        };
        bytes.iter().map(letter).collect()
    }
}

/// A length on the label, in tenths of a millimetre: as it is written in a command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Tenths(u32);

impl Display for Tenths {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 % 10 {
            0 => write!(f, "{}", self.0 / 10),
            tenth => write!(f, "{}.{tenth}", self.0 / 10),
        }
    }
}

/// What is said of a label as a whole, right and in the printer's dots.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Sheet {
    /// Across and down, with the paper fed after the label.
    pub size: (Tenths, Tenths),
    pub size_dots: (u32, u32),
    pub media: Media,
    /// The gap, or the height of the mark.
    pub gap: Tenths,
    /// To the right and down, in dots.
    pub offset: Option<(i32, i32)>,
    pub direction: Option<u8>,
    pub after_print: Option<AfterPrint>,
    pub cut: LabelCut,
    /// Labels per cut, if it was said.
    pub cut_every: Option<u16>,
    pub print_mode: Option<PrintMode>,
    pub page: Page,
    pub density: Option<u8>,
    pub speed: Option<u8>,
}

/// An item at its place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Placed {
    pub x: u32,
    pub y: u32,
    /// Degrees, clockwise. A picture has been turned already.
    pub rotate: u16,
    pub what: What,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum What {
    Text {
        text: String,
        font: String,
        /// Times across and down; of a TrueType font in TSPL, its points.
        scale: (u8, u8),
        /// The height of the letters in dots, instead of `scale` (ZPL).
        height: Option<u32>,
        /// Wrapped by the printer; `None`: one line.
        block: Option<Block>,
    },
    Barcode {
        symbology: Symbology,
        /// Without the check digit of an EAN, a UPC or an ITF-14 ([`check_digit`]).
        data: String,
        height: u32,
        below: bool,
        module: u8,
    },
    Datamatrix {
        data: String,
        module: u8,
        /// What is left of the label from its corner, across and down.
        area: (u32, u32),
    },
    Pdf417 {
        data: String,
        module: u8,
        height: u32,
        /// What is left of the label from its corner along its rows.
        width: u32,
    },
    Qr {
        data: String,
        cell: u8,
        ecc: Ecc,
    },
    /// As [`crate::picture::Picture::packed`].
    Image {
        width: u32,
        /// Bytes a row.
        across: u32,
        rows: u32,
        dots: Vec<u8>,
    },
    Line {
        width: u32,
        height: u32,
    },
    Box {
        width: u32,
        height: u32,
        thickness: u32,
    },
}

impl What {
    fn image(picture: &Picture) -> What {
        What::Image {
            width: picture.width(),
            across: picture.width().div_ceil(8),
            rows: picture.height(),
            dots: picture.packed(),
        }
    }
}

/// The box a text is wrapped in, in dots.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Block {
    pub width: u32,
    pub height: u32,
    pub lines: u32,
    pub align: Align,
}

/// A piece of the printer's bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Piece {
    /// Commands, which are text.
    Commands(Vec<u8>),
    /// Commands with their letters of this page, whatever the job's is.
    Paged(Page, Vec<u8>),
    /// The dots of a picture, the file of a font.
    Data(Vec<u8>),
}

impl Piece {
    fn commands(text: String) -> Piece {
        Piece::Commands(text.into_bytes())
    }

    fn bytes(&self) -> &[u8] {
        let (Piece::Commands(bytes) | Piece::Paged(_, bytes) | Piece::Data(bytes)) = self;
        bytes
    }
}

/// A label or a batch of them made ready, or a job with a font ([`crate::label_font`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ready {
    pieces: Vec<Piece>,
    page: Page,
    pub substituted: Substituted,
    /// How many of the texts the service drew lost their end.
    pub texts_cut: usize,
    /// Of a batch too long to be shown whole: how many of the pieces are, and how many records are not.
    shown: Option<(usize, usize)>,
}

impl Ready {
    /// With nothing replaced in it.
    pub(crate) fn of(pieces: Vec<Piece>, page: Page) -> Ready {
        Ready {
            pieces,
            page,
            substituted: Substituted::default(),
            texts_cut: 0,
            shown: None,
        }
    }

    /// What the printer gets.
    pub fn bytes(&self) -> Vec<u8> {
        let pieces: Vec<&[u8]> = self.pieces.iter().map(Piece::bytes).collect();
        pieces.concat()
    }

    /// The same for a person: letters as they are printed, the bytes of pictures and fonts counted, and
    /// of a batch its first [`SHOWN_RECORDS`].
    pub fn shown(&self) -> String {
        let (pieces, more) = self.shown.unwrap_or((self.pieces.len(), 0));
        let shown = self.pieces[..pieces].iter().map(|piece| match piece {
            Piece::Commands(bytes) => self.page.decode(bytes),
            Piece::Paged(page, bytes) => page.decode(bytes),
            Piece::Data(bytes) => format!("<{} bytes>", bytes.len()),
        });
        let shown: String = shown.collect();
        match more {
            0 => shown,
            1 => shown + "… 1 more record\n",
            n => shown + &format!("… {n} more records\n"),
        }
    }
}

/// How many records of a batch a preview has.
const SHOWN_RECORDS: usize = 2;

/// The bytes of `label` for a printer that understands `profile` ([`check_profile`]: it is right).
/// `fonts`: those the service has for the texts it draws.
pub fn ready(label: &Label, profile: &LabelProfile, fonts: &Fonts) -> Result<Ready, Refusal> {
    let sheet = sheet(label, profile)?;
    let mut place = Place::on(label, &sheet, profile, fonts)?;
    let batch = label.records.is_some();
    let mut out = Out::of(batch);
    // What is the same on every label is made once, and counted as it comes: a small file of a picture
    // may unpack to a large one.
    let mut once = 0;
    let mut template = Vec::with_capacity(label.items.len());
    for (index, item) in label.items.iter().enumerate() {
        let wrong = |e| Refusal::item(reason::BAD_REQUEST, index, format!("{}.{e}", item.kind()));
        template.push(match content(item).map_err(wrong)? {
            Content::Field(field) if batch => Part::Field(field, index, item),
            Content::Field(_) => {
                return Err(wrong("field is for a label with records".to_string()))
            }
            Content::Own(own) => {
                let made = place.commands(index, item, own)?;
                once += made.iter().map(|piece| piece.bytes().len()).sum::<usize>();
                out.fits(once)?;
                Part::Made(made)
            }
        });
    }

    let single = [Record {
        copies: label.copies,
        values: BTreeMap::new(),
    }];
    let records = label.records.as_deref().unwrap_or(&single);
    let (head, before) = match profile.language {
        LabelLanguage::Tspl if batch => (tspl::head(&sheet, batch), tspl::CLEAR.to_string()),
        LabelLanguage::Tspl => (tspl::head(&sheet, batch), String::new()),
        LabelLanguage::Zpl => (String::new(), zpl::head(&sheet)),
    };
    out.put(Piece::commands(head))?;
    let mut shown = None;
    for (n, record) in records.iter().enumerate() {
        let of_record = |r: Refusal| if batch { r.in_record(n) } else { r };
        let copies = within("copies", record.copies.unwrap_or(1), &wire::COPIES);
        let copies = copies.map_err(|e| of_record(bad(e)))?;
        out.put(Piece::commands(before.clone()))?;
        for part in &template {
            let made = match part {
                Part::Made(made) => made.clone(),
                Part::Field(field, index, item) => {
                    let value = record.values.get(*field).ok_or_else(|| {
                        let text = format!("{}.field {field:?} is not in its values", item.kind());
                        Refusal::item(reason::BAD_REQUEST, *index, text)
                    });
                    let made = value.and_then(|value| place.commands(*index, item, value));
                    made.map_err(of_record)?
                }
            };
            for piece in made {
                out.put(piece)?;
            }
        }
        out.put(Piece::commands(match profile.language {
            LabelLanguage::Tspl => tspl::print(copies),
            LabelLanguage::Zpl if batch => zpl::print(&sheet, copies) + "\n",
            LabelLanguage::Zpl => zpl::print(&sheet, copies),
        }))?;
        let more = records.len() - n - 1;
        if n + 1 == SHOWN_RECORDS && more > 0 {
            shown = Some((out.pieces.len(), more));
        }
    }
    Ok(Ready {
        pieces: out.pieces,
        page: sheet.page,
        substituted: place.substituted,
        texts_cut: place.texts_cut,
        shown,
    })
}

/// The bytes of a test label ([`test_label`]) of this stock, with these of the fonts loaded into the
/// printer. A letter a page lacks is replaced whatever the profile says: that is what is looked for.
pub fn ready_test(
    stock: Stock,
    profile: &LabelProfile,
    fonts: &[String],
) -> Result<Ready, Refusal> {
    let label = blank(stock);
    let sheet = sheet(&label, profile)?;
    let built_in = Fonts::default();
    let mut place = Place::on(&label, &sheet, profile, &built_in)?;
    place.unencodable = Unencodable::Substitute;
    if fonts.len() > wire::MAX_TEST_FONTS {
        let (n, most) = (fonts.len(), wire::MAX_TEST_FONTS);
        return Err(bad(format!("fonts: {n} of them, more than {most}")));
    }
    for (n, font) in fonts.iter().enumerate() {
        let of_the_list = |e: String| bad(format!("fonts[{n}]: {e}"));
        let font = place.font(Some(font)).map_err(of_the_list)?;
        if !is_truetype(&font) {
            let text = format!("{font:?} is no TrueType font (NAME.TTF)");
            return Err(of_the_list(text));
        }
    }
    let items = test_label::items(place.size_mm, place.dpi, place.language, fonts);
    let items = items.ok_or_else(|| {
        bad("label: it is too small for a test label: its size does not fit on it as a line of text")
    })?;

    let mut out = Out::of(false);
    let (head, end) = match profile.language {
        LabelLanguage::Tspl => (tspl::head(&sheet, false), tspl::print(1)),
        LabelLanguage::Zpl => (zpl::head(&sheet), zpl::print(&sheet, 1)),
    };
    out.put(Piece::commands(head))?;
    let own = sheet.page;
    for (index, (page, item)) in items.iter().enumerate() {
        out.turn_to(page.map_or(own, Page::of), &mut place.page)?;
        let content = match content(item) {
            Ok(Content::Own(content)) => content,
            _ => "",
        };
        let before = place.substituted.clone();
        let made = place.commands(index, item, content)?;
        if page.is_some() {
            // What the other pages lack is nothing to report.
            place.substituted = before;
        }
        for piece in made {
            out.put(match piece {
                Piece::Commands(bytes) => Piece::Paged(place.page, bytes),
                other => other,
            })?;
        }
    }
    out.turn_to(own, &mut place.page)?;
    out.put(Piece::commands(end))?;
    Ok(Ready {
        substituted: place.substituted,
        ..Ready::of(out.pieces, own)
    })
}

/// How long a printer may take over a batch: what it has for every job, and `each` for each copy, for a
/// printer whose memory is full takes the rest no faster than it prints.
pub fn time_of_a_batch(records: &[Record], every_job: Duration, each: Duration) -> Duration {
    let copies = records.iter().map(|r| u32::from(r.copies.unwrap_or(1)));
    (every_job + each * copies.sum::<u32>()).min(LONGEST_BATCH)
}

const LONGEST_BATCH: Duration = Duration::from_secs(3600);

/// An item of a label that is printed for each record.
enum Part<'a> {
    /// The same on every one.
    Made(Vec<Piece>),
    /// The value by this name, for this item at its index.
    Field(&'a str, usize, &'a LabelItem),
}

/// What is in an item.
enum Content<'a> {
    Own(&'a str),
    /// The name of a record's value.
    Field(&'a str),
}

/// What `item` has in it, or why that is not said right.
fn content(item: &LabelItem) -> Result<Content<'_>, String> {
    let (key, own, field) = match item {
        LabelItem::Text { text, field, .. } => ("text", text, field),
        LabelItem::Barcode { data, field, .. }
        | LabelItem::Qr { data, field, .. }
        | LabelItem::Datamatrix { data, field, .. }
        | LabelItem::Pdf417 { data, field, .. }
        | LabelItem::Image { data, field, .. } => ("data", data, field),
        LabelItem::Line { .. } | LabelItem::Box { .. } => return Ok(Content::Own("")),
    };
    match (own, field) {
        (Some(own), None) => Ok(Content::Own(own)),
        (None, Some(field)) => Ok(Content::Field(field)),
        (Some(_), Some(_)) => Err(format!("{key} or field: give one or the other")),
        (None, None) => Err(format!(
            "{key} is missing (or field, in a label with records)"
        )),
    }
}

/// The pieces of a job as they are made, and how many bytes they are.
struct Out {
    pieces: Vec<Piece>,
    bytes: usize,
    batch: bool,
}

impl Out {
    fn of(batch: bool) -> Out {
        Out {
            pieces: Vec::new(),
            bytes: 0,
            batch,
        }
    }

    /// Whether a job may have `bytes` of them. Of one that may not the rest is not made: how many it
    /// would have in the end nobody counts.
    fn fits(&self, bytes: usize) -> Result<(), Refusal> {
        let (what, most, why) = match self.batch {
            true => ("batch", MAX_BATCH_BYTES, "send it in parts"),
            false => ("label", MAX_RAW_BYTES, "its images are too large"),
        };
        if bytes <= most {
            return Ok(());
        }
        Err(bad(format!(
            "the {what} comes to {bytes} bytes at least, more than {most}: {why}"
        )))
    }

    fn put(&mut self, piece: Piece) -> Result<(), Refusal> {
        self.bytes += piece.bytes().len();
        self.fits(self.bytes)?;
        self.pieces.push(piece);
        Ok(())
    }

    /// The texts after it are of `page`, if they were not. Only TSPL has more than one.
    fn turn_to(&mut self, page: Page, now: &mut Page) -> Result<(), Refusal> {
        if *now == page {
            return Ok(());
        }
        *now = page;
        self.put(Piece::commands(tspl::code_page(page)))
    }
}

fn bad(text: impl Into<String>) -> Refusal {
    Refusal::new(reason::BAD_REQUEST, text)
}

/// `n`, if it is one of `allowed`.
fn within<T: PartialOrd + Display>(
    field: &str,
    n: T,
    allowed: &RangeInclusive<T>,
) -> Result<T, String> {
    if allowed.contains(&n) {
        return Ok(n);
    }
    let (least, most) = (allowed.start(), allowed.end());
    Err(format!("{field} {n} is outside {least}..={most}"))
}

fn one_of(field: &str, n: u16, allowed: &[u16]) -> Result<u16, String> {
    if allowed.contains(&n) {
        return Ok(n);
    }
    let known: Vec<String> = allowed.iter().map(u16::to_string).collect();
    Err(format!("{field} {n} is not one of {}", known.join(", ")))
}

/// What is wrong with what a label printer is said to understand.
pub fn check_profile(p: &LabelProfile) -> Result<(), String> {
    if let Some(dpi) = p.dpi {
        one_of("dpi", dpi, wire::DPI)?;
    }
    let (density, speed) = match p.language {
        LabelLanguage::Tspl => (tspl::DENSITY, tspl::SPEED),
        LabelLanguage::Zpl => (zpl::DENSITY, zpl::SPEED),
    };
    for (field, n, allowed) in [("density", p.density, density), ("speed", p.speed, speed)] {
        if let Some(n) = n {
            within(field, n, &allowed)?;
        }
    }
    if p.unencodable == Some(Unencodable::Draw) {
        let e = "unencodable \"draw\" is for the lines of a receipt: the service draws a text of a \
                 label with \"render\": \"service\"";
        return Err(e.into());
    }
    match (p.language, p.code_page) {
        (LabelLanguage::Zpl, Some(page)) if page != LabelCodePage::Utf8 => Err(format!(
            "code_page {:?} is not for zpl: its text is always sent as utf8 (leave code_page out)",
            Page::of(page).name()
        )),
        _ => Ok(()),
    }
}

/// `mm` in tenths, if it has no more than one decimal.
fn tenths(field: &str, mm: f64) -> Result<Tenths, String> {
    let tenths = (mm * 10.0).round();
    if (mm * 10.0 - tenths).abs() > 1e-6 {
        return Err(format!("{field} {mm} has more than one decimal"));
    }
    Ok(Tenths(tenths as u32))
}

pub(crate) fn check_number_of_records(n: usize) -> Result<(), Refusal> {
    let number = within("label.records: their number", n, &wire::RECORDS);
    number.map(|_| ()).map_err(bad)
}

/// The width and the height, if both are said.
fn size(label: &Label) -> Result<(f64, f64), String> {
    let said = |field: &str, mm: Option<f64>| {
        mm.ok_or(format!(
            "label.{field} is missing: neither the request says it nor the settings of its printer"
        ))
    };
    let width = said("width_mm", label.width_mm)?;
    Ok((width, said("height_mm", label.height_mm)?))
}

/// A label of this stock with something right on it, to be checked as a whole.
fn blank(stock: Stock) -> Label {
    stock.label(vec![LabelItem::Line {
        x_mm: 0.0,
        y_mm: 0.0,
        width_mm: 1.0,
        height_mm: 1.0,
    }])
}

/// What is wrong with the stock the settings say a printer has. It may leave out anything.
pub(crate) fn check_stock(stock: &Stock, profile: &LabelProfile) -> Result<(), String> {
    let mut stock = stock.clone();
    stock.width_mm.get_or_insert(*wire::SIDE_MM.end());
    stock.height_mm.get_or_insert(*wire::SIDE_MM.end());
    let checked = sheet(&blank(stock), profile);
    let of_the_entry = |r: Refusal| r.text.trim_start_matches("label.").to_string();
    checked.map(|_| ()).map_err(of_the_entry)
}

/// `label` checked and measured, but for its items and its records' values.
fn sheet(label: &Label, profile: &LabelProfile) -> Result<Sheet, Refusal> {
    let of_label = |e: String| bad(format!("label.{e}"));
    let side = |field: &str, mm: f64| tenths(field, within(field, mm, &wire::SIDE_MM)?);
    let (width_mm, height_mm) = size(label).map_err(bad)?;
    let width = side("width_mm", width_mm).map_err(of_label)?;
    let height = side("height_mm", height_mm).map_err(of_label)?;
    let media = label.media.unwrap_or_default();
    if media == Media::Continuous && label.gap_mm.is_some() {
        return Err(bad("label.gap_mm is not for continuous media"));
    }
    let gap = label.gap_mm.unwrap_or(wire::DEFAULT_GAP_MM);
    let gap = within("gap_mm", gap, &wire::GAP_MM).and_then(|mm| tenths("gap_mm", mm));
    within("copies", label.copies.unwrap_or(1), &wire::COPIES).map_err(of_label)?;
    if media != Media::Continuous && label.feed_mm.is_some() {
        return Err(bad("label.feed_mm is for continuous media only"));
    }
    let feed_mm = label.feed_mm.unwrap_or(0.0);
    let feed = within("feed_mm", feed_mm, &wire::FEED_MM).and_then(|mm| tenths("feed_mm", mm));
    let feed = feed.map_err(of_label)?;
    for (field, said) in [
        ("cut", label.cut.is_some()),
        ("cut_every", label.cut_every.is_some()),
    ] {
        if said && label.after_print != Some(AfterPrint::Cut) {
            return Err(bad(format!(
                "label.{field} is for \"after_print\": \"cut\" only"
            )));
        }
    }
    let cut = label.cut.unwrap_or_default();
    if cut == LabelCut::Partial && profile.language == LabelLanguage::Zpl {
        return Err(bad("label.cut \"partial\" is not for zpl"));
    }
    if let Some(n) = label.cut_every {
        within("cut_every", n, &wire::CUT_EVERY).map_err(of_label)?;
    }
    if let Some(n) = label.direction {
        within("direction", n, &wire::DIRECTIONS).map_err(of_label)?;
    }
    let count = within("items: their number", label.items.len(), &wire::ITEMS);
    count.map_err(of_label)?;
    if let Some(records) = &label.records {
        check_number_of_records(records.len())?;
        if label.copies.is_some() {
            return Err(bad(
                "label.copies is not for a label with records: each has its own",
            ));
        }
        let named = |item| matches!(content(item), Ok(Content::Field(_)) | Err(_));
        if !label.items.iter().any(named) {
            return Err(bad(
                "label.records: no item has a field, so all the labels would be the same (that is \
                 label.copies)",
            ));
        }
    }

    let default_page = match profile.language {
        LabelLanguage::Tspl => LabelCodePage::Cp1251,
        LabelLanguage::Zpl => LabelCodePage::Utf8,
    };
    let dpi = profile.dpi.unwrap_or(wire::DEFAULT_DPI);
    let down = dots(height_mm + feed_mm, dpi);
    Ok(Sheet {
        size: (width, Tenths(height.0 + feed.0)),
        size_dots: (dots(width_mm, dpi), down),
        media,
        gap: gap.map_err(of_label)?,
        offset: offset(label, profile.language, dpi).map_err(of_label)?,
        direction: label.direction,
        after_print: label.after_print,
        cut,
        cut_every: label.cut_every,
        print_mode: label.print_mode,
        page: Page::of(profile.code_page.unwrap_or(default_page)),
        density: profile.density,
        speed: profile.speed,
    })
}

/// How far everything is moved, if it was said.
fn offset(label: &Label, language: LabelLanguage, dpi: u16) -> Result<Option<(i32, i32)>, String> {
    if label.offset_x_mm.is_none() && label.offset_y_mm.is_none() {
        return Ok(None);
    }
    let moved = |field: &str, mm: Option<f64>| {
        let mm = within(field, mm.unwrap_or(0.0), &wire::OFFSET_MM)?;
        let far = i32::try_from(dots(mm.abs(), dpi)).unwrap_or(i32::MAX);
        Ok::<i32, String>(if mm < 0.0 { -far } else { far })
    };
    let (x, y) = (
        moved("offset_x_mm", label.offset_x_mm)?,
        moved("offset_y_mm", label.offset_y_mm)?,
    );
    let most = zpl::most_up(dpi);
    if language == LabelLanguage::Zpl && y < -most {
        return Err(format!(
            "offset_y_mm: {y} dots, and zpl moves a label up by {most} at most"
        ));
    }
    Ok(Some((x, y)))
}

/// Where items are put, and by whom they are printed.
struct Place<'f> {
    size_mm: (f64, f64),
    language: LabelLanguage,
    dpi: u16,
    size_dots: (u32, u32),
    page: Page,
    unencodable: Unencodable,
    fonts: &'f Fonts,
    substituted: Substituted,
    texts_cut: usize,
}

/// The rounding of a place and of a size may add up to a dot more than the label has.
const ROUNDING: u32 = 1;

impl<'f> Place<'f> {
    /// On `label`, which was measured as `sheet`.
    fn on(
        label: &Label,
        sheet: &Sheet,
        profile: &LabelProfile,
        fonts: &'f Fonts,
    ) -> Result<Place<'f>, Refusal> {
        let (width_mm, height_mm) = size(label).map_err(bad)?;
        let dpi = profile.dpi.unwrap_or(wire::DEFAULT_DPI);
        Ok(Place {
            size_mm: (width_mm, height_mm),
            language: profile.language,
            dpi,
            size_dots: (dots(width_mm, dpi), dots(height_mm, dpi)),
            page: sheet.page,
            unencodable: profile.unencodable.unwrap_or_default(),
            fonts,
            substituted: Substituted::default(),
            texts_cut: 0,
        })
    }

    /// The commands of `item` with this in it.
    fn commands(
        &mut self,
        index: usize,
        item: &LabelItem,
        content: &str,
    ) -> Result<Vec<Piece>, Refusal> {
        let page = self.page;
        let text;
        let content = match item {
            LabelItem::Text {
                render: Some(TextRender::Service),
                ..
            } => {
                let placed = self.drawn(index, item, content)?;
                return Ok(self.command(&placed));
            }
            LabelItem::Text { .. } => {
                let lacks = format!("code page {}", page.name());
                text = self.text(index, content, &|c| page.prints(c), &lacks)?;
                text.as_str()
            }
            _ => content,
        };
        let placed = self.placed(item, content);
        let placed = placed.map_err(|e| Refusal::item(reason::BAD_REQUEST, index, e))?;
        Ok(self.command(&placed))
    }

    fn command(&self, placed: &Placed) -> Vec<Piece> {
        match self.language {
            LabelLanguage::Tspl => tspl::command(placed, self.page),
            LabelLanguage::Zpl => zpl::command(placed),
        }
    }

    /// `text` as it is printed: what its code page or its font has not is replaced, or refused.
    fn text(
        &mut self,
        index: usize,
        text: &str,
        prints: &dyn Fn(char) -> bool,
        lacks: &str,
    ) -> Result<String, Refusal> {
        let text = match self.unencodable {
            Unencodable::Substitute => self.substituted.text(text, prints),
            // The other one is refused with the profile.
            Unencodable::Refuse | Unencodable::Draw => text.to_string(),
        };
        // A control character is left for this.
        match text.chars().find(|c| !prints(*c)) {
            Some(c) => Err(cannot_be_printed(index, c, lacks)),
            None => Ok(text),
        }
    }

    /// A text the service draws, as a picture at its place.
    fn drawn(&mut self, index: usize, item: &LabelItem, text: &str) -> Result<Placed, Refusal> {
        let LabelItem::Text {
            x_mm,
            y_mm,
            font,
            scale_x,
            scale_y,
            height_mm,
            size_pt,
            width_mm,
            lines,
            align,
            overflow,
            rotate,
            ..
        } = item
        else {
            unreachable!("only a text is drawn")
        };
        let wrong = |e: String| Refusal::item(reason::BAD_REQUEST, index, e);
        let of_the_text = |e: String| wrong(format!("text.{e}"));
        for (field, said) in [
            ("scale_x", scale_x.is_some()),
            ("scale_y", scale_y.is_some()),
            ("height_mm", height_mm.is_some()),
        ] {
            if said {
                return Err(of_the_text(format!(
                    "{field} is not for a text the service draws: size_pt is"
                )));
            }
        }
        let pt = size_pt.ok_or("size_pt must be given for a text the service draws".to_string());
        let pt = pt.and_then(|pt| within("size_pt", pt, &wire::SIZE_PT));
        let em = points(pt.map_err(of_the_text)?, self.dpi);
        let name = font.as_deref().unwrap_or(drawn::SANS);
        let face = self.fonts.face(name).map_err(of_the_text)?;
        let corner = self.corner("text", (*x_mm, *y_mm), *rotate);
        let (at, rotate) = corner.map_err(wrong)?;

        let area = match width_mm {
            Some(mm) => {
                let width = self.length("width_mm", *mm).map_err(of_the_text)?;
                let most = match lines {
                    Some(n) => u32::from(within("lines", *n, &wire::LINES).map_err(of_the_text)?),
                    // The lines go one after another across the way they are written.
                    None => {
                        let fit = face.lines_in(em, self.along(at, rotate + 90));
                        fit.clamp(1, u32::from(*wire::LINES.end()))
                    }
                };
                Some(Area {
                    width,
                    lines: most,
                    align: align.unwrap_or_default(),
                })
            }
            None if lines.is_some() || align.is_some() || overflow.is_some() => {
                let text = "lines, align and overflow are for a text with width_mm";
                return Err(of_the_text(text.into()));
            }
            None => None,
        };

        let text = text.replace("\r\n", "\n");
        let prints = |c: char| c == '\n' || face.has(c);
        let text = self.text(index, &text, &prints, &format!("font {name}"))?;
        let drawing = drawn::lay_out(&face, &text, em, area).map_err(of_the_text)?;
        if let (true, Some(Overflow::Refuse), Some(area)) = (drawing.cut, overflow, area) {
            return Err(of_the_text(format!(
                "text has more lines than {} (\"overflow\": \"refuse\")",
                area.lines
            )));
        }
        let size = match rotate {
            90 | 270 => (drawing.height, drawing.width),
            _ => (drawing.width, drawing.height),
        };
        // Before it is drawn: it may be of any size.
        self.is_on_the_label("text", at, size).map_err(wrong)?;
        self.texts_cut += usize::from(drawing.cut);
        Ok(Placed {
            x: at.0,
            y: at.1,
            rotate,
            what: What::image(&drawing.picture().turned(rotate)),
        })
    }

    /// The corner of an item of this kind in dots, and how it is turned.
    fn corner(
        &self,
        kind: &str,
        (x_mm, y_mm): (f64, f64),
        rotate: Option<u16>,
    ) -> Result<((u32, u32), u16), String> {
        for (field, mm, side) in [
            ("x_mm", x_mm, self.size_mm.0),
            ("y_mm", y_mm, self.size_mm.1),
        ] {
            if !(0.0..side).contains(&mm) {
                return Err(format!(
                    "{kind}.{field} {mm} is not on the label: from 0 to less than {side}"
                ));
            }
        }
        let rotate = one_of("rotate", rotate.unwrap_or(0), wire::ROTATIONS);
        let rotate = rotate.map_err(|e| format!("{kind}.{e}"))?;
        Ok(((dots(x_mm, self.dpi), dots(y_mm, self.dpi)), rotate))
    }

    /// That what is so wide and so high from this corner does not go beyond the label.
    fn is_on_the_label(
        &self,
        kind: &str,
        (x, y): (u32, u32),
        (width, height): (u32, u32),
    ) -> Result<(), String> {
        let (right, bottom) = (x.saturating_add(width), y.saturating_add(height));
        let (most_right, lowest) = self.size_dots;
        if right > most_right + ROUNDING || bottom > lowest + ROUNDING {
            return Err(format!(
                "{kind}: it ends at dot {right} across and {bottom} down, and the label at \
                 {most_right} and {lowest}"
            ));
        }
        Ok(())
    }

    /// `item` in dots, with this in it; a text item's is ready to be printed.
    fn placed(&self, item: &LabelItem, content: &str) -> Result<Placed, String> {
        let (x_mm, y_mm, rotate) = match item {
            LabelItem::Text {
                x_mm, y_mm, rotate, ..
            }
            | LabelItem::Barcode {
                x_mm, y_mm, rotate, ..
            }
            | LabelItem::Qr {
                x_mm, y_mm, rotate, ..
            }
            | LabelItem::Datamatrix {
                x_mm, y_mm, rotate, ..
            }
            | LabelItem::Pdf417 {
                x_mm, y_mm, rotate, ..
            }
            | LabelItem::Image {
                x_mm, y_mm, rotate, ..
            } => (*x_mm, *y_mm, *rotate),
            LabelItem::Line { x_mm, y_mm, .. } | LabelItem::Box { x_mm, y_mm, .. } => {
                (*x_mm, *y_mm, None)
            }
        };
        let kind = item.kind();
        let ((x, y), rotate) = self.corner(kind, (x_mm, y_mm), rotate)?;
        let what = self.what(item, content, (x, y), rotate);
        let what = what.map_err(|e| format!("{kind}.{e}"))?;
        // What the service knows the size of must be on the label whole.
        let size = match &what {
            What::Line { width, height } | What::Box { width, height, .. } => (*width, *height),
            What::Image { width, rows, .. } => (*width, *rows),
            // The width a text is wrapped to is the caller's; how high it comes to be, the printer's.
            What::Text {
                block: Some(block), ..
            } if rotate == 0 => (block.width, 0),
            _ => (0, 0),
        };
        self.is_on_the_label(kind, (x, y), size)?;
        Ok(Placed { x, y, rotate, what })
    }

    /// A length of an item in dots, one at least.
    fn length(&self, field: &str, mm: f64) -> Result<u32, String> {
        if mm <= 0.0 {
            return Err(format!("{field} must be above 0"));
        }
        within(field, mm, &(0.0..=*wire::SIDE_MM.end()))?;
        Ok(dots(mm, self.dpi).max(1))
    }

    fn what(
        &self,
        item: &LabelItem,
        content: &str,
        at: (u32, u32),
        rotate: u16,
    ) -> Result<What, String> {
        Ok(match item {
            LabelItem::Text {
                font,
                scale_x,
                scale_y,
                height_mm,
                size_pt,
                width_mm,
                lines,
                align,
                overflow,
                ..
            } => {
                if overflow.is_some() {
                    return Err("overflow is for a text the service draws".into());
                }
                self.own_signs("text", content)?;
                let scale = |field, n: &Option<u8>| within(field, n.unwrap_or(1), &wire::SCALES);
                let mut scale = (scale("scale_x", scale_x)?, scale("scale_y", scale_y)?);
                let scaled = scale_x.is_some() || scale_y.is_some();
                let font = self.font(font.as_deref())?;
                let mut height = match height_mm {
                    Some(_) if scaled => {
                        return Err("height_mm or the scales: give one or the other".into())
                    }
                    Some(_) if self.language == LabelLanguage::Tspl => {
                        return Err("height_mm is not for tspl: scale_y is, or size_pt".into())
                    }
                    Some(mm) => {
                        let mm = within("height_mm", *mm, &wire::LETTER_MM)?;
                        Some(dots(mm, self.dpi))
                    }
                    None => None,
                };
                match size_pt {
                    Some(_) if !is_truetype(&font) => {
                        return Err(format!(
                            "size_pt is for a TrueType font (NAME.TTF), and {font:?} is none"
                        ))
                    }
                    None if !is_truetype(&font) => {}
                    _ if scaled => {
                        return Err("scale_x and scale_y are not for a TrueType font".into())
                    }
                    Some(_) if height.is_some() => {
                        return Err("size_pt or height_mm: give one or the other".into())
                    }
                    Some(pt) => {
                        let pt = within("size_pt", *pt, &wire::SIZE_PT)?;
                        match self.language {
                            LabelLanguage::Tspl => scale = (pt, pt),
                            LabelLanguage::Zpl => height = Some(points(pt, self.dpi)),
                        }
                    }
                    None if height.is_none() => {
                        return Err("size_pt must be given for a TrueType font".into())
                    }
                    None => {}
                }
                let block = match width_mm {
                    Some(mm) => {
                        let line = match self.language {
                            LabelLanguage::Tspl => tspl::line(&font, scale.1, self.dpi),
                            LabelLanguage::Zpl => Some(height.unwrap_or(zpl::letter(scale.1))),
                        };
                        let width = self.length("width_mm", *mm)?;
                        let (height, lines) = self.lines(*lines, line, at.1, rotate)?;
                        Some(Block {
                            width,
                            height,
                            lines,
                            align: align.unwrap_or_default(),
                        })
                    }
                    None if lines.is_some() || align.is_some() => {
                        return Err("lines and align are for a text with width_mm".into())
                    }
                    None => None,
                };
                What::Text {
                    text: content.to_string(),
                    font,
                    scale,
                    height,
                    block,
                }
            }
            LabelItem::Barcode {
                symbology,
                height_mm,
                text,
                module,
                ..
            } => {
                let height = height_mm.unwrap_or(wire::DEFAULT_BARCODE_MM);
                within("height_mm", height, &wire::BARCODE_MM)?;
                let module = module.unwrap_or(wire::DEFAULT_MODULE);
                within("module", module, &wire::MODULES)?;
                if self.language == LabelLanguage::Tspl {
                    within("module", module, &tspl::modules(*symbology))?;
                }
                let data = barcode_data(*symbology, content)?;
                self.own_signs("data", &data)?;
                if self.language == LabelLanguage::Tspl
                    && *symbology == Symbology::Gs1128
                    && data.contains('!')
                {
                    return Err("data of gs1_128 has \"!\", and tspl takes it for a command".into());
                }
                What::Barcode {
                    symbology: *symbology,
                    data,
                    height: dots(height, self.dpi).max(1),
                    below: text.unwrap_or_default() == BarcodeText::Below,
                    module,
                }
            }
            LabelItem::Qr { cell, ecc, .. } => {
                let data = content;
                let ecc = ecc.unwrap_or_default();
                let cell = within("cell", cell.unwrap_or(wire::DEFAULT_CELL), &wire::CELLS)?;
                if data.is_empty() || data.len() > ecc.max_bytes() {
                    return Err(format!(
                        "data must be 1 to {} bytes with ecc {ecc:?}, got {}",
                        ecc.max_bytes(),
                        data.len()
                    ));
                }
                // The lines of a visiting card or of a payment.
                let control = |c: &char| c.is_control() && !['\r', '\n'].contains(c);
                if let Some(c) = data.chars().find(control) {
                    let code = u32::from(c);
                    return Err(format!("data has U+{code:04X}, a control character"));
                }
                self.own_signs("data", data)?;
                if self.language == LabelLanguage::Zpl && rotate != 0 {
                    return Err(format!(
                        "rotate {rotate} is not for zpl: it turns no QR code"
                    ));
                }
                What::Qr {
                    data: data.to_string(),
                    cell,
                    ecc,
                }
            }
            LabelItem::Datamatrix { module, .. } => {
                let data = content;
                let module = module.unwrap_or(wire::DEFAULT_CELL);
                within("module", module, &wire::CELLS)?;
                let count = data.chars().count();
                let right = |c: char| is_plain(c) || c == wire::GS;
                let chars = wire::DATAMATRIX_CHARS;
                let nothing = data.chars().all(|c| c == wire::GS);
                if nothing || !chars.contains(&count) || !data.chars().all(right) {
                    let (least, most) = (chars.start(), chars.end());
                    return Err(format!(
                        "data must be {least} to {most} characters of ASCII, space to \"~\", and GS"
                    ));
                }
                self.own_signs("data", data)?;
                What::Datamatrix {
                    data: data.to_string(),
                    module,
                    area: self.left(at),
                }
            }
            LabelItem::Pdf417 {
                module, height_mm, ..
            } => {
                let data = content;
                let height = height_mm.unwrap_or(wire::DEFAULT_BARCODE_MM);
                within("height_mm", height, &wire::BARCODE_MM)?;
                let module = module.unwrap_or(wire::DEFAULT_MODULE);
                within("module", module, &wire::PDF417_MODULES)?;
                let chars = wire::PDF417_CHARS;
                if !chars.contains(&data.chars().count()) || !data.chars().all(is_plain) {
                    let (least, most) = (chars.start(), chars.end());
                    return Err(format!(
                        "data must be {least} to {most} characters of ASCII, space to \"~\""
                    ));
                }
                self.own_signs("data", data)?;
                What::Pdf417 {
                    data: data.to_string(),
                    module,
                    height: dots(height, self.dpi).max(1),
                    width: self.along(at, rotate),
                }
            }
            LabelItem::Image { width_mm, .. } => {
                let most = match width_mm {
                    Some(mm) => self.length("width_mm", *mm)?,
                    None => self.along(at, rotate),
                };
                let picture = image::picture(content, u16::try_from(most).unwrap_or(u16::MAX));
                // It names the field with the item: `image.data`.
                let picture = picture.map_err(|e| {
                    let e = e.strip_prefix("image.").unwrap_or(&e);
                    e.to_string()
                })?;
                What::image(&picture.turned(rotate))
            }
            LabelItem::Line {
                width_mm,
                height_mm,
                ..
            } => What::Line {
                width: self.length("width_mm", *width_mm)?,
                height: self.length("height_mm", *height_mm)?,
            },
            LabelItem::Box {
                width_mm,
                height_mm,
                thickness_mm,
                ..
            } => {
                let width = self.length("width_mm", *width_mm)?;
                let height = self.length("height_mm", *height_mm)?;
                let thickness = thickness_mm.unwrap_or(wire::DEFAULT_THICKNESS_MM);
                within("thickness_mm", thickness, &wire::THICKNESS_MM)?;
                What::Box {
                    width,
                    height,
                    // A thicker frame than the box is wide would make it wider.
                    thickness: dots(thickness, self.dpi).clamp(1, width.min(height)),
                }
            }
        })
    }

    /// What is left of the label from `at`, across and down: a dot at least.
    fn left(&self, at: (u32, u32)) -> (u32, u32) {
        let (width, height) = self.size_dots;
        let left = |side: u32, at: u32| side.saturating_sub(at).max(1);
        (left(width, at.0), left(height, at.1))
    }

    /// What is left of it along the rows of an item that is turned.
    fn along(&self, at: (u32, u32), rotate: u16) -> u32 {
        let (across, down) = self.left(at);
        if [90, 270].contains(&rotate) {
            down
        } else {
            across
        }
    }

    /// How high a wrapped text is, and in how many lines. `line`: how high one is, if the font tells.
    fn lines(
        &self,
        lines: Option<u16>,
        line: Option<u32>,
        y: u32,
        rotate: u16,
    ) -> Result<(u32, u32), String> {
        if let Some(n) = lines {
            let n = u32::from(within("lines", n, &wire::LINES)?);
            return match line {
                Some(line) => Ok((n * line, n)),
                None => Err("lines: how high a line of this font is is not known".into()),
            };
        }
        if rotate != 0 {
            return Err("lines must be given for a text with width_mm that is turned".into());
        }
        let (_, down) = self.left((0, y));
        let most = u32::from(*wire::LINES.end());
        let fit = line.map_or(most, |line| down / line.max(1));
        Ok((down, fit.clamp(1, most)))
    }

    /// The font, by the printer's own name of it.
    fn font(&self, font: Option<&str>) -> Result<String, String> {
        let (default, right, form) = match self.language {
            LabelLanguage::Tspl => (tspl::FONT, tspl::is_font as fn(&str) -> bool, tspl::FONTS),
            LabelLanguage::Zpl => (zpl::FONT, zpl::is_font as fn(&str) -> bool, zpl::FONTS),
        };
        let font = font.unwrap_or(default);
        if !right(font) {
            return Err(format!("font {font:?} is not a font's name: {form}"));
        }
        Ok(font.to_string())
    }

    /// TSPL's own signs in a quoted text (`\["]`, `\[R]`, `\[L]`) begin with these two characters, and
    /// it has no way to write them for themselves.
    fn own_signs(&self, field: &str, text: &str) -> Result<(), String> {
        if self.language == LabelLanguage::Tspl && text.contains(tspl::SIGN) {
            return Err(format!(
                "{field} has {:?} in it, with which tspl begins its own signs",
                tspl::SIGN
            ));
        }
        Ok(())
    }
}

/// The characters of Code 39 and Code 93 besides digits and capital letters.
const CODE_39: &str = " -.$/+%";

/// A character of ASCII that is no command to anybody.
fn is_plain(c: char) -> bool {
    (' '..='~').contains(&c)
}

/// What the printer is given for `data`; or why no such bar code can be.
fn barcode_data(symbology: Symbology, data: &str) -> Result<String, String> {
    let chars = BARCODE_CHARS;
    let (least, most) = (chars.start(), chars.end());
    let digits = data.chars().all(|c| c.is_ascii_digit());
    let count = data.chars().count();
    let long = chars.contains(&count);
    let name = format!("{symbology:?}").to_lowercase();
    let with_check = match symbology {
        Symbology::Code128 => {
            if !long || !data.chars().all(is_plain) {
                return Err(format!(
                    "data of code128 must be {least} to {most} characters of ASCII, space to \"~\""
                ));
            }
            return Ok(data.to_string());
        }
        Symbology::Gs1128 => {
            // A value between two separators, and no separator at the ends.
            let mut values = data.split(wire::GS);
            let right = values.all(|value| {
                let ai = value.as_bytes().get(..2);
                ai.is_some_and(|ai| ai.iter().all(u8::is_ascii_digit)) && value.len() > 2
            });
            if !right || !long || !data.chars().all(|c| is_plain(c) || c == wire::GS) {
                return Err(format!(
                    "data of gs1_128 must be 3 to {most} characters of ASCII, space to \"~\", with \
                     GS between the values, each of which begins with the digits of its identifier"
                ));
            }
            return Ok(data.to_string());
        }
        Symbology::Code39 | Symbology::Code93 => {
            let has = |c: char| c.is_ascii_digit() || c.is_ascii_uppercase() || CODE_39.contains(c);
            if !long || !data.chars().all(has) {
                return Err(format!(
                    "data of {name} must be {least} to {most} digits, capital Latin letters and \
                     {CODE_39:?}"
                ));
            }
            return Ok(data.to_string());
        }
        Symbology::Itf => {
            if !digits || !long || !count.is_multiple_of(2) {
                return Err(format!(
                    "data of itf must be an even number of digits, {most} at most"
                ));
            }
            return Ok(data.to_string());
        }
        Symbology::Ean13 => 13,
        Symbology::Ean8 => 8,
        Symbology::Upca => 12,
        Symbology::Itf14 => 14,
    };
    if !digits || !(with_check - 1..=with_check).contains(&count) {
        return Err(format!(
            "data of {name} must be {} digits, or {with_check} with the check digit",
            with_check - 1
        ));
    }
    let (body, check) = data.split_at(with_check - 1);
    let right = check_digit(body);
    if !check.is_empty() && check != right.to_string() {
        return Err(format!(
            "data {data} has the check digit {check}, and it must be {right}"
        ));
    }
    Ok(body.to_string())
}

/// How much of a PDF417 may be spoilt, 0 to 8: for a code of a few dozen characters two are enough,
/// and for a few hundred three.
pub(crate) const PDF417_LEVEL: u8 = 3;

/// The data of a DataMatrix with `sign` before what is not a letter, as both languages have it: FNC1 is
/// `1`, the separator `]`, and the sign itself is written twice.
pub(crate) fn datamatrix(data: &str, sign: char) -> String {
    let (gs1, data) = match data.strip_prefix(wire::GS) {
        Some(rest) => (true, rest),
        None => (false, data),
    };
    let mut out = String::new();
    if gs1 {
        out.extend([sign, '1']);
    }
    for c in data.chars() {
        match c {
            wire::GS => out.extend([sign, ']']),
            c if c == sign => out.extend([sign, sign]),
            c => out.push(c),
        }
    }
    out
}

/// A part of a GS1-128, which begins in the set of pairs of digits (C). How each is written, the
/// language says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Gs1<'a> {
    /// At the beginning, and for each separator; the same in every set.
    Fnc1,
    /// From here on a character each.
    SetB,
    /// From here on digits, in pairs.
    SetC,
    Data(&'a str),
}

/// GS1 data cut into what goes in pairs of digits and the rest. It begins with two digits
/// ([`barcode_data`]).
pub(crate) fn gs1_parts(data: &str) -> Vec<Gs1<'_>> {
    let mut parts = vec![Gs1::Fnc1];
    let (mut pairs, mut rest) = (true, data);
    while !rest.is_empty() {
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        // Shorter than this, going there and back takes more than it saves.
        let worth_it = digits >= 4 && digits.is_multiple_of(2);
        let taken = if rest.starts_with(wire::GS) {
            parts.push(Gs1::Fnc1);
            1
        } else if pairs && digits < 2 {
            parts.push(Gs1::SetB);
            pairs = false;
            0
        } else if !pairs && worth_it {
            parts.push(Gs1::SetC);
            pairs = true;
            0
        } else {
            let taken = if pairs { 2 } else { 1 };
            parts.push(Gs1::Data(&rest[..taken]));
            taken
        };
        rest = &rest[taken..];
    }
    parts
}

/// The last digit of an EAN, a UPC or an ITF-14 with these digits before it: they are weighed by 3 and
/// 1 in turn, the last one by 3.
pub(crate) fn check_digit(digits: &str) -> u32 {
    let digits = digits.chars().rev().filter_map(|c| c.to_digit(10));
    let weighed = digits.zip([3, 1].into_iter().cycle()).map(|(d, w)| d * w);
    let sum: u32 = weighed.sum();
    (10 - sum % 10) % 10
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_millimetre_is_as_many_dots_as_the_printer_has_in_it() {
        for (mm, at_203, at_300, at_600) in [
            (0.0, 0, 0, 0),
            (0.1, 1, 1, 2),
            (0.3, 2, 4, 7),
            (1.0, 8, 12, 24),
            (2.0, 16, 24, 47),
            (10.0, 80, 118, 236),
            (25.4, 203, 300, 600),
            (40.0, 320, 472, 945),
            (58.0, 464, 685, 1370),
            (58.5, 468, 691, 1382),
            (300.0, 2398, 3543, 7087),
        ] {
            let got = [203, 300, 600].map(|dpi| dots(mm, dpi));
            assert_eq!(got, [at_203, at_300, at_600], "{mm} mm");
        }
    }

    #[test]
    fn a_point_is_the_seventy_second_part_of_an_inch() {
        for (pt, at_203, at_300, at_600) in [
            (4, 11, 17, 33),
            (9, 25, 38, 75),
            (12, 34, 50, 100),
            (72, 203, 300, 600),
            (200, 564, 833, 1667),
        ] {
            let got = [203, 300, 600].map(|dpi| points(pt, dpi));
            assert_eq!(got, [at_203, at_300, at_600], "{pt} pt");
        }
    }

    #[test]
    fn a_length_is_written_with_its_one_decimal_or_without() {
        for (mm, want) in [(58.0, "58"), (58.5, "58.5"), (0.0, "0"), (10.1, "10.1")] {
            assert_eq!(tenths("w", mm).unwrap().to_string(), want);
        }
        let e = tenths("w", 58.25).unwrap_err();
        assert_eq!(e, "w 58.25 has more than one decimal");
    }

    #[test]
    fn the_check_digit_is_the_one_on_goods() {
        // Numbers printed in the descriptions of these codes.
        for (digits, check) in [
            ("400638133393", 1),
            ("590123412345", 7),
            ("9638507", 4),
            ("03600029145", 2),
            ("1540014128876", 3),
            ("000000000000", 0),
        ] {
            assert_eq!(check_digit(digits), check, "{digits}");
        }
    }
}
