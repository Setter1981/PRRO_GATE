//! The pictures the service sends: a QR code or a bar code drawn for a printer that cannot draw it
//! itself, an image of the job. And the two ways to send one: a raster image (`GS v 0`) and the older
//! column image (`ESC *`).
//!
//! A picture is sent from the paper's left edge, with the blank dots before it that put it in its
//! place: some printers do not align a picture by `ESC a`.

use std::fmt;
use std::hash::{DefaultHasher, Hash, Hasher};

use print_contract::Align;

use crate::code128;
use crate::plan::{QrMatrix, QR_QUIET_MODULES};

/// How a picture is sent.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Way {
    /// `GS v 0`.
    #[default]
    Raster,
    /// `ESC *` in its 24-dot mode.
    BitImage,
}

/// The most dot rows of one `GS v 0`: a printer with a small buffer takes them one after another,
/// and prints them without a gap.
const BAND: usize = 48;

/// The dot rows of one `ESC *` line.
const COLUMN: usize = 24;

/// `ESC 3 24` — a line feed goes on by 24 dots, so that the lines of a column image touch.
const SPACING_OF_AN_IMAGE: [u8; 3] = [0x1B, 0x33, COLUMN as u8];

/// `ESC 2` — the printer's usual line spacing.
const SPACING_OF_TEXT: [u8; 2] = [0x1B, 0x32];

/// Dots, row by row.
#[derive(Clone, PartialEq, Eq)]
pub struct Picture {
    rows: Vec<Vec<bool>>,
}

/// Its size and a hash of its dots: a job is told from another by the text of its layout.
impl fmt::Debug for Picture {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut hash = DefaultHasher::new();
        self.rows.hash(&mut hash);
        let (w, h) = (self.width(), self.height());
        write!(f, "Picture({w}x{h} {:016x})", hash.finish())
    }
}

impl Picture {
    /// `width` dots by `height`, `dark` of a column and a row.
    pub fn of(width: u32, height: u32, dark: impl Fn(u32, u32) -> bool) -> Picture {
        let row = |y| (0..width).map(|x| dark(x, y)).collect();
        Picture {
            rows: (0..height).map(row).collect(),
        }
    }

    /// Rows of one length, a black dot `true`.
    pub(crate) fn of_rows(rows: Vec<Vec<bool>>) -> Picture {
        Picture { rows }
    }

    pub fn width(&self) -> u32 {
        self.rows.first().map_or(0, Vec::len) as u32
    }

    pub fn height(&self) -> u32 {
        self.rows.len() as u32
    }

    /// Whether the dot in column `x`, row `y` is black.
    pub fn dark(&self, x: u32, y: u32) -> bool {
        self.rows[y as usize][x as usize]
    }

    /// Turned clockwise by `degrees`: 0, 90, 180 or 270.
    pub fn turned(&self, degrees: u16) -> Picture {
        let (w, h) = (self.width(), self.height());
        match degrees {
            90 => Picture::of(h, w, |x, y| self.dark(y, h - 1 - x)),
            180 => Picture::of(w, h, |x, y| self.dark(w - 1 - x, h - 1 - y)),
            270 => Picture::of(h, w, |x, y| self.dark(w - 1 - y, x)),
            _ => self.clone(),
        }
    }

    /// Its rows as bytes, a bit for each dot and 1 for a black one, each row filled up to a whole
    /// byte with blank dots.
    pub fn packed(&self) -> Vec<u8> {
        let rows = self.rows.iter();
        rows.flat_map(|row| row.chunks(8).map(byte)).collect()
    }

    /// `step` times smaller each way: a dot is black when half of those it stands for are.
    pub fn smaller(&self, step: u32) -> Picture {
        if step <= 1 {
            return self.clone();
        }
        let (w, h) = (self.width(), self.height());
        Picture::of(w.div_ceil(step), h.div_ceil(step), |x, y| {
            let columns = x * step..((x + 1) * step).min(w);
            let rows = y * step..((y + 1) * step).min(h);
            let all = columns.len() * rows.len();
            let black = rows.flat_map(|y| columns.clone().map(move |x| (x, y)));
            2 * black.filter(|(x, y)| self.dark(*x, *y)).count() >= all
        })
    }

