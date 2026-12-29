//! Lane R: what is on paper. A job goes through the service to a fake printer; its bytes are read
//! back by [`crate::paper`] and held against the job, item by item, and the preview of the same job
//! against what was read. The same job is laid out and planned for a Windows driver's page too.
//!
//! What cannot be checked here: what GDI makes of the plan (the glyphs it draws, a font it puts in
//! another's place), and what a printer makes of the commands.

use std::collections::{BTreeSet, VecDeque};

use print_contract::v2::{
    Barcode, BarcodeText, Beep, Cell, Column, Double, ErrorAnswer, Images, Item, JobAnswer,
    Outcome, Preview, PreviewKind, PreviewLine, Profile, Qr, SkippedItem, StoredLogo, Substituted,
    Unencodable,
};
use print_contract::{reason, Align, Base, Cut, Size};
use print_service::caps::Capabilities;
use print_service::plan::{
    metrics, mm10_to_px, plan, qr_matrix, Cmd, Grid, PageInfo, Plan, PlanError, MIN_CELL,
};
use print_service::printers::Registry;
use print_service::render::{drawing_layout_framed, Block, Frame, Layout};
use print_service::{api, fit, Settings};
use proptest::prelude::*;
use serde_json::json;

use crate::codes::{barcode_data, barcode_modules, is_after, is_centred, BARCODE_QUIET, QR_QUIET};
use crate::common::{check_met, ok, post_json, seeds, virtually, Tally, Verdict};
use crate::fake::World;
use crate::images;
use crate::jobs::{has, has_unseen, items_2, profile_2, stand_in, Sheet};
use crate::paper::{read, Dots, Token};
use crate::tables::{self, text_of, Printed};

/// What came of a job.
pub struct Done {
    pub preview: Result<Preview, ErrorAnswer>,
    code: u16,
    pub answer: JobAnswer,
    /// What the printer got.
    pub bytes: Option<Vec<u8>>,
}

/// A job on a fresh printer: its preview, then the job, then the same again with another id.
pub async fn print(items: &[Item], beep: bool, profile: &Profile) -> Result<Done, String> {
    let world = World::new();
    let reg = Registry::start_on(&Settings::default(), world.systems());
    let app = api::router(reg);
    let body = |n: u8| {
        json!({
            "schema_version": 2,
            "printer": {
                "connection": {"kind": "tcp", "address": "192.0.2.10:9100"},
                "profile": profile,
            },
            "mode": "wait",
            "job_id": format!("order-{n}"),
            "beep": beep,
            "items": items,
        })
    };
    let (code, shown) = post_json(&app, "/v2/preview", &body(0)).await;
    ok(world.made().is_empty(), || {
        "a printer was made for a preview".to_string()
    })?;
    let preview = if code == 200 {
        Ok(serde_json::from_value(shown).unwrap())
    } else {
        Err(serde_json::from_value(shown).unwrap())
    };
    let mut done = Vec::new();
    for n in 0..2 {
        let before = world.attempts().len();
        let (code, answer) = post_json(&app, "/v2/print", &body(n)).await;
        let answer: JobAnswer = serde_json::from_value(answer).unwrap();
        ok(!answer.duplicate, || {
            format!("job {n} is called a repeat: {answer:?}")
        })?;
        let bytes = world.attempts().into_iter().nth(before).map(|a| a.bytes);
        done.push((code, answer, bytes));
    }
    ok(done[0].2 == done[1].2, || {
        "the same job came out in two ways".to_string()
    })?;
    let (code_of_job, answer, bytes) = done.swap_remove(0);
    ok(code == code_of_job, || {
        format!("{code} for the preview, {code_of_job} for the job")
    })?;
    Ok(Done {
        preview,
        code,
        answer,
        bytes,
    })
}

/// Why a job must be refused, by the contract: the first item with something wrong, the reason, the
/// character. (Of a table any of its unprintable ones: which comes first is a matter of its lines.)
#[derive(Debug, PartialEq)]
struct Refused {
    index: usize,
    code: &'static str,
    characters: Vec<char>,
}

impl Refused {
    fn is(&self, index: Option<usize>, code: &str, character: Option<char>) -> bool {
        let same = match character {
            Some(c) => self.characters.contains(&c),
            None => self.characters.is_empty(),
        };
        same && (index, code) == (Some(self.index), self.code)
    }
}

fn refusal(
    items: &[Item],
    sheet: &Sheet,
    has_qr: bool,
    prints: impl Fn(char) -> bool,
) -> Option<Refused> {
    items.iter().enumerate().find_map(|(index, item)| {
        let refused = |code, characters| Refused {
            index,
            code,
            characters,
        };
        let unprintable = |text: &str| {
            let c = text.chars().find(|c| !prints(*c))?;
            Some(refused(reason::CHAR_NOT_IN_CODE_PAGE, vec![c]))
        };
        let bad = |code| Some(refused(code, Vec::new()));
        match item {
            Item::Text { text, .. } => unprintable(&text.replace('\n', "")),
            Item::Pair { left, right, .. } => unprintable(left).or_else(|| unprintable(right)),
            Item::Table {
                columns,
                rows,
                condensed,
            } => {
                let line = if *condensed {
                    sheet.condensed
                } else {
                    sheet.width
                };
                let of_cell = |cell: &Cell| {
                    let ends_a_line = |c: char| c == '\n' && !cell.nowrap;
                    let wrong = |c: &char| !prints(*c) && !ends_a_line(*c);
                    cell.text.chars().filter(wrong).collect::<Vec<_>>()
                };
                let wrong: Vec<char> = rows.iter().flatten().flat_map(of_cell).collect();
                if tables::widths(columns, line).is_none() {
                    bad(reason::BAD_REQUEST)
                } else {
                    (!wrong.is_empty()).then(|| refused(reason::CHAR_NOT_IN_CODE_PAGE, wrong))
                }
            }
            Item::Rule { ch } if ch.chars().count() != 1 => bad(reason::BAD_ITEM),
            Item::Rule { ch } => unprintable(ch),
            Item::Qr { .. } if !has_qr => bad(reason::QR_NOT_SUPPORTED),
            Item::Qr { data, size } => {
                let wrong_size = size.is_some_and(|s| !(1..=16).contains(&s));
                let wrong = wrong_size || !(1..=2331).contains(&data.len());
                wrong.then(|| refused(reason::BAD_ITEM, Vec::new()))
            }
            Item::Barcode { .. }
            | Item::Image { .. }
            | Item::Logo { .. }
            | Item::Feed { .. }
            | Item::Cut {}
            | Item::Drawer {} => None,
        }
    })
}

/// What was replaced: how many, and the first ones.
#[derive(Default)]
struct Replaced {
    count: usize,
    named: Vec<String>,
}

impl Replaced {
    fn add(&mut self, c: char) {
        self.count += 1;
        let c = c.to_string();
        if self.named.len() < 8 && !self.named.contains(&c) {
            self.named.push(c);
        }
    }

