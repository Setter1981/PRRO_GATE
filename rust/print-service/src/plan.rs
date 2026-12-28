//! The drawing plan of a `windows_driver` printer: a job's [`Layout`] on the page the printer's
//! Windows driver measured, as drawing commands in device pixels. Pure — no Windows here: it is
//! tested on every platform with golden command lists, and the Windows executor (`wingdi.rs`)
//! only carries the commands out.
//!
//! The grid is the one the ESC/POS methods print (same wrapping, same pairs, same rules); only
//! the way it reaches paper differs.
//!
//! * **The cell.** `cell_w = floor((printable width − margins) / chars_per_line)`, so exactly
//!   `chars_per_line` characters fit (never clipped at the right edge); the pixels left over are
//!   split left and right, so the grid is centred. `cell_h = 2 × cell_w` (at equal horizontal and
//!   vertical resolution; otherwise the same 2:1 in millimetres): the proportions of a receipt
//!   printer's own font A (12 × 24 dots at 203 dpi), which is what a receipt reader is used to,
//!   and the natural proportions of a monospace face (an advance of about half its cell height),
//!   so the glyphs are neither squeezed nor stretched. The font is drawn a little smaller than
//!   its cell ([`font_box`]: like font A's 10-dot glyph in its 12-dot cell), so neighbouring
//!   letters and lines never touch.
//! * **Text.** One [`Cmd::Text`] per line; the executor gives every character an explicit
//!   advance of `cell_w`, so the grid holds even when Windows substitutes a glyph from another
//!   font. Double width / height double the cell. Centred and right-aligned lines are placed by
//!   pixels within the grid, as a printer aligns them.
//! * **Rules.** `-` is one line, `=` two — black rectangles across exactly the grid's width; a
//!   rule of any other character is that character the whole width, as text.
//! * **QR.** Our own encoding ([`qr_matrix`]: error correction M, byte mode — the item's text as
//!   UTF-8 bytes, exactly what a phone reads back). Every run of dark modules is one black
//!   rectangle of whole pixels (no bitmap, no smoothing), the symbol centred on the grid with a
//!   quiet zone of [`QR_QUIET_MODULES`] above and below. Its module is the largest whole number
//!   of pixels that fits the asked size (the item's `size`, or the printer's default, in
//!   receipt-printer dots of [`DOT_DPI`]), at least [`MIN_QR_MODULE`], made smaller until the
//!   symbol fits the grid's width (and, on a paged printer, one page); one that does not fit
//!   even at [`MIN_QR_MODULE`] is refused (`bad_item`).
//! * **Condensed text.** The same face as high as the other letters and narrower: a cell of the
//!   grid's width over the condensed characters to the line.
//! * **Bar codes.** Our own (`crate::code128`), its bars black rectangles as the QR's modules are,
//!   centred, the dots of a module those of [`DOT_DPI`], fewer (one at least) where the page is
//!   narrower than the base's; one that does not fit the grid even so is its data as text.
//! * **Enlarged, underlined, inverse text.** The cell so many times as wide and as high; a black
//!   rectangle at the foot of the line's cells; a black rectangle over them and white letters.
//! * **Tables.** Each line of the layout, its bold pieces in the bold face.
//! * **Images.** The dots of the layout as the bars of a bar code are. Only an image higher than a
//!   page is cut by the page's end.
//! * **Pages.** On a page as long as the job (the driver granted the length asked:
//!   [`PageInfo::custom_length`]) there is no page break. Otherwise a line, a rule or a QR that
//!   would not fit the rest of the page starts the next page ([`Cmd::PageBreak`]): nothing is cut
//!   in the middle, nothing is lost or repeated. The plan reports its `pages` and the `length`
//!   the job needs laid end to end.

use print_contract::{reason, Align};
use qrcode::bits::Bits;
use qrcode::{Color, EcLevel, QrCode, Version};