    /// The picture with the blank dots before it that put it at `align` on `dots_per_line`.
    pub fn placed(mut self, align: Align, dots_per_line: u16) -> Picture {
        let free = u32::from(dots_per_line).saturating_sub(self.width());
        let left = match align {
            Align::Left => 0,
            Align::Center => free / 2,
            Align::Right => free,
        };
        for row in &mut self.rows {
            row.splice(0..0, (0..left).map(|_| false));
        }
        self
    }

    /// [`Picture::of`] in the middle of `dots_per_line`.
    fn centred(
        width: u32,
        height: u32,
        dots_per_line: u16,
        dark: impl Fn(u32, u32) -> bool,
    ) -> Picture {
        Picture::of(width, height, dark).placed(Align::Center, dots_per_line)
    }

    /// A QR code with `size` dots a module and its quiet zone.
    pub fn of_qr(code: &QrMatrix, size: u8, dots_per_line: u16) -> Picture {
        let size = u32::from(size);
        let module = |dot: u32| (dot / size).checked_sub(QR_QUIET_MODULES);
        let inside = |m: Option<u32>| m.filter(|m| *m < code.width);
        let side = qr_dots(code.width, size);
        Picture::centred(side, side, dots_per_line, |x, y| {
            match (inside(module(x)), inside(module(y))) {
                (Some(x), Some(y)) => code.dark(x, y),
                _ => false,
            }
        })
    }

    /// The bars of `data` ([`code128`]), `size` dots a module, with their quiet zones.
    pub fn of_barcode(data: &str, size: u8, height: u8, dots_per_line: u16) -> Picture {
        let bars = code128::modules(data);
        let size = u32::from(size);
        let width = barcode_dots(bars.len() as u32, size);
        Picture::centred(width, u32::from(height), dots_per_line, |x, _| {
            let module = (x / size).checked_sub(code128::QUIET_MODULES);
            module.is_some_and(|m| bars.get(m as usize) == Some(&true))
        })
    }

    /// The commands that print it.
    pub fn commands(&self, way: Way) -> Vec<u8> {
        match way {
            Way::Raster => self.raster(),
            Way::BitImage => self.columns(),
        }
    }

    fn raster(&self) -> Vec<u8> {
        let mut out = Vec::new();
        for band in self.rows.chunks(BAND) {
            let across = band[0].len().div_ceil(8);
            out.extend([0x1D, 0x76, 0x30, 0]);
            out.extend((across as u16).to_le_bytes());
            out.extend((band.len() as u16).to_le_bytes());
            for row in band {
                out.extend(row.chunks(8).map(byte));
            }
        }
        out
    }

    fn columns(&self) -> Vec<u8> {
        let mut out = SPACING_OF_AN_IMAGE.to_vec();
        for band in self.rows.chunks(COLUMN) {
            let across = band[0].len();
            out.extend([0x1B, 0x2A, 33]);
            out.extend((across as u16).to_le_bytes());
            for x in 0..across {
                let column: Vec<bool> = band.iter().map(|row| row[x]).collect();
                out.extend((0..3).map(|i| byte(column.chunks(8).nth(i).unwrap_or_default())));
            }
            out.push(crate::render::esc::LF);
        }
        out.extend(SPACING_OF_TEXT);
        out
    }
}

/// Eight dots as a byte, the first one its highest bit; the ones that are not there are blank.
fn byte(dots: &[bool]) -> u8 {
    let bits = dots.iter().enumerate();
    bits.map(|(i, dark)| if *dark { 0x80 >> i } else { 0 })
        .sum()
}

/// The width of a QR code of `modules` a side with its quiet zone, in dots.
fn qr_dots(modules: u32, size: u32) -> u32 {
    (modules + 2 * QR_QUIET_MODULES) * size
}

fn barcode_dots(modules: u32, size: u32) -> u32 {
    (modules + 2 * code128::QUIET_MODULES) * size
}

/// The least dots of a module that a phone still reads off thermal paper.
const LEAST_QR_SIZE: u8 = 2;