    /// `text` as it must be on paper.
    fn text(&mut self, text: &str, prints: &dyn Fn(char) -> bool) -> String {
        let mut out = String::new();
        for c in text.chars() {
            if prints(c) || c.is_control() {
                out.push(c);
            } else {
                self.add(c);
                out.push_str(stand_in(c, prints));
            }
        }
        out
    }

    /// The data of a QR code that is printed as text: no control character of it is.
    fn data(&mut self, data: &str, prints: &dyn Fn(char) -> bool) -> String {
        let mut out = String::new();
        for c in data.chars() {
            if c.is_control() && c != '\n' {
                self.add(c);
                out.push('?');
            } else {
                out += &self.text(&c.to_string(), prints);
            }
        }
        out
    }

    /// The same for all the texts of a job.
    fn items(&mut self, items: &[Item], prints: &dyn Fn(char) -> bool) -> Vec<Item> {
        let mut done = items.to_vec();
        for item in &mut done {
            match item {
                Item::Text { text, .. } | Item::Rule { ch: text } => {
                    *text = self.text(text, prints);
                }
                Item::Pair { left, right, .. } => {
                    *left = self.text(left, prints);
                    *right = self.text(right, prints);
                }
                Item::Table { rows, .. } => *rows = self.rows(rows, prints),
                _ => {}
            }
        }
        done
    }

    fn rows(&mut self, rows: &[Vec<Cell>], prints: &dyn Fn(char) -> bool) -> Vec<Vec<Cell>> {
        let mut rows = rows.to_vec();
        for cell in rows.iter_mut().flatten() {
            cell.text = self.text(&cell.text, prints);
        }
        rows
    }

    /// As an answer says it.
    fn told(&self) -> Option<Substituted> {
        (self.count > 0).then(|| Substituted {
            count: self.count,
            characters: self.named.join(" "),
        })
    }
}

fn len(s: &str) -> usize {
    s.chars().count()
}

fn words(s: &str) -> VecDeque<String> {
    let words = s.split(' ').filter(|w| !w.is_empty());
    words.map(String::from).collect()
}

/// That `lines` hold the words of `text` in their order and nothing else, a word in one piece unless
/// it is longer than `cut_over`: then every piece but the last ends its line.
fn holds_words(lines: &[String], text: &str, cut_over: usize) -> Verdict {
    let wrong = |why: &str| format!("{why}: {text:?} came out as {lines:?}");
    let mut left = words(text);
    for line in lines {
        let mut pieces = words(line);
        while let Some(piece) = pieces.pop_front() {
            let word = left.pop_front().ok_or_else(|| wrong("too many words"))?;
            let rest = word.strip_prefix(piece.as_str());
            let rest = rest.ok_or_else(|| wrong("a word lost or changed"))?;
            if !rest.is_empty() {
                ok(len(&word) > cut_over && pieces.is_empty(), || {
                    wrong("a word cut")
                })?;
                left.push_front(rest.to_string());
            }
        }
    }
    ok(left.is_empty(), || wrong("words are missing"))
}

/// The lines of a `text` item (R2, R3).
fn text_is(lines: &[String], text: &str, width: usize) -> Verdict {
    let mut rest = lines;
    for paragraph in text.split('\n') {
        // One that fits is printed as it is, its spaces too.
        let n = if len(paragraph) <= width {
            ok(rest.first().is_some_and(|l| l == paragraph), || {
                format!("{paragraph:?} is not a line of its own: {rest:?}")
            })?;
            1
        } else {
            let taken = |n: &usize| holds_words(&rest[..*n], paragraph, width).is_ok();
            let n = (1..=rest.len()).find(taken);
            n.ok_or_else(|| format!("{paragraph:?} came out as {rest:?}"))?
        };
        rest = &rest[n..];
    }
    ok(rest.is_empty(), || {
        format!("lines nobody asked for: {rest:?}")
    })
}

/// The lines of a `pair` item (R4): the right part whole at the right edge, whatever the left one.
fn pair_is(lines: &[String], left: &str, right: &str, width: usize) -> Verdict {
    let wrong = |why: &str| format!("{why}: {left:?} and {right:?} came out as {lines:?}");
    let (last, before) = lines.split_last().ok_or_else(|| wrong("nothing"))?;
    if right.is_empty() {
        text_is(lines, left, width)
    } else if len(right) > width {
        // It takes lines of its own.
        ok(len(last) == width, || wrong("not at the right edge"))?;
        holds_words(lines, &format!("{left} {right}"), width)
    } else {
        ok(len(last) == width, || wrong("not at the right edge"))?;
        let beside = last.strip_suffix(right);
        let beside = beside.ok_or_else(|| wrong("the right part is not whole"))?;
        ok(words(beside).is_empty() || beside.ends_with(' '), || {
            wrong("no space between the parts")
        })?;
        // Beside the right part a word has less room.
        let room = if words(beside).is_empty() {
            width
        } else {
            width.saturating_sub(len(right) + 1)
        };
        let mut lefts = before.to_vec();
        lefts.push(beside.to_string());
        holds_words(&lefts, left, room)
    }
}

/// The lines of a `table`: those the contract says, none wider than `width`, and a cell that is not
/// broken whole in one of them.
fn table_is(lines: &[Printed], columns: &[Column], rows: &[Vec<Cell>], width: usize) -> Verdict {
    let texts: Vec<String> = lines.iter().map(|line| text_of(line)).collect();
    ok(texts.iter().all(|line| len(line) <= width), || {
        format!("wider than {width}: {texts:#?}")
    })?;
    let whole = |cell: &&Cell| cell.nowrap && len(&cell.text) <= width;
    for cell in rows.iter().flatten().filter(whole) {
        ok(texts.iter().any(|line| line.contains(&cell.text)), || {
            format!("{:?} is not whole in {texts:#?}", cell.text)
        })?;
    }
    let want = tables::on_paper(columns, rows, width);
    ok(lines == want, || {
        let want: Vec<String> = want.iter().map(|line| text_of(line)).collect();
        format!("{texts:#?} instead of {want:#?} (or other letters are bold)")
    })
}

/// `data` in lines of `width` characters.
fn pieces(data: &str, width: usize) -> Vec<String> {
    let chars: Vec<char> = data.chars().collect();
    chars.chunks(width).map(String::from_iter).collect()
}

/// How a text is printed.
#[derive(Clone, Copy, Default)]
struct Look {
    align: Align,
    bold: bool,
    size: Size,
    condensed: bool,
    /// How many times as wide and as high.
    scale: Option<(u8, u8)>,
    underline: bool,
    inverse: bool,
}

impl Look {
    /// That of a `text` with this `width` and `height`, and whether they are lowered.
    fn scaled(self, width: Option<u8>, height: Option<u8>, sheet: &Sheet) -> (Look, bool) {
        let asked = (width.unwrap_or(1), height.unwrap_or(1));
        let most = sheet.max_scale;
        let scale = (asked.0.min(most), asked.1.min(most));
        let given = width.or(height).is_some();
        let look = Look {
            scale: given.then_some(scale),
            ..self
        };
        (look, given && scale != asked)
    }

