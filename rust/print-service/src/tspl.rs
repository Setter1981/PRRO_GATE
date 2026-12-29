//! A label in TSPL, the language of many label printers. The commands are as the language's programming
//! manual (TSPL/TSPL2, revision 3.0) has them; what it does not say is on the list "To check on paper"
//! in `docs/operations/print-service.md`.
//!
//! - A line is a command and ends with CR LF.
//! - A dot of `BITMAP` is **black when its bit is 0**, the opposite of ESC/POS: the manual's own
//!   example, an arrow, is drawn by the zeros.
//! - A double quote in a quoted text is `\["]`.
//! - `QRCODE` draws the old model 1 unless it is told `M2`: few telephones read that.

use std::ops::RangeInclusive;

use print_contract::v2::label::{Media, Symbology};

use crate::label::{Page, Piece, Placed, Sheet, What};

pub(crate) const DENSITY: RangeInclusive<u8> = 0..=15;

/// Inches per second; which of them a printer has, only it knows.
pub(crate) const SPEED: RangeInclusive<u8> = 1..=18;

/// The font of a text that names none: 12 by 20 dots.
pub(crate) const FONT: &str = "2";

pub(crate) const FONTS: &str =
    "1 to 32 letters, digits and signs, \"1\" to \"8\" or what a font was loaded under";

/// What the language's own signs in a quoted text begin with.
pub(crate) const SIGN: &str = "\\[";

pub(crate) fn is_font(name: &str) -> bool {
    let plain = |c: char| ('!'..='~').contains(&c) && c != '"' && c != '\\';
    (1..=32).contains(&name.len()) && name.chars().all(plain)
}

/// How wide the narrow bar may be.
pub(crate) fn modules(symbology: Symbology) -> RangeInclusive<u8> {
    match symbology {
        Symbology::Ean13 | Symbology::Ean8 | Symbology::Upca => 1..=8,
        Symbology::Code128 | Symbology::Code39 | Symbology::Itf => 1..=10,
    }
}

pub(crate) fn commands(sheet: &Sheet) -> Vec<Piece> {
    let (width, height) = sheet.size;
    let mut head = format!("SIZE {width} mm,{height} mm\r\n");
    let gap = sheet.gap;
    head += &match sheet.media {
        Media::Gap => format!("GAP {gap} mm,0 mm\r\n"),
        Media::BlackMark => format!("BLINE {gap} mm,0 mm\r\n"),
        Media::Continuous => "GAP 0,0\r\n".to_string(),
    };
    head += "DIRECTION 1\r\nCLS\r\n";
    let page = match sheet.page {
        Page::Single(page) => page.name().trim_start_matches("cp"),
        Page::Utf8 => "UTF-8",
    };
    head += &format!("CODEPAGE {page}\r\n");
    if let Some(n) = sheet.density {
        head += &format!("DENSITY {n}\r\n");
    }
    if let Some(n) = sheet.speed {
        head += &format!("SPEED {n}\r\n");
    }
    let mut pieces = vec![Piece::Commands(head.into_bytes())];
    for item in &sheet.items {
        pieces.extend(command(item, sheet.page));
    }
    let tail = format!("PRINT 1,{}\r\n", sheet.copies);
    pieces.push(Piece::Commands(tail.into_bytes()));
    pieces
}

/// `text` in quotes.
fn quoted(text: &str) -> String {
    format!("\"{}\"", text.replace('"', "\\[\"]"))
}

fn command(item: &Placed, page: Page) -> Vec<Piece> {
    let Placed { x, y, rotate, what } = item;
    let line = match what {
        What::Text {
            text, font, scale, ..
        } => {
            let (across, down) = scale;
            let text = quoted(text);
            format!("TEXT {x},{y},\"{font}\",{rotate},{across},{down},{text}\r\n")
        }
        What::Barcode {
            symbology,
            data,
            height,
            below,
            module,
        } => {
            // Bars of two widths: the wide one is three times the narrow one.
            let (code, wide) = match symbology {
                Symbology::Code128 => ("128", *module),
                Symbology::Code39 => ("39", 3 * module),
                Symbology::Ean13 => ("EAN13", *module),
                Symbology::Ean8 => ("EAN8", *module),
                Symbology::Upca => ("UPCA", *module),
                Symbology::Itf => ("25", 3 * module),
            };
            let (below, data) = (u8::from(*below), quoted(data));
            format!(
                "BARCODE {x},{y},\"{code}\",{height},{below},{rotate},{module},{wide},{data}\r\n"
            )
        }
        What::Qr { data, cell, ecc } => {
            // Said to be bytes, when they are not all ASCII: left to itself (`A`) the printer may take
            // two bytes of a Cyrillic text for a Japanese character.
            let (mode, bytes) = if data.is_ascii() {
                ("A", String::new())
            } else {
                ("M", format!("B{:04}", data.len()))
            };
            let content = quoted(&format!("{bytes}{data}"));
            let line = format!("QRCODE {x},{y},{ecc:?},{cell},{mode},{rotate},M2,{content}\r\n");
            // What a telephone reads is UTF-8, whatever the page of the texts is.
            return vec![Piece::Commands(line.into_bytes())];
        }
        What::Image {
            across, rows, dots, ..
        } => {
            let white_is_one = dots.iter().map(|byte| !byte).collect();
            let head = format!("BITMAP {x},{y},{across},{rows},0,");
            return vec![
                Piece::Commands(head.into_bytes()),
                Piece::Dots(white_is_one),
                Piece::Commands(b"\r\n".to_vec()),
            ];
        }
        What::Line { width, height } => format!("BAR {x},{y},{width},{height}\r\n"),
        What::Box {
            width,
            height,
            thickness,
        } => {
            // The last dot across and down, not the size.
            let (right, bottom) = (x + width - 1, y + height - 1);
            format!("BOX {x},{y},{right},{bottom},{thickness}\r\n")
        }
    };
    vec![Piece::Commands(page.encode(&line))]
}