use crate::code128;
use crate::picture::Picture;
use crate::render::{char_len, pieces, Block, Layout, Look, Refusal};

/// The dot `qr.size` counts in: a receipt printer's (most thermal heads print 203 dots an inch,
/// 8 a millimetre), so a `size` means the same on paper for every method.
pub const DOT_DPI: u32 = 203;

/// A cell is this many times as high as it is wide (in millimetres).
pub const CELL_HEIGHT_PER_WIDTH: u32 = 2;

/// The narrowest cell that still prints a readable letter, in pixels.
pub const MIN_CELL: u32 = 4;

/// The smallest QR module, in pixels.
pub const MIN_QR_MODULE: u32 = 2;

/// The quiet zone above and below a QR code, in modules (the standard's 4).
pub const QR_QUIET_MODULES: u32 = 4;

/// What the driver said of its page (`GetDeviceCaps`), and whether it gave a page as long as
/// the job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PageInfo {
    /// The printable area, in device pixels (`HORZRES` × `VERTRES`).
    pub printable_w: u32,
    pub printable_h: u32,
    /// Dots per inch (`LOGPIXELSX` / `LOGPIXELSY`).
    pub dpi_x: u32,
    pub dpi_y: u32,
    /// The driver gave a page as long as the job: no page breaks, `printable_h` is no limit.
    pub custom_length: bool,
}

/// The printer's character grid as its settings give it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Grid {
    pub chars_per_line: u16,
    /// Left and right margin inside the printable area, in tenths of a millimetre (for a
    /// driver that reports a printable area wider than the paper really takes).
    pub margin_left: u16,
    pub margin_right: u16,
}

/// Where the grid lies on the page, in device pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Metrics {
    /// The grid's left edge, from the printable area's left edge.
    pub grid_x: u32,
    /// `chars_per_line × cell_w`.
    pub grid_w: u32,
    pub cell_w: u32,
    pub cell_h: u32,
}

/// The font in a cell: `w` × `h` pixels (what `CreateFontW` is asked for), drawn `dx`, `dy`
/// into the cell. The gap is one sixth of the width and one twelfth of the height (at least a
/// pixel each), split on both sides.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FontBox {
    pub w: u32,
    pub h: u32,
    pub dx: u32,
    pub dy: u32,
}

/// The font for a cell of `cell_w` × `cell_h` pixels.
pub fn font_box(cell_w: u32, cell_h: u32) -> FontBox {
    let gap_w = (cell_w / 6).max(1);
    let gap_h = (cell_h / 12).max(1);
    FontBox {
        w: cell_w.saturating_sub(gap_w),
        h: cell_h.saturating_sub(gap_h),
        dx: gap_w / 2,
        dy: gap_h / 2,
    }
}

/// One drawing command, in device pixels from the printable area's top-left corner of the
/// current page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cmd {
    /// One line's run of text: its character `k` in the cell at `x + k × cell_w`, the cells'
    /// top at `y`, each `cell_w` × `cell_h` (double width / height already doubled).
    Text {
        x: u32,
        y: u32,
        cell_w: u32,
        cell_h: u32,
        bold: bool,
        /// On a black rectangle drawn before it; else the letters are black.
        white: bool,
        text: String,
    },
    /// A black rectangle of whole pixels.
    Rect { x: u32, y: u32, w: u32, h: u32 },
    /// End this page and start the next; `y` counts from its top again.
    PageBreak,
}

/// A job's drawing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub cmds: Vec<Cmd>,
    /// Pages the job takes (`PageBreak`s + 1).
    pub pages: u32,
    /// The height of the job laid end to end, in pixels: what a page as long as the job holds.
    pub length: u32,
    pub metrics: Metrics,
}

/// Why a job cannot be drawn on a page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanError {
    /// An item does not fit (a QR code too big even at the smallest module): `bad_item`.
    Item(Refusal),
    /// The page cannot hold the grid (too narrow for the characters per line, a line taller
    /// than a page).
    Page(String),
}