    /// How many of its characters a line of `sheet` has.
    fn width(&self, sheet: &Sheet) -> usize {
        let width = if self.condensed {
            sheet.condensed
        } else {
            sheet.width
        };
        let of_size = match self.size {
            Size::DoubleWidth | Size::Double => 2,
            Size::Normal | Size::DoubleHeight => 1,
        };
        width / self.scale.map_or(of_size, |(wide, _)| usize::from(wide))
    }

    fn mode(&self) -> u8 {
        let bits = match self.size {
            Size::Normal => 0,
            Size::DoubleHeight => 0x10,
            Size::DoubleWidth => 0x20,
            Size::Double => 0x30,
        };
        bits + if self.bold { 8 } else { 0 }
    }

    /// The line of a preview with it.
    fn line(&self, text: &str) -> PreviewLine {
        PreviewLine {
            kind: PreviewKind::Text,
            text: text.into(),
            align: self.align,
            bold: self.bold,
            scale: self.scale.map(|(wide, high)| [wide, high]),
            underline: self.underline,
            inverse: self.inverse,
            double: match self.size {
                Size::Normal => None,
                Size::DoubleHeight => Some(Double::Height),
                Size::DoubleWidth => Some(Double::Width),
                Size::Double => Some(Double::Both),
            },
            condensed: self.condensed,
            size: None,
            height: None,
        }
    }
}

const CENTRED: Look = Look {
    align: Align::Center,
    bold: false,
    size: Size::Normal,
    condensed: false,
    scale: None,
    underline: false,
    inverse: false,
};

/// What a run of the property must have met, and in how many cases at least one of them
/// ([`check_met`]).
const MET: [(&str, u32); 19] = [
    ("a print area", 16),
    ("a QR code sent as a raster image", 64),
    ("a QR code sent as a column image", 64),
    ("a QR code drawn smaller", 64),
    ("a QR code printed as text", 128),
    ("a bar code of the printer's own", 64),
    ("a bar code drawn", 64),
    ("a bar code printed as text", 64),
    ("condensed text wrapped", 32),
    ("a beep", 32),
    ("a density", 16),
    ("enlarged text", 32),
    ("text enlarged less than asked", 64),
    ("underlined or inverse text", 32),
    ("a table", 32),
    ("cells of a table under their row", 32),
    ("an image", 32),
    ("an image made smaller", 64),
    ("a stored logo", 64),
];

/// A printed job read from its first command to its last. What it finds is what the answers must
/// say.
struct Reader<'a> {
    sheet: &'a Sheet,
    tokens: VecDeque<Token>,
    /// The most bytes the job may take.
    most: usize,
    skipped: Vec<SkippedItem>,
    replaced: Replaced,
    qr_size_used: Option<u8>,
    qr_as_text: bool,
    barcode_as_text: bool,
    scale_lowered: bool,
    image_skipped: bool,
    logo_skipped: bool,
    /// The lines and the codes, from top to bottom.
    shown: Vec<PreviewLine>,
    /// Which of [`MET`].
    met: BTreeSet<&'static str>,
}

