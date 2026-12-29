//! A text drawn by the service itself, for a printer that has no font with the letters of the text: its
//! lines, and their dots. Pure but for [`Fonts`], which reads the files of the settings' `fonts_dir`.
//!
//! Two texts are drawn: a label's `text` with `"render": "service"` ([`lay_out`]), and a line of a receipt
//! ([`Mono`]). The second is laid out already, in characters: each is put in its place of the grid.
//!
//! A dot is black when the letter covers half of it or more; there is no grey. The letters are not fitted
//! to the dots (no hinting), and each stands at a whole dot, so a letter has the same dots wherever it is
//! in a line. One letter is one glyph: no ligatures, no kerning, no text from right to left. The same
//! text gives the same dots on every platform: the rasterizer counts in whole numbers.

use std::collections::HashMap;
use std::fmt;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use print_contract::v2::label::MAX_FONT_BYTES;
use print_contract::Align;
use skrifa::font::Source;
use skrifa::{DrawMemory, Font, GlyphId, PathSink, ScalerFont};
use zeno::{Command, Mask, Point};

use crate::config::valid_name;
use crate::label_font::{begins_as_truetype, is_truetype};
use crate::picture::Picture;

/// The fonts that are built in, by the names a request has them by.
pub const SANS: &str = "sans";
pub const SANS_BOLD: &str = "sans-bold";
pub const MONO: &str = "mono";
pub const MONO_BOLD: &str = "mono-bold";

static REGULAR: LazyLock<Face> =
    LazyLock::new(|| Face::built_in(include_bytes!("../fonts/DejaVuSans.ttf")));
static BOLD: LazyLock<Face> =
    LazyLock::new(|| Face::built_in(include_bytes!("../fonts/DejaVuSans-Bold.ttf")));
static MONO_REGULAR: LazyLock<Face> =
    LazyLock::new(|| Face::built_in(include_bytes!("../fonts/DejaVuSansMono.ttf")));
static MONO_OF_BOLD: LazyLock<Face> =
    LazyLock::new(|| Face::built_in(include_bytes!("../fonts/DejaVuSansMono-Bold.ttf")));

static BUILT_IN: [(&str, &LazyLock<Face>); 4] = [
    (SANS, &REGULAR),
    (SANS_BOLD, &BOLD),
    (MONO, &MONO_REGULAR),
    (MONO_BOLD, &MONO_OF_BOLD),
];

/// The built-in [`SANS`].
pub fn sans() -> Face {
    REGULAR.clone()
}

/// The fonts a text can be drawn with: the built-in ones, and the files of a folder, each read when it is
/// first asked for and kept.
#[derive(Default)]
pub struct Fonts {
    dir: Option<PathBuf>,
    read: Mutex<HashMap<String, Face>>,
}

impl Fonts {
    pub fn of(dir: Option<PathBuf>) -> Fonts {
        Fonts {
            dir,
            read: Mutex::default(),
        }
    }

    /// The name of each of them. What is in a file is looked at only when it is asked for.
    pub fn names(&self) -> Vec<String> {
        let own = BUILT_IN.map(|(name, _)| name.to_string());
        let files = self.dir.as_deref().map(files);
        let files = files.and_then(Result::ok).unwrap_or_default();
        own.into_iter().chain(files).collect()
    }

    pub fn face(&self, name: &str) -> Result<Face, String> {
        if let Some((_, face)) = BUILT_IN.iter().find(|(own, _)| *own == name) {
            return Ok(LazyLock::force(face).clone());
        }
        if !is_file_name(name) {
            let own = BUILT_IN.map(|(name, _)| format!("{name:?}")).join(", ");
            return Err(format!(
                "font {name:?} is neither {own} nor the name of a file: letters, digits, \"-\", \
                 \"_\", \".\" and .ttf at the end"
            ));
        }
        let mut read = self.read.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(face) = read.get(name) {
            return Ok(face.clone());
        }
        let face = self.of_a_file(name);
        let face = face.map_err(|e| format!("font {name:?}: {e}"))?;
        read.insert(name.to_string(), face.clone());
        Ok(face)
    }