/// The size a QR code of `modules` a side is drawn at when `asked` is asked: the largest up to it
/// that fits the paper; `None`: it does not fit.
pub fn qr_size(modules: u32, asked: u8, dots_per_line: u16) -> Option<u8> {
    let fits = |size: &u8| qr_dots(modules, u32::from(*size)) <= u32::from(dots_per_line);
    let largest = asked.max(LEAST_QR_SIZE);
    (LEAST_QR_SIZE..=largest).rev().find(fits)
}

/// The dots of a module a bar code of `modules` is printed at; `None`: it does not fit the paper.
pub fn barcode_size(modules: u32, dots_per_line: u16) -> Option<u8> {
    [2, 1]
        .into_iter()
        .find(|size| barcode_dots(modules, u32::from(*size)) <= u32::from(dots_per_line))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_largest_size_that_fits_is_taken() {
        // Version 1: 21 modules, 29 with the quiet zone.
        for (asked, dots, want) in [
            (5, 384, Some(5)),
            (16, 464, Some(16)),
            (16, 463, Some(15)),
            (1, 384, Some(2)),
            (3, 58, Some(2)),
            (3, 57, None),
        ] {
            assert_eq!(qr_size(21, asked, dots), want, "{asked} on {dots}");
        }
        for (dots, want) in [(200, Some(2)), (199, Some(1)), (100, Some(1)), (99, None)] {
            assert_eq!(barcode_size(80, dots), want, "{dots}");
        }
    }

    /// A picture of 9 dots by 25, dark at its corners, on a line of 12: one blank dot to the left.
    #[test]
    fn the_two_ways_send_the_same_dots() {
        let corner = |x, y| (x == 0 || x == 8) && (y == 0 || y == 24);
        let p = Picture::centred(9, 25, 12, corner);
        let mut raster = vec![0x1D, 0x76, 0x30, 0, 2, 0, 25, 0];
        raster.extend([0b0100_0000, 0b0100_0000]);
        raster.extend([0; 46]);
        raster.extend([0b0100_0000, 0b0100_0000]);
        assert_eq!(p.commands(Way::Raster), raster);

        let line = |column: [u8; 3]| {
            let mut line = vec![0x1B, 0x2A, 33, 10, 0];
            for x in 0..10 {
                line.extend(if x == 1 || x == 9 { column } else { [0; 3] });
            }
            line.push(0x0A);
            line
        };
        let want = [
            vec![0x1B, 0x33, 24],
            line([0x80, 0, 0]),
            line([0x80, 0, 0]),
            vec![0x1B, 0x32],
        ];
        assert_eq!(p.commands(Way::BitImage), want.concat());
    }

    #[test]
    fn a_picture_is_turned_clockwise() {
        // An L: its foot at the bottom, to the right.
        let l = Picture::of(2, 3, |x, y| x == 0 || y == 2);
        let drawn = |p: &Picture| -> Vec<String> {
            let row = |y| (0..p.width()).map(move |x| if p.dark(x, y) { '#' } else { '.' });
            (0..p.height()).map(|y| row(y).collect()).collect()
        };
        assert_eq!(drawn(&l.turned(0)), ["#.", "#.", "##"]);
        assert_eq!(drawn(&l.turned(90)), ["###", "#.."]);
        assert_eq!(drawn(&l.turned(180)), ["##", ".#", ".#"]);
        assert_eq!(drawn(&l.turned(270)), ["..#", "###"]);
        assert_eq!(l.turned(90).packed(), [0b1110_0000, 0b1000_0000]);
        let wide = Picture::of(9, 1, |x, _| x == 8);
        assert_eq!(wide.packed(), [0, 0b1000_0000]);
    }

    #[test]
    fn a_high_picture_goes_in_bands() {
        let p = Picture::centred(8, 100, 8, |_, y| y == 99);
        let bytes = p.commands(Way::Raster);
        let band = |rows: u8| [0x1D, 0x76, 0x30, 0, 1, 0, rows, 0];
        assert_eq!(bytes.len(), 3 * 8 + 100);
        assert_eq!(bytes[..8], band(48));
        assert_eq!(bytes[56..64], band(48));
        assert_eq!(bytes[112..120], band(4));
        assert_eq!(bytes[120..], [0, 0, 0, 0xFF]);
    }
}