impl Reader<'_> {
    fn expect(&mut self, want: Token) -> Verdict {
        let got = self.tokens.pop_front();
        ok(got.as_ref() == Some(&want), || {
            format!("{got:?} instead of {want:?}")
        })
    }

    fn align(&mut self, align: Align) -> Verdict {
        self.expect(Token::Align(match align {
            Align::Left => 0,
            Align::Center => 1,
            Align::Right => 2,
        }))
    }

    /// A text of the job as it must be on paper.
    fn on_paper(&mut self, text: &str) -> String {
        self.most += 8 * len(text);
        let page = self.sheet.page;
        if self.sheet.substitutes {
            self.replaced.text(text, &|c| has(page, c))
        } else {
            text.to_string()
        }
    }

    /// The lines of one item (R1), and how many characters they may have.
    fn lines(&mut self, look: Look) -> Result<(Vec<String>, usize), String> {
        self.align(look.align)?;
        self.expect(Token::Mode(look.mode()))?;
        if look.condensed {
            self.expect(Token::Font(1))?;
        }
        if let Some((wide, high)) = look.scale {
            self.expect(Token::Scale(wide, high))?;
            self.met.insert("enlarged text");
        }
        if look.underline {
            self.expect(Token::Underline(true))?;
        }
        if look.inverse {
            self.expect(Token::Inverse(true))?;
        }
        let mut lines = Vec::new();
        while let Some(Token::Line(line)) = self.tokens.front() {
            lines.push(line.clone());
            self.tokens.pop_front();
        }
        // Whatever the item changed is as before it.
        if look.inverse {
            self.expect(Token::Inverse(false))?;
        }
        if look.underline {
            self.expect(Token::Underline(false))?;
        }
        if look.underline || look.inverse {
            self.met.insert("underlined or inverse text");
        }
        if look.scale.is_some() {
            self.expect(Token::Scale(1, 1))?;
        }
        if look.condensed {
            self.expect(Token::Font(0))?;
            if lines.len() > 1 {
                self.met.insert("condensed text wrapped");
            }
        }
        let width = look.width(self.sheet);
        ok(lines.iter().all(|l| len(l) <= width), || {
            format!("wider than {width}: {lines:?}")
        })?;
        self.shown.extend(lines.iter().map(|l| look.line(l)));
        Ok((lines, width))
    }

    fn text(&mut self, on_paper: &str, look: Look) -> Verdict {
        let (lines, width) = self.lines(look)?;
        text_is(&lines, on_paper, width)
    }

    fn table(&mut self, columns: &[Column], rows: &[Vec<Cell>], condensed: bool) -> Verdict {
        let page = self.sheet.page;
        let rows = if self.sheet.substitutes {
            self.replaced.rows(rows, &|c| has(page, c))
        } else {
            rows.to_vec()
        };
        let look = Look {
            condensed,
            ..Look::default()
        };
        self.align(look.align)?;
        self.expect(Token::Mode(look.mode()))?;
        if condensed {
            self.expect(Token::Font(1))?;
        }
        let mut lines: Vec<Printed> = Vec::new();
        while let Some(Token::Line(_) | Token::Marked(_)) = self.tokens.front() {
            match self.tokens.pop_front() {
                Some(Token::Line(line)) => lines.push(line.chars().map(|c| (c, false)).collect()),
                Some(Token::Marked(line)) => lines.push(line),
                _ => {}
            }
        }
        if condensed {
            self.expect(Token::Font(0))?;
        }
        let width = look.width(self.sheet);
        table_is(&lines, columns, &rows, width)?;
        self.met.insert("a table");
        let widths = tables::widths(columns, width).unwrap_or_default();
        let mut cells = rows.iter().flat_map(|row| row.iter().zip(&widths));
        if cells.any(|(cell, width)| cell.nowrap && len(&cell.text) > *width) {
            self.met.insert("cells of a table under their row");
        }
        for line in &lines {
            // The switches to bold and back, and the line feed.
            self.most += line.len() + 6 * columns.len() + 1;
            let bold = |(c, bold): &(char, bool)| *bold || *c == ' ';
            self.shown.push(PreviewLine {
                bold: line.iter().any(|(_, bold)| *bold) && line.iter().all(bold),
                ..look.line(&text_of(line))
            });
        }
        Ok(())
    }

    fn image(&mut self, index: usize, data: &str, align: Align, width: Option<u16>) -> Verdict {
        if !self.sheet.images {
            self.image_skipped = true;
            self.skip(index, "image");
            Ok(())
        } else {
            let paper = self.sheet.dots;
            let (its_own, want) =
                images::on_paper(data, width.map_or(paper, usize::from).min(paper));
            let (width, height) = (want[0].len(), want.len());
            ok(width <= paper, || format!("{width} dots on {paper}"))?;
            self.met.insert("an image");
            if width < its_own {
                self.met.insert("an image made smaller");
            }
            let (picture, unit) = self.picture(match self.sheet.qr {
                Qr::BitImage => Qr::BitImage,
                _ => Qr::Raster,
            })?;
            let left = match align {
                Align::Left => 0,
                Align::Center => (paper - width) / 2,
                Align::Right => paper - width,
            };
            is_after(&picture, (width, height), left, unit, |x, y| want[y][x])?;
            let look = Look {
                align,
                ..Look::default()
            };
            self.shown.push(PreviewLine {
                kind: PreviewKind::Image,
                ..look.line(&format!("[image {width}x{height}]"))
            });
            Ok(())
        }
    }

    fn logo(&mut self, index: usize, number: u8) -> Verdict {
        if self.sheet.logo == StoredLogo::None {
            self.logo_skipped = true;
            self.skip(index, "logo");
            Ok(())
        } else {
            self.met.insert("a stored logo");
            self.align(Align::Center)?;
            self.expect(Token::Logo(self.sheet.logo, number))?;
            self.shown.push(PreviewLine {
                kind: PreviewKind::Logo,
                ..CENTRED.line(&format!("[logo {number}]"))
            });
            self.align(Align::Left)
        }
    }

    /// A picture at the paper's left edge, its bands joined, and what its command counts its dots in.
    fn picture(&mut self, way: Qr) -> Result<(Dots, (usize, usize)), String> {
        self.align(Align::Left)?;
        let columns = way == Qr::BitImage;
        if columns {
            self.expect(Token::Spacing(Some(24)))?;
        }
        let mut picture = Dots::new();
        while let Some(Token::Raster(band) | Token::Columns(band)) = self.tokens.front() {
            let its_way = matches!(self.tokens.front(), Some(Token::Columns(_))) == columns;
            ok(its_way && band.len() <= 48, || {
                format!("a band of {} rows, not the way {way:?}", band.len())
            })?;
            picture.extend(band.iter().cloned());
            self.tokens.pop_front();
        }
        if columns {
            self.expect(Token::Spacing(None))?;
        }
        self.most += (picture.len() + 24) * (self.sheet.dots / 8 + 3);
        Ok((picture, if columns { (1, 24) } else { (8, 1) }))
    }

    /// The place of a code in a preview.
    fn show(&mut self, kind: PreviewKind, data: &str, size: usize, height: Option<u8>) {
        self.shown.push(PreviewLine {
            kind,
            size: Some(size as u8),
            height,
            ..CENTRED.line(data)
        });
    }

    fn qr(&mut self, data: &str, size: Option<u8>) -> Verdict {
        let asked = usize::from(size.unwrap_or(self.sheet.qr_size));
        if self.sheet.qr == Qr::Native {
            self.most += data.len();
            self.align(Align::Center)?;
            self.expect(Token::Qr {
                size: asked as u8,
                data: data.as_bytes().to_vec(),
            })?;
            self.show(PreviewKind::Qr, data, asked, None);
            self.align(Align::Left)
        } else {
            let code = qr_matrix(data)?;
            let modules = code.width as usize;
            let side = modules + 2 * QR_QUIET;
            let fits = |size: &usize| side * size <= self.sheet.dots;
            let size = (2..=asked.max(2)).rev().find(fits);
            if let Some(size) = size {
                if size != asked {
                    let least = self.qr_size_used.unwrap_or(u8::MAX);
                    self.qr_size_used = Some(least.min(size as u8));
                    self.met.insert("a QR code drawn smaller");
                }
                self.met.insert(if self.sheet.qr == Qr::Raster {
                    "a QR code sent as a raster image"
                } else {
                    "a QR code sent as a column image"
                });
                let (picture, unit) = self.picture(self.sheet.qr)?;
                let module = |dot: usize| {
                    let module = (dot / size).checked_sub(QR_QUIET)?;
                    (module < modules).then_some(module as u32)
                };
                let dark = |x, y| {
                    let (x, y) = (module(x), module(y));
                    x.zip(y).is_some_and(|(x, y)| code.dark(x, y))
                };
                let dots = side * size;
                is_centred(&picture, (dots, dots), self.sheet.dots, unit, dark)?;
                self.show(PreviewKind::Qr, data, size, None);
                Ok(())
            } else {
                self.qr_as_text = true;
                self.met.insert("a QR code printed as text");
                self.most += 8 * data.len();
                let page = self.sheet.page;
                let text = self.replaced.data(data, &|c| has(page, c));
                self.text(&text, Look::default())
            }
        }
    }

    fn barcode(&mut self, data: &str, height: u8, below: bool) -> Verdict {
        let paper = self.sheet.dots;
        let modules = match self.sheet.barcode {
            // All of it in one set: a start, a symbol a character, the check; the stop.
            Barcode::Native => 11 * (data.len() + 2) + 13,
            _ => barcode_modules(data),
        };
        let across = |size: usize| (modules + 2 * BARCODE_QUIET) * size;
        let size = [2, 1].into_iter().find(|size| across(*size) <= paper);
        match (self.sheet.barcode, size) {
            (Barcode::Native, Some(size)) => {
                self.met.insert("a bar code of the printer's own");
                self.most += 2 * data.len();
                self.align(Align::Center)?;
                self.expect(Token::Barcode {
                    size: size as u8,
                    height,
                    text: below,
                    data: format!("{{B{}", data.replace('{', "{{")).into_bytes(),
                })?;
                self.show(PreviewKind::Barcode, data, size, Some(height));
                if below {
                    self.shown.push(CENTRED.line(data));
                }
                self.align(Align::Left)
            }
            (Barcode::Raster, Some(size)) => {
                self.met.insert("a bar code drawn");
                let way = match self.sheet.qr {
                    Qr::BitImage => Qr::BitImage,
                    _ => Qr::Raster,
                };
                let (picture, unit) = self.picture(way)?;
                let left = (paper - across(size)) / 2;
                let bar = |module: usize| {
                    let row = picture.first();
                    let dot = row.and_then(|r| r.get(left + (module + BARCODE_QUIET) * size));
                    dot == Some(&true)
                };
                let bars: Vec<bool> = (0..modules).map(bar).collect();
                let read = barcode_data(&bars)?;
                ok(read == data, || format!("reads {read:?}, not {data:?}"))?;
                let dark = |x: usize, _| {
                    let module = (x / size).checked_sub(BARCODE_QUIET);
                    module.is_some_and(|m| bars.get(m) == Some(&true))
                };
                let sizes = (across(size), usize::from(height));
                is_centred(&picture, sizes, paper, unit, dark)?;
                self.show(PreviewKind::Barcode, data, size, Some(height));
                if below {
                    self.most += 8 * data.len();
                    let want = pieces(data, self.sheet.width);
                    let (lines, _) = self.lines(CENTRED)?;
                    ok(lines == want, || format!("{lines:?} instead of {want:?}"))?;
                }
                Ok(())
            }
            (_, _) => {
                self.barcode_as_text = true;
                self.met.insert("a bar code printed as text");
                self.most += 8 * data.len();
                self.text(data, Look::default())
            }
        }
    }

    fn feed(&mut self, lines: u8) -> Verdict {
        let blank = (0..lines).map(|_| Look::default().line(""));
        self.shown.extend(blank);
        self.expect(Token::Feed(lines))
    }

    fn skip(&mut self, index: usize, kind: &str) {
        let kind = kind.into();
        self.skipped.push(SkippedItem { index, kind });
    }

    /// The cut the printer has, or that it was skipped.
    fn cut(&mut self, index: usize) -> Verdict {
        match self.sheet.cut {
            Cut::None => {
                self.skip(index, "cut");
                Ok(())
            }
            Cut::Partial => self.expect(Token::Cut(0x42)),
            Cut::Full => self.expect(Token::Cut(0x41)),
        }
    }

    fn item(&mut self, index: usize, item: &Item) -> Verdict {
        self.most += 64 + 3 * self.sheet.width.max(self.sheet.condensed);
        match item {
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
                let text = self.on_paper(text);
                let look = Look {
                    align: *align,
                    bold: *bold,
                    size: size.unwrap_or_default(),
                    condensed: *condensed,
                    scale: None,
                    underline: *underline,
                    inverse: *inverse,
                };
                let (look, lowered) = look.scaled(*width, *height, self.sheet);
                if lowered {
                    self.scale_lowered = true;
                    self.met.insert("text enlarged less than asked");
                }
                self.text(&text, look)
            }
            Item::Table {
                columns,
                rows,
                condensed,
            } => self.table(columns, rows, *condensed),
            Item::Image {
                data,
                align,
                width_dots,
            } => self.image(index, data, *align, *width_dots),
            Item::Logo { number } => self.logo(index, number.unwrap_or(1)),
            Item::Pair {
                left,
                right,
                bold,
                condensed,
            } => {
                let (left, right) = (self.on_paper(left), self.on_paper(right));
                let (lines, width) = self.lines(Look {
                    bold: *bold,
                    condensed: *condensed,
                    ..Look::default()
                })?;
                pair_is(&lines, &left, &right, width)
            }
            Item::Rule { ch } => {
                let one = self.on_paper(ch);
                let (lines, width) = self.lines(Look::default())?;
                let whole: String = one.chars().cycle().take(width).collect();
                ok(lines == [whole], || format!("{lines:?} of {one:?}"))
            }
            Item::Qr { data, size } => self.qr(data, *size),
            Item::Barcode { data, height, text } => {
                let below = *text != Some(BarcodeText::None);
                self.barcode(data, height.unwrap_or(80), below)
            }
            Item::Feed { lines } => self.feed(*lines),
            Item::Cut {} => self.cut(index),
            Item::Drawer {} if self.sheet.drawer => self.expect(Token::Drawer),
            Item::Drawer {} => {
                self.skip(index, "drawer");
                Ok(())
            }
        }
    }

    /// The whole job.
    fn job(&mut self, items: &[Item], beep: bool) -> Verdict {
        self.expect(Token::Init)?;
        if let Some(dots) = self.sheet.print_area {
            self.expect(Token::PrintArea(dots))?;
            self.met.insert("a print area");
        }
        if let Some((command, n)) = self.sheet.density {
            self.expect(Token::Density(command, n))?;
            self.met.insert("a density");
        }
        self.expect(Token::CodePage(self.sheet.number))?;
        if self.sheet.feed_before > 0 {
            self.feed(self.sheet.feed_before)?;
        }
        // The beep comes when the last item that is seen on paper is there.
        let not_seen = |i: &Item| match i {
            Item::Feed { .. } | Item::Cut {} | Item::Drawer {} => true,
            Item::Image { .. } => !self.sheet.images,
            Item::Logo { .. } => self.sheet.logo == StoredLogo::None,
            _ => false,
        };
        let seen = items.len() - items.iter().rev().take_while(|i| not_seen(i)).count();
        for (index, item) in items.iter().enumerate() {
            if index == seen {
                self.beep(beep)?;
            }
            let here = |e: String| format!("item {index}: {e}");
            self.item(index, item).map_err(here)?;
        }
        if seen == items.len() {
            self.beep(beep)?;
        }
        if self.sheet.feed_after > 0 {
            self.feed(self.sheet.feed_after)?;
        }
        if self.sheet.cut_after {
            self.cut(items.len())?;
        }
        ok(self.tokens.is_empty(), || {
            format!("more than the job: {:?}", self.tokens)
        })
    }

    fn beep(&mut self, asked: bool) -> Verdict {
        if asked && self.sheet.beep != Beep::None {
            self.met.insert("a beep");
            self.expect(Token::Beep(self.sheet.beep))
        } else {
            Ok(())
        }
    }
}

