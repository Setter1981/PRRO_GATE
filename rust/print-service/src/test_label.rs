//! What is on the test label (`POST /v2/label/test`): as much of it as the label has place for, from the
//! top down. Pure: [`items`] lays out, [`crate::label`] makes the bytes.
//!
//! How wide a line comes out only the printer knows, but for the one the service draws. Of TSPL's own
//! fonts the width of a letter is in its manual; of ZPL's and of a loaded one it is taken here with
//! something to spare.

use print_contract::v2::label::{
    BarcodeText, LabelCodePage, LabelItem, LabelLanguage, Symbology, TextRender,
};

use crate::drawn;
use crate::label::{dots, points};

/// An item, and the code page it is printed in when it is not the printer's own.
pub type Shown = (Option<LabelCodePage>, LabelItem);

/// Letters by which one sees whether a font has the Ukrainian ones.
const WORDS: &[&str] = &["Їжак", "ґава", "єдність", "зʼїзд"];

/// The pages TSPL is shown in, and what the printer calls them.
const PAGES: &[(LabelCodePage, &str)] = &[
    (LabelCodePage::Cp866, "866"),
    (LabelCodePage::Cp1251, "1251"),
    (LabelCodePage::Utf8, "UTF-8"),
];

/// The points of the lines in the loaded fonts, and of the one the service draws.
const POINTS: u8 = 10;

/// A label of this size, in millimetres, for a printer of `dpi` that speaks `language` and has these fonts
/// loaded. What did not fit is not there, and nothing that would come after it. `None`: not even the frame
/// and the first line fit.
pub fn items(
    size: (f64, f64),
    dpi: u16,
    language: LabelLanguage,
    fonts: &[String],
) -> Option<Vec<Shown>> {
    let mut paper = Paper::of(size, dpi);
    let own = letters(language, dpi);
    let (width, height) = size;
    let name = language.name();
    let about = format!("{width} x {height} mm, {dpi} dpi, {name}");
    paper.line(None, &own, &[about])?;
    // From here on what does not fit ends the label.
    let _ = paper.rest(language, &own, fonts);
    Some(paper.items)
}

/// The sample, and with fewer and fewer of its words, for a line that has no place for all of them.
fn samples(before: &str) -> Vec<String> {
    let counts = (1..=WORDS.len()).rev();
    counts
        .map(|n| format!("{before}{}", WORDS[..n].join(", ")))
        .collect()
}

/// Letters of one font and size.
struct Letters {
    font: Option<String>,
    scale: Option<u8>,
    height_mm: Option<f64>,
    size_pt: Option<u8>,
    /// How far it is from a letter to the next one, in dots.
    across: f64,
    /// How high a line is.
    down: u32,
}

/// The printer's own, the larger first. A dot of 600 dpi is a third of one of 203.
fn letters(language: LabelLanguage, dpi: u16) -> Vec<Letters> {
    match language {
        LabelLanguage::Tspl => {
            let fonts = match dpi {
                600 => [("2", 3), ("1", 3)],
                300 => [("1", 2), ("2", 1)],
                _ => [("2", 1), ("1", 1)],
            };
            let own = fonts.map(|(font, times)| {
                let (across, down) = if font == "2" { (12, 20) } else { (8, 12) };
                Letters {
                    font: Some(font.to_string()),
                    scale: Some(times),
                    height_mm: None,
                    size_pt: None,
                    across: f64::from(across * u32::from(times)),
                    down: down * u32::from(times),
                }
            });
            own.into()
        }
        LabelLanguage::Zpl => {
            let own = [2.5, 2.0, 1.5].map(|mm| Letters {
                font: None,
                scale: None,
                height_mm: Some(mm),
                size_pt: None,
                across: f64::from(dots(mm, dpi)) * 0.6,
                down: dots(mm, dpi),
            });
            own.into()
        }
    }
}

/// A label that is filled from the top down, in dots.
struct Paper {
    dpi: u16,
    left: u32,
    right: u32,
    bottom: u32,
    /// Where the next item begins.
    y: u32,
    items: Vec<Shown>,
}

impl Paper {
    /// With the frame, a millimetre inside every edge, and a millimetre of white inside it.
    fn of((width_mm, height_mm): (f64, f64), dpi: u16) -> Paper {
        let (width, height) = (dots(width_mm, dpi), dots(height_mm, dpi));
        let edge = dots(1.0, dpi);
        let mut paper = Paper {
            dpi,
            left: 2 * edge,
            right: width - 2 * edge,
            bottom: height - 2 * edge,
            y: 2 * edge,
            items: Vec::new(),
        };
        let frame = LabelItem::Box {
            x_mm: paper.mm(edge),
            y_mm: paper.mm(edge),
            width_mm: paper.mm(width - 2 * edge),
            height_mm: paper.mm(height - 2 * edge),
            thickness_mm: None,
        };
        paper.items.push((None, frame));
        paper
    }

    /// Dots in millimetres, which come to the same dots again.
    fn mm(&self, dots: u32) -> f64 {
        f64::from(dots) * 25.4 / f64::from(self.dpi)
    }