/// Tenths of a millimetre at `dpi`, in whole pixels (rounded).
pub fn mm10_to_px(tenths: u16, dpi: u32) -> u32 {
    (u32::from(tenths) * dpi + 127) / 254
}

/// Pixels at `dpi`, in millimetres.
pub fn px_to_mm(px: u32, dpi: u32) -> f64 {
    if dpi == 0 {
        return 0.0;
    }
    f64::from(px) * 25.4 / f64::from(dpi)
}

/// The grid on `page`.
pub fn metrics(page: &PageInfo, grid: &Grid) -> Result<Metrics, String> {
    if page.dpi_x == 0 || page.dpi_y == 0 {
        return Err(format!(
            "the driver reports a resolution of {} x {} dpi",
            page.dpi_x, page.dpi_y
        ));
    }
    let left = mm10_to_px(grid.margin_left, page.dpi_x);
    let right = mm10_to_px(grid.margin_right, page.dpi_x);
    let avail = page.printable_w.saturating_sub(left + right);
    let cpl = u32::from(grid.chars_per_line.max(1));
    let cell_w = avail / cpl;
    let cell_h = (cell_w * CELL_HEIGHT_PER_WIDTH * page.dpi_y + page.dpi_x / 2) / page.dpi_x;
    if cell_w < MIN_CELL || cell_h < MIN_CELL {
        return Err(format!(
            "the printable width of {} px, less the margins ({left} + {right} px), leaves \
             {cell_w} px a character for {cpl} characters a line ({MIN_CELL} at least): set fewer \
             characters per line or smaller margins, or check the driver's paper",
            page.printable_w
        ));
    }
    let grid_w = cell_w * cpl;
    Ok(Metrics {
        grid_x: left + (avail - grid_w) / 2,
        grid_w,
        cell_w,
        cell_h,
    })
}

/// A QR code's modules.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QrMatrix {
    /// Modules a side.
    pub width: u32,
    dark: Vec<bool>,
}

impl QrMatrix {
    /// Whether the module in column `x`, row `y` is dark.
    pub fn dark(&self, x: u32, y: u32) -> bool {
        self.dark[(y * self.width + x) as usize]
    }
}

/// The QR code of `data`: model 2, error correction M, the smallest version that holds the text
/// in **byte mode** — its UTF-8 bytes as they are, which is what a phone reads back as the text.
/// (The encoder's own choice of modes may put such bytes in its Kanji mode — for one, Cyrillic
/// `ВВ` is `D0 92 D0 92` in UTF-8 and `92 D0` is a Shift JIS pair — and a phone would then read
/// Japanese characters.)
pub fn qr_matrix(data: &str) -> Result<QrMatrix, String> {
    for version in 1..=40 {
        let mut bits = Bits::new(Version::Normal(version));
        if bits.push_byte_data(data.as_bytes()).is_err()
            || bits.push_terminator(EcLevel::M).is_err()
        {
            continue;
        }
        let code = QrCode::with_bits(bits, EcLevel::M).map_err(|e| format!("{e:?}"))?;
        let width = u32::try_from(code.width()).map_err(|e| e.to_string())?;
        let dark = code
            .to_colors()
            .into_iter()
            .map(|c| c == Color::Dark)
            .collect();
        return Ok(QrMatrix { width, dark });
    }
    Err(format!(
        "{} bytes do not fit a QR code (error correction M, byte mode)",
        data.len()
    ))
}

/// How a rule of `ch` is drawn: `Some(n)` — `n` lines across the grid; `None` — as the
/// character itself.
fn rule_strokes(ch: char) -> Option<u32> {
    match ch {
        '-' => Some(1),
        '=' => Some(2),
        _ => None,
    }
}