/// R1 to R7 for a job that was printed; which of [`MET`] was in it.
fn paper_is(
    items: &[Item],
    beep: bool,
    sheet: &Sheet,
    done: &Done,
    bytes: &[u8],
) -> Result<BTreeSet<&'static str>, String> {
    let mut paper = Reader {
        sheet,
        tokens: read(bytes, sheet.page)?.into(),
        most: 64,
        skipped: Vec::new(),
        replaced: Replaced::default(),
        qr_size_used: None,
        qr_as_text: false,
        barcode_as_text: false,
        scale_lowered: false,
        image_skipped: false,
        logo_skipped: false,
        shown: Vec::new(),
        met: BTreeSet::new(),
    };
    paper.job(items, beep)?;
    let most = paper.most;
    ok(bytes.len() <= most, || {
        format!("{} bytes, {most} at most", bytes.len())
    })?;
    let want = Preview {
        schema_version: 2,
        chars_per_line: sheet.width as u16,
        lines: paper.shown,
        skipped: paper.skipped,
        substituted: paper.replaced.told(),
        qr_size_used: paper.qr_size_used,
        qr_as_text: paper.qr_as_text,
        barcode_as_text: paper.barcode_as_text,
        beep_unsupported: beep && sheet.beep == Beep::None,
        text_scale_lowered: paper.scale_lowered,
        image_skipped: paper.image_skipped,
        logo_skipped: paper.logo_skipped,
    };
    let answer = &done.answer;
    let told = Preview {
        skipped: answer.skipped.clone(),
        substituted: answer.substituted.clone(),
        qr_size_used: answer.qr_size_used,
        qr_as_text: answer.qr_as_text,
        barcode_as_text: answer.barcode_as_text,
        beep_unsupported: answer.beep_unsupported,
        text_scale_lowered: answer.text_scale_lowered,
        image_skipped: answer.image_skipped,
        logo_skipped: answer.logo_skipped,
        ..want.clone()
    };
    ok(told == want, || {
        format!("the answer is {answer:?}, on paper there is {want:?}")
    })?;
    let shown = done.preview.as_ref();
    ok(shown.is_ok_and(|p| *p == want), || {
        format!("the preview is {shown:?}, on paper there is {want:?}")
    })?;
    Ok(paper.met)
}

