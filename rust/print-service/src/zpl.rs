//! A label in ZPL II, the other language label printers speak. The commands are as the language's
//! programming guide has them; what it does not say is on the list "To check on paper" in
//! `docs/operations/print-service.md`.
//!
//! - The texts are UTF-8 (`^CI28`).
//! - `^` and `~` begin commands wherever they are: in a field they are written by their numbers, after
//!   `^FH` (`_5E`, `_7E`), and so is the `_` of such a field.
//! - A dot of `^GF` is black when its bit is 1.

use std::ops::RangeInclusive;

use print_contract::v2::label::{Media, Symbology};

use crate::label::{Piece, Placed, Sheet, What};

pub(crate) const DENSITY: RangeInclusive<u8> = 0..=30;

/// Inches per second; which of them a printer has, only it knows.
pub(crate) const SPEED: RangeInclusive<u8> = 1..=14;

/// The font of a text that names none: the one that is drawn at any size.
pub(crate) const FONT: &str = "0";

pub(crate) const FONTS: &str = "one character, A to Z or 0 to 9";

/// The dots of a letter's height, and of its width, at scale 1.
const LETTER: u32 = 20;

/// The most bytes of one `^GF`.
const GRAPHIC: u32 = 99_999;

pub(crate) fn is_font(name: &str) -> bool {
    let one = |c: char| c.is_ascii_uppercase() || c.is_ascii_digit();
    name.len() == 1 && name.chars().all(one)
}

pub(crate) fn commands(sheet: &Sheet) -> Vec<Piece> {
    let (width, height) = sheet.size_dots;
    let media = match sheet.media {
        Media::Gap => "Y",
        Media::BlackMark => "M",
        Media::Continuous => "N",
    };
    let mut head = format!("^XA\n^CI28\n^PW{width}\n^LL{height}\n^MN{media}\n");
    if let Some(n) = sheet.density {
        head += &format!("~SD{n:02}\n");
    }
    if let Some(n) = sheet.speed {
        head += &format!("^PR{n}\n");
    }
    let mut pieces = vec![Piece::Commands(head.into_bytes())];
    for item in &sheet.items {
        pieces.extend(command(item));
    }
    let tail = format!("^PQ{}\n^XZ", sheet.copies);
    pieces.push(Piece::Commands(tail.into_bytes()));
    pieces
}

/// The data of a field. `^FH` is there only when something is written by its number.
fn field(data: &str) -> String {
    let by_number = |c: char| c == '^' || c == '~' || c.is_control();
    if !data.contains(by_number) {
        return format!("^FD{data}^FS");
    }
    let mut out = String::from("^FH^FD");
    for c in data.chars() {
        if by_number(c) || c == '_' {
            // All of them are one byte: a control character beyond ASCII comes to no field.
            out += &format!("_{:02X}", u32::from(c));
        } else {
            out.push(c);
        }
    }
    out + "^FS"
}

/// The data of a Code 128: in the code's own table (its set B) these three are called by other signs.
fn code_128(data: &str) -> String {
    data.chars().fold(String::new(), |out, c| match c {
        '>' => out + ">0",
        '^' => out + "><",
        '~' => out + ">=",
        c => out + c.encode_utf8(&mut [0; 4]),
    })
}

fn turned(degrees: u16) -> char {
    match degrees {
        90 => 'R',
        180 => 'I',
        270 => 'B',
        _ => 'N',
    }
}

fn command(item: &Placed) -> Vec<Piece> {
    let Placed { x, y, rotate, what } = item;
    let (at, turn) = (format!("^FO{x},{y}"), turned(*rotate));
    let line = match what {
        What::Text {
            text,
            font,
            scale: (across, down),
            height,
        } => {
            let scaled = |times: u8| LETTER * u32::from(times);
            let (height, width) = match height {
                Some(height) => (*height, *height),
                None => (scaled(*down), scaled(*across)),
            };
            let text = field(text);
            format!("{at}^A{font}{turn},{height},{width}{text}\n")
        }
        What::Barcode {
            symbology,
            data,
            height: h,
            below,
            module,
        } => {
            let below = if *below { 'Y' } else { 'N' };
            // The data under the bars or not; and never above them.
            let code = match symbology {
                Symbology::Code128 => format!("^BC{turn},{h},{below},N,N"),
                Symbology::Code39 => format!("^B3{turn},N,{h},{below},N"),
                Symbology::Ean13 => format!("^BE{turn},{h},{below},N"),
                Symbology::Ean8 => format!("^B8{turn},{h},{below},N"),
                Symbology::Upca => format!("^BU{turn},{h},{below},N,Y"),
                Symbology::Itf => format!("^B2{turn},{h},{below},N,N"),
            };
            let data = match symbology {
                Symbology::Code128 => format!("^FD{}^FS", code_128(data)),
                _ => field(data),
            };
            // Of the bars of two widths the wide one is three times the narrow one.
            format!("{at}^BY{module},3{code}{data}\n")
        }
        What::Qr { data, cell, ecc } => {
            // Said to be bytes, when they are not all ASCII: left to itself (`A`) the printer takes
            // them for a Japanese text.
            let input = if data.is_ascii() {
                "A,".to_string()
            } else {
                format!("M,B{:04}", data.len())
            };
            let data = field(&format!("{ecc:?}{input}{data}"));
            format!("{at}^BQN,2,{cell}{data}\n")
        }
        What::Image {
            across, rows, dots, ..
        } => return graphics((*x, *y), *across, *rows, dots),
        What::Line { width, height } => {
            // As thick as it is thin: filled.
            let thickness = width.min(height);
            format!("{at}^GB{width},{height},{thickness}^FS\n")
        }
        What::Box {
            width,
            height,
            thickness,
        } => format!("{at}^GB{width},{height},{thickness}^FS\n"),
    };
    vec![Piece::Commands(line.into_bytes())]
}

/// A picture, in as many `^GF` one under another as its size needs.
fn graphics((x, y): (u32, u32), across: u32, rows: u32, dots: &[u8]) -> Vec<Piece> {
    let rows_each = (GRAPHIC / across.max(1)).max(1);
    let mut pieces = Vec::new();
    for from in (0..rows).step_by(rows_each as usize) {
        let to = (from + rows_each).min(rows);
        let band = &dots[(from * across) as usize..(to * across) as usize];
        let (y, n) = (y + from, band.len());
        let head = format!("^FO{x},{y}^GFA,{n},{n},{across},");
        let hex: String = band.iter().map(|byte| format!("{byte:02X}")).collect();
        pieces.extend([
            Piece::Commands(head.into_bytes()),
            Piece::Dots(hex.into_bytes()),
            Piece::Commands(b"^FS\n".to_vec()),
        ]);
    }
    pieces
}