    /// The fonts of a receipt's lines, by the names its profile gives; the built-in one for each it does
    /// not.
    pub fn mono(&self, regular: Option<&str>, bold: Option<&str>) -> Result<Mono, String> {
        let of = |key: &str, name: &str| {
            let face = self.face(name).map_err(|e| format!("{key}: {e}"))?;
            match face.for_a_grid() {
                Ok(()) => Ok((Arc::from(name), face)),
                Err(e) => Err(format!("{key}: font {name:?} {e}")),
            }
        };
        let (regular, bold) = (regular.unwrap_or(MONO), bold.unwrap_or(MONO_BOLD));
        Ok(Mono {
            regular: of("text_font", regular)?,
            bold: of("text_font_bold", bold)?,
        })
    }

    fn of_a_file(&self, name: &str) -> Result<Face, String> {
        let Some(dir) = self.dir.as_deref() else {
            return Err("the service's settings name no folder of fonts (fonts_dir)".into());
        };
        // Only what the folder's list has is opened: to Windows some names are devices.
        let files = files(dir).map_err(|e| format!("the folder of fonts cannot be read: {e}"))?;
        if !files.iter().any(|file| file == name) {
            return Err("it is not in the folder of fonts (fonts_dir)".into());
        }
        let most = MAX_FONT_BYTES;
        let mut file = Vec::new();
        std::fs::File::open(dir.join(name))
            .and_then(|f| f.take(most as u64 + 1).read_to_end(&mut file))
            .map_err(|e| format!("its file cannot be read: {e}"))?;
        if file.len() > most {
            return Err(format!("its file has more than {most} bytes"));
        }
        begins_as_truetype(&file).map_err(|e| format!("its file is {e}"))?;
        Face::of(file).ok_or_else(|| "its file cannot be read as a font".into())
    }
}

/// The fonts of a folder, by the names of their files.
fn files(dir: &Path) -> std::io::Result<Vec<String>> {
    let mut names = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let name = entry?.file_name().into_string();
        names.extend(name.ok().filter(|name| is_file_name(name)));
    }
    names.sort();
    Ok(names)
}

fn is_file_name(name: &str) -> bool {
    valid_name(name) && is_truetype(name)
}

/// A font.
#[derive(Clone)]
pub struct Face {
    font: Font,
}

impl Face {
    fn built_in(file: &'static [u8]) -> Face {
        Face::of(file).expect("a built-in font is one")
    }

    /// `None`: there is nothing in it to draw a line with.
    fn of(file: impl Into<Source>) -> Option<Face> {
        let font = Font::new(file, 0)?;
        let right = font.metrics().h_line().is_some() && !font.outline_glyphs().is_empty();
        right.then_some(Face { font })
    }

    /// Whether it has a glyph for `c`.
    pub fn has(&self, c: char) -> bool {
        !c.is_control() && self.font.charmap().map_unicode(c).is_some()
    }

    /// How far a line goes up from where its letters stand, how far down, and the gap to the next one, of
    /// letters `em` dots high.
    fn line(&self, em: u32) -> [u32; 3] {
        let line = self.font.metrics().scaled_f32(em as f32).h_line();
        let line = line.unwrap_or_default();
        let up = line.ascender.ceil().max(1.0);
        // A number below 0 becomes 0.
        [up, (-line.descender).ceil(), line.line_gap.round()].map(|n| n as u32)
    }

    /// Whether the letters of a grid can be drawn with it: they are of one width.
    fn for_a_grid(&self) -> Result<(), &'static str> {
        let wide = |c| {
            let letters = Letters::of(self, 1000.0);
            letters.letter(letters.glyph(c)).advance
        };
        if !(' '..='~').all(|c| self.has(c)) {
            Err("has not every letter of ASCII, and a receipt needs them")
        } else if wide('i') != wide('W') || wide('i') <= 0.0 {
            Err("is not monospaced: its letters are of different widths")
        } else {
            Ok(())
        }
    }

    /// How many lines go into `down` dots.
    pub fn lines_in(&self, em: u32, down: u32) -> u32 {
        let [up, below, gap] = self.line(em);
        (down.saturating_add(gap)) / sum([up, below, gap])
    }
}