/// Places things down the page.
struct Placer {
    cmds: Vec<Cmd>,
    /// The next free row of the current page.
    y: u32,
    pages: u32,
    length: u32,
    /// The page height, on a paged printer; `None` on a page as long as the job.
    page_h: Option<u32>,
}

impl Placer {
    /// Room for something `h` pixels high: on this page if it fits there, else at the top of
    /// the next. Its `y`.
    fn place(&mut self, h: u32) -> Result<u32, String> {
        self.length += h;
        if let Some(page_h) = self.page_h {
            if h > page_h {
                return Err(format!(
                    "{h} px do not fit the driver's page of {page_h} px"
                ));
            }
            if self.y + h > page_h {
                self.cmds.push(Cmd::PageBreak);
                self.pages += 1;
                self.y = 0;
            }
        }
        let y = self.y;
        self.y += h;
        Ok(y)
    }
}

fn item_error(index: usize, text: String) -> PlanError {
    PlanError::Item(Refusal::item(reason::BAD_ITEM, index, text))
}

fn page_error(index: usize, text: String) -> PlanError {
    PlanError::Page(format!("item {index}: {text}"))
}

/// One line of text at `y` in cells of `cell` (width, height), placed on the grid by `align`; a
/// line of spaces is nothing.
fn text_at(
    m: &Metrics,
    y: u32,
    cell: (u32, u32),
    align: Align,
    bold: bool,
    line: &str,
) -> Option<Cmd> {
    if line.chars().all(|c| c == ' ') {
        return None;
    }
    let (cell_w, cell_h) = cell;
    Some(Cmd::Text {
        x: left_of(m, char_len(line) as u32 * cell_w, align),
        y,
        cell_w,
        cell_h,
        bold,
        white: false,
        text: line.to_string(),
    })
}

/// Where something `width` pixels wide begins on the grid.
fn left_of(m: &Metrics, width: u32, align: Align) -> u32 {
    let free = m.grid_w.saturating_sub(width);
    m.grid_x
        + match align {
            Align::Left => 0,
            Align::Center => free / 2,
            Align::Right => free,
        }
}

/// [`text_at`] with what `look` has beside the letters, along the whole line, spaces too: a line
/// under them, or black they are white on (without a line then, as a receipt printer has it).
fn looking(
    m: &Metrics,
    y: u32,
    cell: (u32, u32),
    align: Align,
    bold: bool,
    look: Look,
    line: &str,
) -> Vec<Cmd> {
    let mut letters = text_at(m, y, cell, align, bold, line);
    let w = char_len(line) as u32 * cell.0;
    let (x, h) = (left_of(m, w, align), cell.1);
    if w == 0 || !(look.inverse || look.underline) {
        return letters.into_iter().collect();
    }
    if look.inverse {
        if let Some(Cmd::Text { white, .. }) = &mut letters {
            *white = true;
        }
        let black = Cmd::Rect { x, y, w, h };
        return std::iter::once(black).chain(letters).collect();
    }
    let thick = (h / 12).max(1);
    let under = Cmd::Rect {
        x,
        y: y + h - thick,
        w,
        h: thick,
    };
    letters.into_iter().chain([under]).collect()
}

/// The runs of dark modules among `n`: where each starts, and where it has ended.
fn runs(n: u32, dark: impl Fn(u32) -> bool) -> Vec<(u32, u32)> {
    let mut runs: Vec<(u32, u32)> = Vec::new();
    for i in (0..n).filter(|i| dark(*i)) {
        match runs.last_mut() {
            Some((_, end)) if *end == i => *end = i + 1,
            _ => runs.push((i, i + 1)),
        }
    }
    runs
}

/// The width of a letter's cell on a line of the usual ones, or of `condensed` of them.
fn letter_w(m: &Metrics, index: usize, condensed: Option<u16>) -> Result<u32, PlanError> {
    let cell_w = condensed.map_or(m.cell_w, |n| m.grid_w / u32::from(n.max(1)));
    if cell_w < MIN_CELL {
        let text = format!(
            "condensed letters of {cell_w} px cannot be read ({MIN_CELL} at least): set fewer \
             chars_per_line_condensed"
        );
        return Err(item_error(index, text));
    }
    Ok(cell_w)
}

