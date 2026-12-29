//! A label in ZPL II, the other language label printers speak. The commands are as the language's
//! programming guide has them; what it does not say is on the list "To check on paper" in
//! `docs/operations/print-service.md`.
//!
//! - The texts are UTF-8 (`^CI28`).
//! - `^` and `~` begin commands wherever they are: in a field they are written by their numbers, after
//!   `^FH` (`_5E`, `_7E`), and so is the `_` of such a field.
//! - A dot of `^GF` is black when its bit is 1.

use std::ops::RangeInclusive;

use print_contract::v2::label::{AfterPrint, FontMemory, Media, PrintMode, Symbology};
use print_contract::Align;

use crate::label::{
    check_digit, datamatrix, gs1_parts, Gs1, Piece, Placed, Sheet, What, PDF417_LEVEL,
};
use crate::label_font::{is_font_name, is_truetype};

pub(crate) const DENSITY: RangeInclusive<u8> = 0..=30;

/// Inches per second; which of them a printer has, only it knows.
pub(crate) const SPEED: RangeInclusive<u8> = 1..=14;

/// The font of a text that names none: the one that is drawn at any size.
pub(crate) const FONT: &str = "0";

pub(crate) const FONTS: &str =
    "one character, A to Z or 0 to 9, or a TrueType font with its memory, \"E:NAME.TTF\"";

/// The dots of a letter's height, and of its width, at scale 1.
const LETTER: u32 = 20;

/// The most bytes of one `^GF`.
const GRAPHIC: u32 = 99_999;

pub(crate) fn is_font(name: &str) -> bool {
    let one = |c: char| c.is_ascii_uppercase() || c.is_ascii_digit();
    match name.split_once(':') {
        Some((drive, name)) => ["E", "R", "B"].contains(&drive) && is_font_name(name),
        None => name.len() == 1 && name.chars().all(one),
    }
}

/// The drive of the flash memory, or of the ram.
fn drive(memory: FontMemory) -> &'static str {
    match memory {
        FontMemory::Flash => "E:",
        FontMemory::Ram => "R:",
    }
}

/// What comes before the `size` bytes of a font's file: a TrueType font (`T`) as it is (`B`, binary). The
/// guide prefers it to `~DU`, which takes hexadecimal digits of a font converted by a program of its
/// maker's; the name is written as in the guide's example, with its ending.
pub(crate) fn load_font(name: &str, place: FontMemory, size: usize) -> String {
    format!("~DY{}{name},B,T,{size},,", drive(place))
}

pub(crate) fn delete_font(name: &str, place: FontMemory) -> String {
    format!("^XA^ID{}{name}^FS^XZ", drive(place))
}

/// What comes before the items. A batch has it before each of its labels: `^XA` to `^XZ` is one label
/// with all that is said of it, and what the printer keeps of it for the next one the guide does not say
/// of every command.
pub(crate) fn head(sheet: &Sheet) -> String {
    let (width, height) = sheet.size_dots;
    let media = match sheet.media {
        Media::Gap => "Y",
        Media::BlackMark => "M",
        Media::Continuous => "N",
    };
    let mut head = format!("^XA\n^CI28\n^PW{width}\n^LL{height}\n^MN{media}\n");
    head += match sheet.print_mode {
        Some(PrintMode::DirectThermal) => "^MTD\n",
        Some(PrintMode::ThermalTransfer) => "^MTT\n",
        None => "",
    };
    head += match sheet.after_print {
        Some(AfterPrint::Tear) => "^MMT\n",
        Some(AfterPrint::Peel) => "^MMP\n",
        Some(AfterPrint::Cut) => "^MMC\n",
        None => "",
    };
    head += match sheet.direction {
        Some(0) => "^PON\n",
        Some(_) => "^POI\n",
        None => "",
    };
    if let Some((x, y)) = sheet.offset {
        // `^LH` has no sign, `^LS` counts to the left, and `^LT` is up when it is negative.
        let (right, down) = (x.max(0), y.max(0));
        let (left, up) = (-x.min(0), y.min(0));
        head += &format!("^LH{right},{down}\n^LS{left}\n^LT{up}\n");
    }
    if let Some(n) = sheet.density {
        head += &format!("~SD{n:02}\n");
    }
    if let Some(n) = sheet.speed {
        head += &format!("^PR{n}\n");
    }
    head
}