    /// The first of `texts` that fits, in the first of `letters` it fits in.
    fn line(
        &mut self,
        page: Option<LabelCodePage>,
        letters: &[Letters],
        texts: &[String],
    ) -> Option<()> {
        let every = texts
            .iter()
            .flat_map(|text| letters.iter().map(move |l| (text, l)));
        let place = f64::from(self.right.checked_sub(self.left)?);
        let (text, of) = every
            .filter(|(_, l)| self.y + l.down <= self.bottom)
            .find(|(text, l)| text.chars().count() as f64 * l.across <= place)?;
        self.put(page, None, of, text);
        Some(())
    }

    /// The next line.
    fn put(
        &mut self,
        page: Option<LabelCodePage>,
        render: Option<TextRender>,
        letters: &Letters,
        text: &str,
    ) {
        let line = LabelItem::Text {
            x_mm: self.mm(self.left),
            y_mm: self.mm(self.y),
            text: Some(text.to_string()),
            field: None,
            render,
            font: letters.font.clone(),
            scale_x: letters.scale,
            scale_y: letters.scale,
            height_mm: letters.height_mm,
            size_pt: letters.size_pt,
            width_mm: None,
            lines: None,
            align: None,
            overflow: None,
            rotate: None,
        };
        self.items.push((page, line));
        self.y += letters.down + dots(0.5, self.dpi);
    }

    /// The line the service draws, if one of its samples fits.
    fn drawn(&mut self) {
        let em = points(POINTS, self.dpi);
        let place = self.right.saturating_sub(self.left);
        for text in samples("служба: ") {
            let Ok(line) = drawn::lay_out(&drawn::sans(), &text, em, None) else {
                continue;
            };
            if line.width <= place && self.y + line.height <= self.bottom {
                let letters = Letters {
                    font: Some(drawn::SANS.to_string()),
                    scale: None,
                    height_mm: None,
                    size_pt: Some(POINTS),
                    across: 0.0,
                    down: line.height,
                };
                return self.put(None, Some(TextRender::Service), &letters, &text);
            }
        }
    }

    /// All after the first line; `None` where something did not fit.
    fn rest(&mut self, language: LabelLanguage, own: &[Letters], fonts: &[String]) -> Option<()> {
        self.line(None, own, &samples(""))?;
        if language == LabelLanguage::Tspl {
            for (page, name) in PAGES {
                self.line(Some(*page), own, &samples(&format!("{name} ")))?;
            }
        }
        self.drawn();
        for font in fonts {
            let high = f64::from(points(POINTS, self.dpi));
            let loaded = Letters {
                font: Some(font.clone()),
                scale: None,
                height_mm: None,
                size_pt: Some(POINTS),
                across: high * 0.7,
                // The lines of many fonts are a quarter higher than their points.
                down: (high * 1.25).ceil() as u32,
            };
            self.line(None, &[loaded], &samples(""))?;
        }
        self.codes(language)
    }

    /// The three codes, beside one another or one under another, with white round each of them.
    fn codes(&mut self, language: LabelLanguage) -> Option<()> {
        // About a quarter of a millimetre, and half a one.
        let (module, cell) = match self.dpi {
            600 => (6, 10),
            300 => (3, 6),
            _ => (2, 4),
        };
        let square = |cells: u32| cells * u32::from(cell);
        // A printer that speaks ZPL draws a QR code by 10 dots lower than it is told.
        let lower = match language {
            LabelLanguage::Tspl => 0,
            LabelLanguage::Zpl => 10,
        };
        // Eight letters, none of them packed: 11 modules each, as the start and the sum, and 13 at the
        // end. The two codes of a word are of the smallest kind but one, and of the smallest.
        let sizes = [
            ((11 * 10 + 13) * u32::from(module), dots(8.0, self.dpi)),
            (square(12), square(12)),
            (square(21), square(21) + lower),
        ];
        let (edge, gap) = (dots(1.0, self.dpi), dots(2.0, self.dpi));
        let widths: u32 = sizes.iter().map(|(width, _)| width).sum();
        let beside = self.left + 2 * edge + widths + 2 * gap <= self.right;
        let (mut x, mut y) = (self.left + edge, self.y + edge);
        for (n, (width, height)) in sizes.into_iter().enumerate() {
            if x + width + edge > self.right || y + height + edge > self.bottom {
                return None;
            }
            let (x_mm, y_mm) = (self.mm(x), self.mm(y));
            let code = match n {
                0 => LabelItem::Barcode {
                    x_mm,
                    y_mm,
                    symbology: Symbology::Code128,
                    data: Some("TEST-128".to_string()),
                    field: None,
                    height_mm: Some(8.0),
                    // How high the letters under it are only the printer knows.
                    text: Some(BarcodeText::None),
                    module: Some(module),
                    rotate: None,
                },
                1 => LabelItem::Datamatrix {
                    x_mm,
                    y_mm,
                    data: Some("TEST".to_string()),
                    field: None,
                    module: Some(cell),
                    rotate: None,
                },
                _ => LabelItem::Qr {
                    x_mm,
                    y_mm,
                    data: Some("TEST".to_string()),
                    field: None,
                    cell: Some(cell),
                    ecc: None,
                    rotate: None,
                },
            };
            self.items.push((None, code));
            if beside {
                x += width + gap;
            } else {
                y += height + gap;
            }
        }
        Some(())
    }
}
