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

use print_contract::v2::label::{AfterPrint, Media, PrintMode, Symbology, GS};
use print_contract::Align;

use crate::label::{datamatrix, Block, Page, Piece, Placed, Sheet, What, PDF417_LEVEL};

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
        Symbology::Code128
        | Symbology::Code39
        | Symbology::Itf
        | Symbology::Code93
        | Symbology::Itf14
        | Symbology::Gs1128 => 1..=10,
    }
}

/// How high a line of `font` is, in dots: the printer's own fonts, and those measured in points. What a
/// loaded font of another kind is, only the printer knows.
pub(crate) fn line(font: &str, scale: u8, dpi: u16) -> Option<u32> {
    let scale = u32::from(scale);
    let dots = match font {
        "1" => 12,
        "2" => 20,
        "3" => 24,
        "4" => 32,
        "5" => 48,
        "6" => 19,
        "7" => 27,
        "8" => 25,
        _ if font == "0" || font.to_ascii_uppercase().ends_with(".TTF") => {
            return Some((scale * u32::from(dpi)).div_ceil(72))
        }
        _ => return None,
    };
    Some(dots * scale)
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
    head += match sheet.print_mode {
        Some(PrintMode::DirectThermal) => "SET RIBBON OFF\r\n",
        Some(PrintMode::ThermalTransfer) => "SET RIBBON ON\r\n",
        None => "",
    };
    // The printer keeps each of them switched on, and another one would go on too.
    head += &match sheet.after_print {
        Some(AfterPrint::Tear) => "SET CUTTER OFF\r\nSET PEEL OFF\r\nSET TEAR ON\r\n".to_string(),
        Some(AfterPrint::Peel) => "SET CUTTER OFF\r\nSET PEEL ON\r\n".to_string(),
        Some(AfterPrint::Cut) => {
            let every = sheet.cut_every.unwrap_or(1);
            format!("SET PEEL OFF\r\nSET CUTTER {every}\r\n")
        }
        None => String::new(),
    };
    if let Some(n) = sheet.direction {
        head += &format!("DIRECTION {n}\r\n");
    }
    if let Some((x, y)) = sheet.offset {
        // The manual gives a reference point no sign, and `SHIFT` one inch either way.
        let (right, down) = (x.max(0), y.max(0));
        let (left, up) = (x.min(0), y.min(0));
        head += &format!("REFERENCE {right},{down}\r\nSHIFT {left},{up}\r\n");
    }
    head += "CLS\r\n";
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

/// GS1 data for a Code 128 whose sets are switched by hand (`128M`): the one way the manual has to put
/// FNC1 (`!102`) into it. Digits go in pairs (set C, `!105` at the start, `!099` later), the rest in
/// set B (`!100`). It begins with two digits, and `!` is not in it.
fn gs1_128(data: &str) -> String {
    let mut out = String::from("!105!102");
    let (mut pairs, mut rest) = (true, data);
    while let Some(c) = rest.chars().next() {
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        let taken = match (pairs, digits) {
            _ if c == GS => {
                out += "!102";
                1
            }
            (true, 2..) => {
                out += &rest[..2];
                2
            }
            (true, _) => {
                out += "!100";
                pairs = false;
                0
            }
            // Shorter than this, going there and back takes more than it saves.
            (false, 4..) if digits % 2 == 0 => {
                out += "!099";
                pairs = true;
                0
            }
            (false, _) => {
                out.push(c);
                1
            }
        };
        rest = &rest[taken..];
    }
    out
}

fn command(item: &Placed, page: Page) -> Vec<Piece> {
    let Placed { x, y, rotate, what } = item;
    let line = match what {
        What::Text {
            text,
            font,
            scale: (across, down),
            block,
            ..
        } => {
            let text = quoted(text);
            let font = format!("\"{font}\",{rotate},{across},{down}");
            match block {
                None => format!("TEXT {x},{y},{font},{text}\r\n"),
                Some(block) => {
                    let Block { width, height, .. } = block;
                    let align = match block.align {
                        Align::Left => 1,
                        Align::Center => 2,
                        Align::Right => 3,
                    };
                    // No space between the lines but the font's own.
                    format!("BLOCK {x},{y},{width},{height},{font},0,{align},{text}\r\n")
                }
            }
        }
        What::Datamatrix {
            data,
            module,
            area: (width, height),
        } => {
            let turned = match rotate {
                0 => String::new(),
                degrees => format!("r{degrees},"),
            };
            let data = quoted(&datamatrix(data, '~'));
            format!("DMATRIX {x},{y},{width},{height},c126,x{module},{turned}{data}\r\n")
        }
        What::Pdf417 {
            data,
            module,
            height,
            width,
        } => {
            // It alone is turned the other way round.
            let turned = (360 - rotate) % 360;
            let data = quoted(data);
            format!("PDF417 {x},{y},{width},{height},{turned},E{PDF417_LEVEL},W{module},{data}\r\n")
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
                Symbology::Code93 => ("93", 3 * module),
                Symbology::Itf14 => ("ITF14", 3 * module),
                Symbology::Gs1128 => ("128M", *module),
            };
            let data = match symbology {
                Symbology::Gs1128 => quoted(&gs1_128(data)),
                _ => quoted(data),
            };
            let below = u8::from(*below);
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