fn sum(dots: [u32; 3]) -> u32 {
    dots.into_iter().fold(0, u32::saturating_add)
}

/// The box a text is wrapped to.
#[derive(Debug, Clone, Copy)]
pub struct Area {
    pub width: u32,
    /// The most lines.
    pub lines: u32,
    pub align: Align,
}

/// A text laid out.
pub struct Drawing<'t> {
    letters: Letters,
    lines: Vec<(&'t str, Run)>,
    align: Align,
    /// From the top of a line to where its letters stand, and to the next line.
    up: u32,
    step: u32,
    /// Of the picture, in dots.
    pub width: u32,
    pub height: u32,
    /// There was more of it than the lines hold.
    pub cut: bool,
}

/// `text` in letters `em` dots high; each `\n` in it begins a line. Without an `area` it is not wrapped,
/// and as wide as its longest line.
pub fn lay_out<'t>(
    face: &Face,
    text: &'t str,
    em: u32,
    area: Option<Area>,
) -> Result<Drawing<'t>, String> {
    let letters = Letters::of(face, em as f32);
    let most = area.map_or(usize::MAX, |area| area.lines as usize);
    let mut lines = Vec::new();
    let mut rest = Some(text);
    while let Some(text) = rest.filter(|_| lines.len() < most) {
        let (line, run, after) = letters.first_line(text, area.map(|area| area.width))?;
        lines.push((line, run));
        rest = after;
    }
    let widest = lines.iter().map(|(_, run)| run.width()).max();
    let [up, below, gap] = face.line(em);
    let step = sum([up, below, gap]);
    let count = u32::try_from(lines.len()).unwrap_or(u32::MAX);
    Ok(Drawing {
        letters,
        lines,
        align: area.map_or(Align::Left, |area| area.align),
        up,
        step,
        // A picture without a dot cannot be sent.
        width: area.map_or(widest.unwrap_or(0), |area| area.width).max(1),
        height: step.saturating_mul(count).saturating_sub(gap),
        cut: rest.is_some_and(|rest| !rest.trim().is_empty()),
    })
}

impl Drawing<'_> {
    pub fn picture(&self) -> Picture {
        let (width, height) = (self.width as usize, self.height as usize);
        let mut rows = vec![vec![false; width]; height];
        let mut dots = HashMap::new();
        for (n, (text, run)) in self.lines.iter().enumerate() {
            let free = self.width.saturating_sub(run.width());
            let begin = match self.align {
                Align::Left => 0,
                Align::Center => free / 2,
                Align::Right => free,
            };
            let (from, base) = (i64::from(begin) - run.left, n as u32 * self.step + self.up);
            let mut end = 0.0;
            for c in text.chars() {
                let glyph = self.letters.glyph(c);
                let x = from + whole(end);
                let of = dots.entry(glyph);
                let of = of.or_insert_with(|| self.letters.dots(glyph, (1.0, 1.0)));
                for (across, down) in of.iter() {
                    let at = |from: i64, by: &i32| usize::try_from(from + i64::from(*by)).ok();
                    let row = at(base.into(), down).and_then(|y| rows.get_mut(y));
                    if let Some(dot) = at(x, across).and_then(|x| row?.get_mut(x)) {
                        *dot = true;
                    }
                }
                end += self.letters.letter(glyph).advance;
            }
        }
        Picture::of_rows(rows)
    }
}

/// Which lines of a receipt the service draws.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Which {
    #[default]
    None,
    /// Those with a letter that the printer's code page lacks.
    Lacking,
    All,
}