#[test]
fn the_paper_holds_the_job_and_nothing_else() {
    let cases = (items_2(), any::<bool>(), profile_2());
    let tallies = MET.map(|(what, once_in)| Tally::of(what, once_in));
    let unseen = Tally::of("a text or a cell of control characters only", 64);
    let all: Vec<&Tally> = tallies.iter().chain([&unseen]).collect();
    check_met(seeds!("receipt"), cases, &all, |(items, beep, profile)| {
        unseen.when(has_unseen(items));
        let done = virtually(print(items, *beep, profile))?;
        let answer = &done.answer;
        let sheet = Sheet::from(profile);
        // Replacing leaves only the control characters to refuse.
        let prints = |c: char| {
            let replaced = sheet.substitutes && !c.is_control();
            has(sheet.page, c) || replaced
        };
        match (refusal(items, &sheet, sheet.has_qr, prints), &done.bytes) {
            (Some(want), None) => {
                let character = answer.character.as_ref().and_then(|c| c.chars().next());
                let code_told = answer.reason_code.as_deref().unwrap_or("");
                let refused = answer.outcome == Outcome::Refused && done.code == 400;
                let same = want.is(answer.item_index, code_told, character);
                ok(refused && same, || {
                    format!("{answer:?} instead of {want:?}")
                })?;
                let shown = done.preview.as_ref().err();
                let shown = shown.map(|e| (e.reason_code.as_str(), e.reason_text.as_str()));
                let told = (code_told, answer.reason_text.as_deref().unwrap_or(""));
                ok(shown == Some(told), || {
                    format!("the preview is refused by {shown:?}, the job by {told:?}")
                })
            }
            (Some(want), Some(_)) => Err(format!("printed in spite of {want:?}")),
            (None, None) => Err(format!("not printed: {answer:?}")),
            (None, Some(bytes)) => {
                let said = answer.outcome == Outcome::Printed && done.code == 200;
                ok(said, || format!("printed, and yet {answer:?}"))?;
                let met = paper_is(items, *beep, &sheet, &done, bytes)?;
                for (tally, (what, _)) in tallies.iter().zip(MET) {
                    tally.when(met.contains(what));
                }
                Ok(())
            }
        }
    });
}

/// Runs of digits of every length at every place, each drawn: the bars are read back, and are as many
/// as [`barcode_modules`] says at the least.
#[test]
fn a_drawn_bar_code_has_as_few_symbols_as_it_can_have() {
    let digits = || prop_oneof![1 => "[0-9]{2,3}", 1 => "[0-9]{1,9}"];
    let more = ("[A-Z{-]{1,3}", digits()).prop_map(|(letters, digits)| letters + &digits);
    let data = (digits(), proptest::collection::vec(more, 0..4))
        .prop_map(|(first, more)| first + &more.concat());
    let profile = Profile {
        barcode: Some(Barcode::Raster),
        dots_per_line: Some(1200),
        ..Profile::of(Base::Mm80)
    };
    let sheet = Sheet::from(&profile);
    let short = Tally::of("two or three digits between letters", 16);
    check_met(seeds!("narrowest"), data, &[&short], |data| {
        let digits = |b: &u8| b.is_ascii_digit();
        let runs: Vec<&[u8]> = data
            .as_bytes()
            .chunk_by(|a, b| digits(a) == digits(b))
            .collect();
        let inner = runs.get(1..runs.len() - 1).unwrap_or_default();
        short.when(
            inner
                .iter()
                .any(|r| digits(&r[0]) && [2, 3].contains(&r.len())),
        );
        let items = [Item::Barcode {
            data: data.clone(),
            height: None,
            text: Some(BarcodeText::None),
        }];
        let done = virtually(print(&items, false, &profile))?;
        let bytes = done.bytes.as_ref();
        let bytes = bytes.ok_or_else(|| format!("not printed: {:?}", done.answer))?;
        let met = paper_is(&items, false, &sheet, &done, bytes)?;
        ok(met.contains("a bar code drawn"), || format!("{met:?}"))
    });
}