/// An image, its dots those of [`DOT_DPI`] in whole pixels, fewer where the grid is narrower. On one
/// page if it fits one, else its rows go on from page to page.
fn image(
    p: &mut Placer,
    m: &Metrics,
    page: &PageInfo,
    align: Align,
    picture: &Picture,
) -> Result<(), PlanError> {
    // A page narrower than the paper the job was laid out for.
    let picture = &picture.smaller(picture.width().div_ceil(m.grid_w));
    let (w, h) = (picture.width(), picture.height());
    let mx = (page.dpi_x / DOT_DPI).clamp(1, m.grid_w / w.max(1));
    let my = ((mx * page.dpi_y + page.dpi_x / 2) / page.dpi_x).max(1);
    let x = left_of(m, w * mx, align);
    let whole = p.page_h.is_none_or(|page_h| h * my <= page_h);
    let mut top = 0;
    if whole {
        top = p.place(h * my).map_err(PlanError::Page)?;
    }
    for row in 0..h {
        let y = if whole {
            top + row * my
        } else {
            p.place(my).map_err(PlanError::Page)?
        };
        for (start, end) in runs(w, |col| picture.dark(col, row)) {
            p.cmds.push(Cmd::Rect {
                x: x + start * mx,
                y,
                w: (end - start) * mx,
                h: my,
            });
        }
    }
    Ok(())
}