/// The dots of a receipt's line from top to bottom, at its usual height: those of the font A of a receipt
/// printer, and of one line of an `ESC *`.
pub const LINE: u32 = 24;

/// The two fonts the lines of a receipt are drawn with, each with the name it was asked for by: every
/// letter of them is of one width.
#[derive(Clone)]
pub struct Mono {
    regular: (Arc<str>, Face),
    bold: (Arc<str>, Face),
}

/// The built-in ones.
impl Default for Mono {
    fn default() -> Mono {
        Mono {
            regular: (MONO.into(), MONO_REGULAR.clone()),
            bold: (MONO_BOLD.into(), MONO_OF_BOLD.clone()),
        }
    }
}

impl Mono {
    fn names(&self) -> [&str; 2] {
        [&self.regular.0, &self.bold.0]
    }
}

/// One name is one font for as long as the service runs ([`Fonts::face`]).
impl PartialEq for Mono {
    fn eq(&self, other: &Mono) -> bool {
        self.names() == other.names()
    }
}

impl Eq for Mono {}

impl fmt::Debug for Mono {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Mono{:?}", self.names())
    }
}

/// A line of a receipt, laid out in characters, and how its printer would print it.
#[derive(Debug, Clone)]
pub struct GridLine<'t> {
    /// Its letters, and whether they are bold.
    pub spans: Vec<(&'t str, bool)>,
    pub align: Align,
    /// How many letters of the usual width there are to the paper's.
    pub chars: u16,
    /// How many times as wide and as high.
    pub times: (u8, u8),
    pub underline: bool,
    pub inverse: bool,
}

impl GridLine<'_> {
    /// The dots from one letter to the next on a paper of so many: whole ones, as the printer's own
    /// font has them.
    pub fn cell(&self, dots_per_line: u16) -> usize {
        let one = (dots_per_line / self.chars.max(1)).max(1);
        usize::from(one) * usize::from(self.times.0)
    }
}

impl Mono {
    /// Whether both have a glyph for `c`.
    pub fn has(&self, c: char) -> bool {
        self.regular.1.has(c) && self.bold.1.has(c)
    }

    /// `line` as wide as the paper and [`LINE`] dots high, times its height. A letter the fonts have no
    /// glyph for is drawn with the built-in ones.
    pub fn line(&self, line: &GridLine<'_>, dots_per_line: u16) -> Picture {
        let paper = usize::from(dots_per_line);
        let (wide, high) = (line.times.0.max(1), line.times.1.max(1));
        let cell = line.cell(dots_per_line);
        let letters = line.spans.iter().map(|(text, _)| text.chars().count());
        let count: usize = letters.sum();
        let ends = (count * cell).min(paper);
        let begin = match line.align {
            Align::Left => 0,
            Align::Center => (paper - ends) / 2,
            Align::Right => paper - ends,
        };
        let height = LINE as usize * usize::from(high);
        let mut rows = vec![vec![false; paper]; height];
        let whole = begin..begin + ends;
        if line.inverse {
            rows.iter_mut()
                .for_each(|row| row[whole.clone()].fill(true));
        } else if line.underline {
            let last = rows.iter_mut().skip(height - usize::from(high));
            last.for_each(|row| row[whole.clone()].fill(true));
        }
        let usual = Mono::default();
        let pens = [
            &self.regular.1,
            &self.bold.1,
            &usual.regular.1,
            &usual.bold.1,
        ];
        let pens = pens.map(|face| (face, Pen::of(face, cell / usize::from(wide))));
        let mut dots = HashMap::new();
        let mut at = begin;
        for (text, bold) in &line.spans {
            for c in text.chars() {
                let of = dots.entry((c, *bold)).or_insert_with(|| {
                    let own = usize::from(*bold);
                    let has = pens[own].0.has(c);
                    let (_, pen) = &pens[if has { own } else { own + 2 }];
                    pen.dots(c, (wide, high))
                });
                for (across, down) in of.iter() {
                    let x = usize::try_from(at as i64 + i64::from(*across)).ok();
                    let row = usize::try_from(*down).ok().and_then(|y| rows.get_mut(y));
                    if let Some(dot) = x.and_then(|x| row?.get_mut(x)) {
                        *dot = !line.inverse;
                    }
                }
                at += cell;
            }
        }
        Picture::of_rows(rows)
    }
}