/// What comes after the items.
pub(crate) fn print(sheet: &Sheet, copies: u16) -> String {
    let cut = match sheet.cut_every {
        // `Y`: cut, and do not wait for a person.
        Some(every) => format!(",{every},0,Y"),
        None => String::new(),
    };
    format!("^PQ{copies}{cut}\n^XZ")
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

/// The data of a Code 128: in the code's own table (its set B, in which it begins) these three are called
/// by other signs.
fn code_128(data: &str) -> String {
    data.chars().fold(String::new(), |out, c| match c {
        '>' => out + ">0",
        '^' => out + "><",
        '~' => out + ">=",
        c => out + c.encode_utf8(&mut [0; 4]),
    })
}

/// GS1 data for a Code 128 with the signs of the guide's table of invocation codes. The sets are named
/// here and not left to the printer (`^BC` with the mode `N`): of its automatic mode the guide has one
/// example with these signs, and does not say that it keeps to them.
fn gs1_128(data: &str) -> String {
    let parts = gs1_parts(data).into_iter().map(|part| match part {
        Gs1::Fnc1 => ">8".to_string(),
        Gs1::SetB => ">6".to_string(),
        Gs1::SetC => ">5".to_string(),
        Gs1::Data(data) => code_128(data),
    });
    // Set C at the start.
    ">;".to_string() + &parts.collect::<String>()
}

/// A text or data in which `\` begins a sign (`\&`, a new line): it is written twice.
fn backslashes(data: &str) -> String {
    data.replace('\\', "\\\\")
}

/// The dots of a letter's height, and of its width, at so many times.
pub(crate) fn letter(times: u8) -> u32 {
    LETTER * u32::from(times)
}

/// By how many dots a label may be moved up.
pub(crate) fn most_up(dpi: u16) -> i32 {
    if dpi == 600 {
        240
    } else {
        120
    }
}

fn turned(degrees: u16) -> char {
    match degrees {
        90 => 'R',
        180 => 'I',
        270 => 'B',
        _ => 'N',
    }
}

pub(crate) fn command(item: &Placed) -> Vec<Piece> {
    let Placed { x, y, rotate, what } = item;
    let (at, turn) = (format!("^FO{x},{y}"), turned(*rotate));
    let line = match what {
        What::Text {
            text,
            font,
            scale: (across, down),
            height,
            block,
        } => {
            let (height, width) = match height {
                Some(height) => (*height, *height),
                None => (letter(*down), letter(*across)),
            };
            let text = match block {
                None => field(text),
                Some(block) => {
                    let align = match block.align {
                        Align::Left => 'L',
                        Align::Center => 'C',
                        Align::Right => 'R',
                    };
                    let (width, lines) = (block.width, block.lines);
                    let text = field(&backslashes(text));
                    format!("^FB{width},{lines},0,{align}{text}")
                }
            };
            if is_truetype(font) {
                format!("{at}^A@{turn},{height},{width},{font}{text}\n")
            } else {
                format!("{at}^A{font}{turn},{height},{width}{text}\n")
            }
        }
        What::Datamatrix { data, module, .. } => {
            // The sign is named: what it is without that depends on the age of the printer.
            let data = field(&datamatrix(data, '_'));
            format!("{at}^BX{turn},{module},200,,,,_{data}\n")
        }
        What::Pdf417 {
            data,
            module,
            height,
            ..
        } => {
            // The height of `^BY` is the whole code's when a row's is not said.
            let data = field(&backslashes(data));
            format!("{at}^BY{module},3,{height}^B7{turn},,{PDF417_LEVEL}{data}\n")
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
                Symbology::Code128 | Symbology::Gs1128 => format!("^BC{turn},{h},{below},N,N"),
                Symbology::Code39 => format!("^B3{turn},N,{h},{below},N"),
                Symbology::Ean13 => format!("^BE{turn},{h},{below},N"),
                Symbology::Ean8 => format!("^B8{turn},{h},{below},N"),
                Symbology::Upca => format!("^BU{turn},{h},{below},N,Y"),
                Symbology::Itf | Symbology::Itf14 => format!("^B2{turn},{h},{below},N,N"),
                Symbology::Code93 => format!("^BA{turn},{h},{below},N,N"),
            };
            let data = match symbology {
                Symbology::Code128 => format!("^FD{}^FS", code_128(data)),
                Symbology::Gs1128 => format!("^FD{}^FS", gs1_128(data)),
                Symbology::Itf14 => field(&format!("{data}{}", check_digit(data))),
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
            Piece::Data(hex.into_bytes()),
            Piece::Commands(b"^FS\n".to_vec()),
        ]);
    }
    pieces
}