/// Letters and the bytes they are on a page, the first one's; the next ones follow it. Written down
/// from the pages' own tables (IBM 866, RST 2018-91, Windows-1251), not taken from the service.
type Row = (&'static str, u8);

const ASCII: &[Row] = &[
    ("0123456789", 0x30),
    ("ABCDEFGHIJKLMNOPQRSTUVWXYZ", 0x41),
    ("abcdefghijklmnopqrstuvwxyz", 0x61),
    (" !\"#$%&'()*+,-./", 0x20),
];

/// The two DOS pages have these at the same places.
const DOS: &[Row] = &[
    ("АБВГДЕЖЗИЙКЛМНОПРСТУФХЦЧШЩЪЫЬЭЮЯ", 0x80),
    ("абвгдежзийклмноп", 0xA0),
    ("рстуфхцчшщъыьэюя", 0xE0),
    ("Ёё", 0xF0),
    ("№¤", 0xFC),
    ("\u{A0}", 0xFF),
];

const CP866: &[Row] = &[("ЄєЇї", 0xF2), ("°", 0xF8)];

const CP1125: &[Row] = &[("ҐґЄєІіЇї", 0xF2)];

const CP1251: &[Row] = &[
    ("АБВГДЕЖЗИЙКЛМНОПРСТУФХЦЧШЩЪЫЬЭЮЯ", 0xC0),
    ("абвгдежзийклмнопрстуфхцчшщъыьэюя", 0xE0),
    ("Ё", 0xA8),
    ("ё", 0xB8),
    ("Є", 0xAA),
    ("є", 0xBA),
    ("Ї", 0xAF),
    ("ї", 0xBF),
    ("Іі", 0xB2),
    ("Ґ", 0xA5),
    ("ґ", 0xB4),
    ("€", 0x88),
    ("¤", 0xA4),
    ("№", 0xB9),
    ("«", 0xAB),
    ("»", 0xBB),
    ("„…", 0x84),
    ("‘’“”", 0x91),
    ("–—", 0x96),
    ("\u{A0}", 0xA0),
    ("°", 0xB0),
];

/// A text as it comes, in the small font or not.
fn plain(text: &str, small: bool) -> Item {
    let mut item = Item::text(text);
    if let Item::Text { condensed, .. } = &mut item {
        *condensed = small;
    }
    item
}

/// Every one of them is sent as its byte, and one the page lacks is refused.
#[test]
fn the_letters_of_a_receipt_have_the_bytes_of_the_page() {
    let pages: [(&str, &[&[Row]], &str); 3] = [
        ("cp866", &[ASCII, DOS, CP866], "ІіҐґ«»„“”‘’–—…€₴"),
        ("cp1125", &[ASCII, DOS, CP1125], "«»„“”‘’–—…€₴°"),
        ("cp1251", &[ASCII, CP1251], "₴"),
    ];
    for (page, rows, lacking) in pages {
        let profile = Profile {
            code_page: Some(page.into()),
            unencodable: Some(Unencodable::Refuse),
            ..Profile::of(Base::Mm80)
        };
        let printed = |text: &str| {
            let done = virtually(print(&[plain(text, false)], false, &profile));
            done.unwrap()
        };
        for (letters, first) in rows.iter().copied().flatten() {
            let done = printed(letters);
            assert_eq!(done.code, 200, "{page} {letters}: {:?}", done.answer);
            let mut want: Vec<u8> = (*first..=0xFF).take(len(letters)).collect();
            want.push(0x0A);
            let bytes = done.bytes.unwrap();
            let there = bytes.windows(want.len()).any(|w| w == want);
            assert!(there, "{page} {letters}: {bytes:02X?}");
        }
        for c in lacking.chars() {
            let done = printed(&c.to_string());
            assert_eq!(done.code, 400, "{page} {c}: {:?}", done.answer);
            assert_eq!(done.answer.character, Some(c.to_string()), "{page}");
        }
    }
}

/// Every one of them in every job, whatever the profile: one that got through would be a command.
/// (Of jobs made of items: a raw job is commands, and nobody looks at its bytes.)
#[test]
fn no_control_character_reaches_a_printer() {
    // Alone too: then nothing else in the item is seen.
    let beside = || prop_oneof![1 => Just(String::new()), 2 => "[a-z ]{0,20}"];
    let texts = (beside(), beside(), any::<bool>());
    let cases = (texts, 0..8usize, profile_2());
    let alone = Tally::of("a row of cells with one control character, over a sum", 64);
    check_met(seeds!("control"), cases, &[&alone], |case| {
        let ((a, b, small), place, profile) = case;
        alone.when(*place == 7);
        let caps = Capabilities::for_driver(profile.base, profile.chars_per_line)?;
        let controls = (0..0xA0u8).map(char::from).filter(|c| c.is_control());
        // A line feed ends a line of a text, and of a table's cell that may be broken.
        for c in controls.filter(|c| *c != '\n' || ![0, 5, 7].contains(place)) {
            let text = format!("{a}{c}{b}");
            let pair = |left: &str, right: &str| Item::Pair {
                left: left.into(),
                right: right.into(),
                bold: false,
                condensed: *small,
            };
            let item = match place {
                0 => plain(&text, *small),
                1 => pair(&text, b),
                2 => pair(b, &text),
                3 => Item::Rule { ch: c.to_string() },
                4 => Item::Barcode {
                    data: text,
                    height: None,
                    text: None,
                },
                _ => {
                    let cell = |text: &str, nowrap| Cell {
                        text: text.into(),
                        bold: *small,
                        nowrap,
                    };
                    let column = Column {
                        share: Some(1),
                        ..Column::default()
                    };
                    let c = c.to_string();
                    let row = match place {
                        // Wider than the line's third, it goes under the row.
                        7 => vec![
                            cell(&c, false),
                            cell(&c, false),
                            cell(&"9".repeat(44), true),
                        ],
                        _ => vec![cell(b, false), cell(&text, *place == 6)],
                    };
                    Item::Table {
                        columns: vec![column; row.len()],
                        rows: vec![row],
                        condensed: *small,
                    }
                }
            };
            let items = [item];
            let done = virtually(print(&items, false, profile))?;
            let (code, answer) = (done.code, &done.answer);
            let named = if *place == 4 {
                answer.reason_code.as_deref() == Some(reason::BAD_REQUEST)
            } else {
                let drawn = drawing_layout_framed(&items, &caps, &Frame::default());
                ok(drawn.is_err_and(|r| r.character == Some(c)), || {
                    format!("{c:?} is drawn")
                })?;
                answer.character == Some(c.to_string())
            };
            ok(code == 400 && named && done.bytes.is_none(), || {
                format!("{c:?}: {code} {answer:?}, the printer got {:?}", done.bytes)
            })?;
        }
        Ok(())
    });
}

// ── R8: the page of a Windows driver ─────────────────────────────────────────

fn page() -> impl Strategy<Value = PageInfo> {
    let dpi = || prop_oneof![Just(180u32), Just(203), Just(300), Just(600), 72..1200u32];
    let height = prop_oneof![Just(0u32), 40..600u32, 600..20_000u32];
    (
        100..6000u32,
        height,
        dpi(),
        dpi(),
        any::<bool>(),
        any::<bool>(),
    )
        .prop_map(
            |(printable_w, printable_h, dpi_x, dpi_y, square, custom_length)| PageInfo {
                printable_w,
                printable_h,
                dpi_x,
                dpi_y: if square { dpi_x } else { dpi_y },
                custom_length,
            },
        )
}

/// Every mark is within the grid and the page, below or beside what came before it, and the texts
/// are the layout's lines in their order.
fn drawn_is(p: &Plan, page: &PageInfo, lines: &[String]) -> Verdict {
    let m = p.metrics;
    ok(m.grid_x + m.grid_w <= page.printable_w, || {
        format!("the grid is wider than the page: {m:?}")
    })?;
    let mut texts = Vec::new();
    let mut breaks = 0;
    let mut top = 0;
    for cmd in &p.cmds {
        let (x, y, w, h) = match cmd {
            Cmd::PageBreak => {
                breaks += 1;
                top = 0;
                continue;
            }
            Cmd::Rect { x, y, w, h } => (*x, *y, *w, *h),
            Cmd::Text {
                x,
                y,
                cell_w,
                cell_h,
                text,
                ..
            } => {
                texts.push(text.clone());
                (*x, *y, len(text) as u32 * cell_w, *cell_h)
            }
        };
        let inside = x >= m.grid_x && x + w <= m.grid_x + m.grid_w;
        let on_page = page.custom_length || y + h <= page.printable_h;
        ok(inside && on_page && y >= top && w > 0 && h > 0, || {
            format!("{cmd:?} is not on the page of {page:?} with the grid {m:?}")
        })?;
        top = y;
    }
    ok(texts == lines, || {
        format!("drawn {texts:?} instead of {lines:?}")
    })?;
    ok(p.pages == breaks + 1, || {
        format!("{} pages, {breaks} breaks", p.pages)
    })?;
    ok(breaks == 0 || !page.custom_length, || {
        "a break on a page as long as the job".to_string()
    })
}

/// A drawn job: its items as they are printed, and the widths of its lines.
struct Drawing<'a> {
    items: &'a [Item],
    layout: &'a Layout,
    sheet: &'a Sheet,
}