/// A font at the size that fills a cell of a receipt's line.
struct Pen {
    letters: Letters,
    /// Where a letter stands in the cell, from its left edge and from its top.
    from: (f32, f32),
}

impl Pen {
    /// The letters are as wide as the cell, unless they would be higher than the line then.
    fn of(face: &Face, cell: usize) -> Pen {
        const EM: f32 = 1000.0;
        let letters = Letters::of(face, EM);
        let wide = letters.letter(letters.glyph('W')).advance as f32 / EM;
        let line = face.font.metrics().scaled_f32(EM).h_line();
        let line = line.unwrap_or_default();
        let (up, below) = (line.ascender / EM, -line.descender / EM);
        let (cell, high) = (cell as f32, LINE as f32);
        let of_the_line = high / (up + below).max(0.1);
        let em = (cell / wide.max(0.01)).min(of_the_line).max(1.0);
        Pen {
            letters: Letters::of(face, em),
            from: (
                ((cell - em * wide) / 2.0).round(),
                ((high - em * (up + below)) / 2.0 + em * up).round(),
            ),
        }
    }

    /// The black dots of `c` from the corner of its cell, both drawn `times` as wide and as high.
    fn dots(&self, c: char, times: (u8, u8)) -> Vec<(i32, i32)> {
        let (wide, high) = (f32::from(times.0), f32::from(times.1));
        let (x, y) = (self.from.0 * wide, self.from.1 * high);
        let of = self.letters.dots(self.letters.glyph(c), (wide, high));
        let there = of.into_iter();
        there
            .map(|(across, down)| (x as i32 + across, y as i32 + down))
            .collect()
    }
}

/// The dot a letter stands at when the ones before it end here.
fn whole(end: f64) -> i64 {
    end.round() as i64
}

/// A font at a size.
struct Letters {
    scaler: ScalerFont,
}

/// How a letter takes its place in a line: how far the next one is from it, and from where to where its
/// ink may be, in dots from where it stands.
struct Letter {
    advance: f64,
    left: i64,
    right: i64,
}

/// Letters one after another: where they end, and from where to where their ink and they themselves are.
#[derive(Debug, Clone, Copy, Default)]
struct Run {
    end: f64,
    left: i64,
    right: i64,
}

impl Run {
    fn with(self, letter: &Letter) -> Run {
        let at = whole(self.end);
        let end = self.end + letter.advance;
        let right = (at + letter.right).max(end.ceil() as i64);
        Run {
            end,
            left: self.left.min(at + letter.left),
            right: self.right.max(right),
        }
    }

    fn width(self) -> u32 {
        u32::try_from(self.right - self.left).unwrap_or(u32::MAX)
    }
}

/// The most dots from where a letter stands that its outline may go to: the rasterizer counts in 32 bits.
/// A letter of 200 points at 600 dpi is 1667 dots high.
const FARTHEST: f32 = 4000.0;

impl Letters {
    fn of(face: &Face, em: f32) -> Letters {
        Letters {
            scaler: ScalerFont::unhinted(face.font.clone(), Some(em)),
        }
    }

    fn glyph(&self, c: char) -> GlyphId {
        let glyph = self.scaler.font().charmap().map_unicode(c);
        glyph.unwrap_or(GlyphId::NOTDEF)
    }

    fn letter(&self, glyph: GlyphId) -> Letter {
        let metrics = self.scaler.linear_glyph_metrics();
        let ink = metrics.extents(glyph).map(|ink| {
            let left = ink.x_bearing.clamp(-FARTHEST, FARTHEST);
            let right = (ink.x_bearing + ink.width).clamp(-FARTHEST, FARTHEST);
            (left.floor() as i64, right.ceil() as i64)
        });
        let (left, right) = ink.unwrap_or_default();
        Letter {
            advance: f64::from(metrics.h_advance(glyph)),
            left,
            right,
        }
    }