/// The drawing of `layout` on `page`, with the printer's `grid`.
pub fn plan(layout: &Layout, page: &PageInfo, grid: &Grid) -> Result<Plan, PlanError> {
    let m = metrics(page, grid).map_err(PlanError::Page)?;
    let mut p = Placer {
        cmds: Vec::new(),
        y: 0,
        pages: 1,
        length: 0,
        page_h: (!page.custom_length).then_some(page.printable_h),
    };
    for block in &layout.blocks {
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
                let cell_w = letter_w(&m, *index, *condensed)?;
                let (wide, high) = look.times(*size);
                let cell = (u32::from(wide) * cell_w, u32::from(high) * m.cell_h);
                for line in lines {
                    let y = p.place(cell.1).map_err(|t| page_error(*index, t))?;
                    p.cmds
                        .extend(looking(&m, y, cell, *align, *bold, *look, line));
                }
            }
            Block::Table {
                index,
                condensed,
                lines,
            } => {
                let cell_w = letter_w(&m, *index, *condensed)?;
                for line in lines {
                    let y = p.place(m.cell_h).map_err(|t| page_error(*index, t))?;
                    let mut at = 0;
                    for span in line {
                        let m = Metrics {
                            grid_x: m.grid_x + at * cell_w,
                            ..m
                        };
                        let cell = (cell_w, m.cell_h);
                        let letters = text_at(&m, y, cell, Align::Left, span.bold, &span.text);
                        p.cmds.extend(letters);
                        at += char_len(&span.text) as u32;
                    }
                }
            }
            Block::Image { align, picture } => image(&mut p, &m, page, *align, picture)?,
            Block::Barcode {
                index,
                data,
                size,
                height,
                text,
            } => {
                let bars = code128::modules(data);
                let n = bars.len() as u32;
                let width = n + 2 * code128::QUIET_MODULES;
                let dot = |dpi: u32| (dpi / DOT_DPI).max(1);
                let asked = (u32::from(*size) * page.dpi_x / DOT_DPI).max(1);
                let mx = asked.min(m.grid_w / width);
                let place = |p: &mut Placer, h| p.place(h).map_err(|t| page_error(*index, t));
                let mut letters = text.clone();
                if mx < dot(page.dpi_x) {
                    letters = pieces(data, (m.grid_w / m.cell_w) as usize);
                } else {
                    let h = u32::from(*height) * page.dpi_y / DOT_DPI;
                    let y = place(&mut p, h.max(1))?;
                    let x = m.grid_x + (m.grid_w - n * mx) / 2;
                    for (start, end) in runs(n, |i| bars[i as usize]) {
                        p.cmds.push(Cmd::Rect {
                            x: x + start * mx,
                            y,
                            w: (end - start) * mx,
                            h: h.max(1),
                        });
                    }
                }
                for line in &letters {
                    let y = place(&mut p, m.cell_h)?;
                    let cell = (m.cell_w, m.cell_h);
                    p.cmds
                        .extend(text_at(&m, y, cell, Align::Center, false, line));
                }
            }
            Block::Rule { index, ch, line } => {
                let y = p.place(m.cell_h).map_err(|t| page_error(*index, t))?;
                match rule_strokes(*ch) {
                    Some(strokes) => {
                        let t = (m.cell_h / 12).max(1);
                        let band = (2 * strokes - 1) * t;
                        let top = y + m.cell_h.saturating_sub(band) / 2;
                        for s in 0..strokes {
                            p.cmds.push(Cmd::Rect {
                                x: m.grid_x,
                                y: top + 2 * s * t,
                                w: m.grid_w,
                                h: t,
                            });
                        }
                    }
                    None => p.cmds.push(Cmd::Text {
                        x: m.grid_x,
                        y,
                        cell_w: m.cell_w,
                        cell_h: m.cell_h,
                        bold: false,
                        white: false,
                        text: line.clone(),
                    }),
                }
            }
            Block::Qr { index, data, size } => {
                let code = qr_matrix(data).map_err(|t| item_error(*index, t))?;
                let n = code.width;
                let module_h = |mx: u32| ((mx * page.dpi_y + page.dpi_x / 2) / page.dpi_x).max(1);
                let asked = u32::from(*size) * page.dpi_x / DOT_DPI;
                let mut mx = asked.max(MIN_QR_MODULE).min(m.grid_w / n);
                if let Some(page_h) = p.page_h {
                    while mx >= MIN_QR_MODULE && (n + 2 * QR_QUIET_MODULES) * module_h(mx) > page_h
                    {
                        mx -= 1;
                    }
                }
                if mx < MIN_QR_MODULE {
                    return Err(item_error(
                        *index,
                        format!(
                            "the QR code ({n} modules a side) does not fit the printer's grid of \
                             {} x {} px with modules of {MIN_QR_MODULE} px: give less qr.data",
                            m.grid_w,
                            p.page_h.unwrap_or(u32::MAX)
                        ),
                    ));
                }
                let my = module_h(mx);
                let y = p
                    .place((n + 2 * QR_QUIET_MODULES) * my)
                    .map_err(|t| page_error(*index, t))?;
                let qx = m.grid_x + (m.grid_w - n * mx) / 2;
                let qy = y + QR_QUIET_MODULES * my;
                for row in 0..n {
                    for (start, end) in runs(n, |col| code.dark(col, row)) {
                        p.cmds.push(Cmd::Rect {
                            x: qx + start * mx,
                            y: qy + row * my,
                            w: (end - start) * mx,
                            h: my,
                        });
                    }
                }
            }
            Block::Feed { lines } => {
                for _ in 0..*lines {
                    p.place(m.cell_h).map_err(PlanError::Page)?;
                }
            }
            // A driver printer's capabilities have neither (its driver decides): its layout
            // never holds them, nor a beep, a logo or the code pages; there is nothing to draw.
            Block::Cut { .. }
            | Block::Drawer
            | Block::Beep
            | Block::Logo { .. }
            | Block::CodePages => {}
        }
    }
    Ok(Plan {
        cmds: p.cmds,
        pages: p.pages,
        length: p.length,
        metrics: m,
    })
}