impl Drawing<'_> {
    /// The texts the plan must have: the job's lines in their order. `narrow`: whether the bar code
    /// of a data does not fit the page.
    fn lines(&self, narrow: impl Fn(&str) -> bool) -> Result<Vec<String>, String> {
        let mut lines = Vec::new();
        for (index, item) in self.items.iter().enumerate() {
            let here = |e: String| format!("item {index}: {e}");
            let laid_out = self.layout.blocks.iter().find_map(|b| match b {
                Block::Lines {
                    index: i, lines, ..
                } if *i == index => Some(lines.clone()),
                _ => None,
            });
            let own = laid_out.clone().unwrap_or_default();
            let width = self.sheet.width;
            match item {
                Item::Text {
                    text,
                    size,
                    condensed,
                    width,
                    height,
                    ..
                } => {
                    let look = Look {
                        size: size.unwrap_or_default(),
                        condensed: *condensed,
                        ..Look::default()
                    };
                    let (look, _) = look.scaled(*width, *height, self.sheet);
                    let width = look.width(self.sheet);
                    ok(own.iter().all(|l| len(l) <= width), || {
                        here(format!("wider than {width}: {own:?}"))
                    })?;
                    text_is(&own, text, width).map_err(here)?;
                }
                Item::Pair {
                    left,
                    right,
                    condensed,
                    ..
                } => {
                    let look = Look {
                        condensed: *condensed,
                        ..Look::default()
                    };
                    pair_is(&own, left, right, look.width(self.sheet)).map_err(here)?;
                }
                Item::Table {
                    columns,
                    rows,
                    condensed,
                } => {
                    let look = Look {
                        condensed: *condensed,
                        ..Look::default()
                    };
                    let on_paper = tables::on_paper(columns, rows, look.width(self.sheet));
                    // The letters of one weight that stand together are one text.
                    for line in &on_paper {
                        let together = line.chunk_by(|a, b| a.1 == b.1);
                        lines.extend(together.map(text_of));
                    }
                }
                // These two are drawn as lines.
                Item::Rule { ch } if !["-", "="].contains(&ch.as_str()) => {
                    lines.push(ch.repeat(width));
                }
                Item::Barcode { data, text, .. } => {
                    // Too wide for the paper itself: a text from the first.
                    let base = self.sheet.dots_of_the_base;
                    let wide = barcode_modules(data) + 2 * BARCODE_QUIET > base;
                    ok(wide == laid_out.is_some(), || {
                        here(format!("too wide: {wide}, laid out as {laid_out:?}"))
                    })?;
                    if wide {
                        text_is(&own, data, width).map_err(here)?;
                    } else if *text != Some(BarcodeText::None) || narrow(data) {
                        lines.extend(pieces(data, width));
                    }
                }
                _ => {}
            }
            lines.extend(own);
        }
        // A line of spaces is nothing to draw.
        lines.retain(|l| l.chars().any(|c| c != ' '));
        Ok(lines)
    }

    /// The job on `page`; one it does not fit is refused for a reason there is.
    fn planned(&self, page: &PageInfo, grid: &Grid) -> Verdict {
        match plan(self.layout, page, grid) {
            Ok(p) => {
                let dot = (page.dpi_x / 203).max(1) as usize;
                let room = p.metrics.grid_w as usize;
                let narrow = |data: &str| (barcode_modules(data) + 2 * BARCODE_QUIET) * dot > room;
                drawn_is(&p, page, &self.lines(narrow)?)
            }
            Err(PlanError::Page(e)) => {
                let margins =
                    [grid.margin_left, grid.margin_right].map(|m| mm10_to_px(m, page.dpi_x));
                let least = u32::from(grid.chars_per_line) * MIN_CELL + margins[0] + margins[1];
                let narrow = page.printable_w < least || page.dpi_y * 2 < page.dpi_x;
                // On a page of its own length a line may be higher than the page.
                ok(narrow || !page.custom_length, || {
                    format!("the page is wide enough, and yet: {e}")
                })
            }
            Err(PlanError::Item(r)) => {
                let index = r.item_index.unwrap_or(usize::MAX);
                let cell = metrics(page, grid)?.grid_w / self.sheet.condensed as u32;
                let too_small = cell < MIN_CELL;
                let known = match self.items.get(index) {
                    Some(Item::Qr { .. }) => true,
                    Some(
                        Item::Text { condensed, .. }
                        | Item::Pair { condensed, .. }
                        | Item::Table { condensed, .. },
                    ) => *condensed && too_small,
                    _ => false,
                };
                ok(known, || {
                    format!("neither a QR code nor letters too small: {r:?}")
                })
            }
        }
    }
}

#[test]
fn the_drivers_page_holds_every_line_of_the_job() {
    let margin = || prop_oneof![2 => Just(0u16), 1 => 0..=100u16];
    let jobs = (items_2(), profile_2(), page(), margin(), margin());
    let with_replaced = Tally::of("a character replaced in a drawn job", 64);
    check_met(seeds!("drawing"), jobs, &[&with_replaced], |case| {
        let (items, profile, page, left, right) = case;
        let sheet = Sheet::from(profile);
        let mut caps = Capabilities::for_driver(profile.base, profile.chars_per_line)?;
        caps.chars_per_line_condensed = sheet.condensed as u16;
        caps.max_text_scale = sheet.max_scale;
        caps.image = profile.image.unwrap_or(Images::Picture);
        let frame = Frame {
            feed_before: sheet.feed_before,
            feed_after: sheet.feed_after,
            cut_after: false,
            beep: false,
            code_pages_before: None,
        };
        // A driver draws the letters of any code page, but no character beyond U+FFFF.
        let drawn = |c: char| !c.is_control() && u32::from(c) <= 0xFFFF;
        let prints = |c: char| drawn(c) || (sheet.substitutes && !c.is_control());
        let want = refusal(items, &sheet, true, prints);
        let unencodable = profile.unencodable.unwrap_or_default();
        let laid_out = fit::ready(items, &caps, &frame, unencodable, true);
        match (laid_out, want) {
            (Ok(ready), None) => {
                let mut replaced = Replaced::default();
                let items = &replaced.items(items, &drawn);
                let told = ready.notes.substituted;
                ok(told.count == replaced.count, || {
                    format!("{} replaced, told {told:?}", replaced.count)
                })?;
                with_replaced.when(replaced.count > 0);
                let grid = Grid {
                    chars_per_line: caps.chars_per_line,
                    margin_left: *left,
                    margin_right: *right,
                };
                let long = PageInfo {
                    custom_length: true,
                    ..*page
                };
                let drawing = Drawing {
                    items,
                    layout: &ready.layout,
                    sheet: &sheet,
                };
                drawing.planned(&long, &grid)?;
                drawing.planned(page, &grid)
            }
            (Err(r), Some(want)) => {
                let same = want.is(r.item_index, r.code, r.character);
                ok(same, || format!("refused {r:?} instead of {want:?}"))
            }
            (got, want) => Err(format!("{got:?} instead of {want:?}")),
        }
    });
}