    /// The first line of `text`, no wider than `width`, and what comes after it.
    fn first_line<'t>(
        &self,
        text: &'t str,
        width: Option<u32>,
    ) -> Result<(&'t str, Run, Option<&'t str>), String> {
        let (line, after) = match text.split_once('\n') {
            Some((line, after)) => (line, Some(after)),
            None => (text, None),
        };
        let mut run = Run::default();
        // The end of the last word before a space.
        let mut words = None;
        let mut in_a_word = false;
        for (at, c) in line.char_indices() {
            if c == ' ' && in_a_word {
                words = Some((at, run));
            }
            in_a_word = c != ' ';
            let more = run.with(&self.letter(self.glyph(c)));
            if let Some(width) = width.filter(|width| more.width() > *width) {
                if at == 0 {
                    return Err(format!(
                        "width_mm: the letter {c:?} alone is {} dots wide, and the box {width}",
                        more.width()
                    ));
                }
                let (end, run) = words.unwrap_or((at, run));
                let after = text[end..].trim_start_matches(' ');
                let after = after.strip_prefix('\n').unwrap_or(after);
                return Ok((&line[..end], run, Some(after).filter(|t| !t.is_empty())));
            }
            run = more;
        }
        Ok((line, run, after))
    }

    /// The black dots of a letter `times` as wide and as high: to the right and down from where it
    /// stands.
    fn dots(&self, glyph: GlyphId, times: (f32, f32)) -> Vec<(i32, i32)> {
        let mut outline = Outline {
            times,
            commands: Vec::new(),
        };
        // A glyph that cannot be read has no dots.
        let drawn = self.scaler.outline(glyph);
        let drawn = drawn.map(|letter| letter.draw(DrawMemory::Scratch, &mut outline));
        if !matches!(drawn, Some(Ok(_))) || outline.commands.is_empty() {
            return Vec::new();
        }
        let (covered, place) = Mask::new(&outline.commands[..]).render();
        let columns = 0..place.width as i32;
        let every = (0..place.height as i32).flat_map(|y| columns.clone().map(move |x| (x, y)));
        every
            .zip(covered)
            .filter(|(_, covered)| *covered >= HALF)
            .map(|((x, y), _)| (place.left + x, place.top + y))
            .collect()
    }
}

/// Of a dot, out of 255.
const HALF: u8 = 128;

/// An outline for the rasterizer: down is more, and to a font it is less.
struct Outline {
    /// It is made as many times as wide and as high.
    times: (f32, f32),
    commands: Vec<Command>,
}

impl Outline {
    fn point(&self, x: f32, y: f32) -> Point {
        let near = |n: f32| match n.is_nan() {
            true => 0.0,
            false => n.clamp(-FARTHEST, FARTHEST),
        };
        Point::new(near(x * self.times.0), near(-y * self.times.1))
    }
}

impl PathSink for Outline {
    fn move_to(&mut self, x: f32, y: f32) {
        self.commands.push(Command::MoveTo(self.point(x, y)));
    }

    fn line_to(&mut self, x: f32, y: f32) {
        self.commands.push(Command::LineTo(self.point(x, y)));
    }

    fn quad_to(&mut self, cx0: f32, cy0: f32, x: f32, y: f32) {
        let to = Command::QuadTo(self.point(cx0, cy0), self.point(x, y));
        self.commands.push(to);
    }

    fn curve_to(&mut self, cx0: f32, cy0: f32, cx1: f32, cy1: f32, x: f32, y: f32) {
        let (from, before) = (self.point(cx0, cy0), self.point(cx1, cy1));
        let to = Command::CurveTo(from, before, self.point(x, y));
        self.commands.push(to);
    }

    fn close(&mut self) {
        self.commands.push(Command::Close);
    }
}
