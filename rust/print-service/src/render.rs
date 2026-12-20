//! Laying a job out for one printer and turning it into ESC/POS bytes.
//!
//! This happens when the service ACCEPTS a job, so what the printer cannot print is refused
//! before anything is queued: a character outside the printer's code page, a QR on a printer
//! without QR, an invalid item. `cut` and `drawer` on a printer without them are skipped and
//! reported. The queue holds the bytes this module returns.
//!
//! Layout is in characters (every letter is one character; the code pages are single-byte):
//! `text` is word-wrapped to the line (half the line for double width), `pair` puts its parts
//! at the two edges, `rule` fills the line.

use crate::caps::Capabilities;
use print_contract::{reason, Align, Cut, Item, Method, Qr, Size, SkippedItem, MAX_QR_DATA_BYTES};

/// The ESC/POS commands the service emits.
///
/// Init, code page, alignment, print mode, feed and the drawer pulse are the same bytes as the
/// workspace's `prro_escpos` profiles (`assets/tm-t88ii.xml`: `Init` 1B40, `CodePage` 1B74nn,
/// `Left`/`Center`/`Right` 1B61nn, `FONTDEFAULT`/`FONTBOLD`/`FONTDBLHEIGHT`/`FONTDBLWIDTH`
/// 1B21nn, `FeedingThePaperByNLines` 1B64nn, `ExtSignal` 1B70005000). They are copied here, not
/// taken through that crate: this service is a general product with no gateway names in it,
/// and the dozen bytes are clearer as constants than through a profile lookup. The cut and the
/// QR differ from (or are missing in) those profiles — see [`cut`] and [`qr`].
pub mod esc {
    use print_contract::{Align, Cut, Size};

    /// `ESC @` — reset the printer to its defaults.
    pub const INIT: [u8; 2] = [0x1B, 0x40];
    /// Line feed: prints the line.
    pub const LF: u8 = 0x0A;
    /// `ESC p 0 80 0` — a pulse on drawer pin 2: 160 ms on (`t2 < t1`: the off time is `t1`).
    pub const DRAWER: [u8; 5] = [0x1B, 0x70, 0x00, 0x50, 0x00];

    /// `ESC t n` — select the character code table.
    pub fn code_page(n: u8) -> [u8; 3] {
        [0x1B, 0x74, n]
    }

    /// `ESC a n` — justification (applies from the start of the next line).
    pub fn align(a: Align) -> [u8; 3] {
        let n = match a {
            Align::Left => 0,
            Align::Center => 1,
            Align::Right => 2,
        };
        [0x1B, 0x61, n]
    }

    /// `ESC ! n` — print mode: bit 3 emphasized (bold), bit 4 double height, bit 5 double
    /// width; font A.
    pub fn mode(bold: bool, size: Size) -> [u8; 3] {
        let mut n = if bold { 0x08 } else { 0x00 };
        n |= match size {
            Size::Normal => 0x00,
            Size::DoubleHeight => 0x10,
            Size::DoubleWidth => 0x20,
            Size::Double => 0x30,
        };
        [0x1B, 0x21, n]
    }

    /// `ESC d n` — print and feed `n` lines.
    pub fn feed(n: u8) -> [u8; 3] {
        [0x1B, 0x64, n]
    }

    /// `GS V 66 0` (partial) / `GS V 65 0` (full): function B — the printer first feeds the
    /// paper to its cutting position, then cuts, so the last printed line is not left under
    /// the cutter. (`prro_escpos` emits `GS V 1`, function A: a cut where the paper is, which
    /// leaves the job's last lines inside the printer; its fallback `1D 56 00 01` adds a
    /// stray byte.) `None` for a printer without a cutter.
    pub fn cut(kind: Cut) -> Option<[u8; 4]> {
        match kind {
            Cut::None => None,
            Cut::Partial => Some([0x1D, 0x56, 0x42, 0x00]),
            Cut::Full => Some([0x1D, 0x56, 0x41, 0x00]),
        }
    }

    /// A QR code with the printer's own QR engine (`GS ( k`, Epson's function codes 165, 167,
    /// 169, 180, 181): model 2, module size `size` dots, error correction M, store `data`,
    /// print. None of the workspace's three printer profiles has these commands; they are
    /// Epson's ESC/POS reference.
    pub fn qr(data: &[u8], size: u8) -> Vec<u8> {
        let mut v = Vec::with_capacity(data.len() + 40);
        v.extend_from_slice(&[0x1D, 0x28, 0x6B, 0x04, 0x00, 0x31, 0x41, 0x32, 0x00]);
        v.extend_from_slice(&[0x1D, 0x28, 0x6B, 0x03, 0x00, 0x31, 0x43, size]);
        v.extend_from_slice(&[0x1D, 0x28, 0x6B, 0x03, 0x00, 0x31, 0x45, 0x31]);
        let n = data.len() + 3;
        v.extend_from_slice(&[
            0x1D,
            0x28,
            0x6B,
            (n & 0xFF) as u8,
            (n >> 8) as u8,
            0x31,
            0x50,
            0x30,
        ]);
        v.extend_from_slice(data);
        v.extend_from_slice(&[0x1D, 0x28, 0x6B, 0x03, 0x00, 0x31, 0x51, 0x30]);
        v
    }
}

/// Why a job is refused at acceptance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub code: &'static str,
    pub text: String,
    pub item_index: Option<usize>,
    pub character: Option<char>,
}

impl Refusal {
    pub fn new(code: &'static str, text: impl Into<String>) -> Refusal {
        Refusal {
            code,
            text: text.into(),
            item_index: None,
            character: None,
        }
    }

    fn item(code: &'static str, index: usize, text: impl Into<String>) -> Refusal {
        Refusal {
            code,
            text: format!("item {index}: {}", text.into()),
            item_index: Some(index),
            character: None,
        }
    }
}

/// A job laid out for a printer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rendered {
    pub bytes: Vec<u8>,
    pub skipped: Vec<SkippedItem>,
}

/// QR module sizes `GS ( k` accepts.
const QR_SIZES: std::ops::RangeInclusive<u8> = 1..=16;

/// Lay `items` out for a printer with `caps`. Every job starts with `ESC @` and the printer's
/// code page.
pub fn render(items: &[Item], caps: &Capabilities) -> Result<Rendered, Refusal> {
    let mut out = Vec::with_capacity(256);
    out.extend_from_slice(&esc::INIT);
    out.extend_from_slice(&esc::code_page(caps.code_page_number));
    let mut skipped = Vec::new();
    let full = usize::from(caps.chars_per_line);
    for (index, item) in items.iter().enumerate() {
        match item {
            Item::Text {
                text,
                align,
                bold,
                size,
            } => {
                let width = match size {
                    Size::DoubleWidth | Size::Double => full / 2,
                    Size::Normal | Size::DoubleHeight => full,
                };
                out.extend_from_slice(&esc::align(*align));
                out.extend_from_slice(&esc::mode(*bold, *size));
                for line in text_lines(text, width) {
                    encode_into(&mut out, index, &line, caps)?;
                    out.push(esc::LF);
                }
            }
            Item::Pair { left, right, bold } => {
                out.extend_from_slice(&esc::align(Align::Left));
                out.extend_from_slice(&esc::mode(*bold, Size::Normal));
                for line in pair_lines(left, right, full) {
                    encode_into(&mut out, index, &line, caps)?;
                    out.push(esc::LF);
                }
            }
            Item::Rule { ch } => {
                let mut chars = ch.chars();
                let c = match (chars.next(), chars.next()) {
                    (Some(c), None) => c,
                    _ => {
                        return Err(Refusal::item(
                            reason::BAD_ITEM,
                            index,
                            format!("rule.ch must be exactly one character, got {ch:?}"),
                        ))
                    }
                };
                out.extend_from_slice(&esc::align(Align::Left));
                out.extend_from_slice(&esc::mode(false, Size::Normal));
                let line = c.to_string().repeat(full);
                encode_into(&mut out, index, &line, caps)?;
                out.push(esc::LF);
            }
            Item::Qr { data, size } => {
                if caps.qr == Qr::None {
                    return Err(Refusal::item(
                        reason::QR_NOT_SUPPORTED,
                        index,
                        "this printer has no QR (qr = none)",
                    ));
                }
                if data.is_empty() || data.len() > MAX_QR_DATA_BYTES {
                    return Err(Refusal::item(
                        reason::BAD_ITEM,
                        index,
                        format!(
                            "qr.data must be 1 to {MAX_QR_DATA_BYTES} bytes, got {}",
                            data.len()
                        ),
                    ));
                }
                let size = size.unwrap_or(caps.qr_size);
                if !QR_SIZES.contains(&size) {
                    return Err(Refusal::item(
                        reason::BAD_ITEM,
                        index,
                        format!("qr.size must be 1 to 16, got {size}"),
                    ));
                }
                out.extend_from_slice(&esc::align(Align::Center));
                out.extend_from_slice(&esc::qr(data.as_bytes(), size));
                out.extend_from_slice(&esc::align(Align::Left));
            }
            Item::Feed { lines } => out.extend_from_slice(&esc::feed(*lines)),
            Item::Cut {} => match esc::cut(caps.cut) {
                Some(bytes) => out.extend_from_slice(&bytes),
                None => skipped.push(SkippedItem {
                    index,
                    kind: "cut".into(),
                }),
            },
            Item::Drawer {} => {
                if caps.drawer {
                    out.extend_from_slice(&esc::DRAWER);
                } else {
                    skipped.push(SkippedItem {
                        index,
                        kind: "drawer".into(),
                    });
                }
            }
        }
    }
    Ok(Rendered {
        bytes: out,
        skipped,
    })
}

/// Encode one laid-out line; the first character the code page cannot print refuses the job.
fn encode_into(
    out: &mut Vec<u8>,
    index: usize,
    line: &str,
    caps: &Capabilities,
) -> Result<(), Refusal> {
    for c in line.chars() {
        match caps.code_page.encode(c) {
            Some(b) => out.push(b),
            None => {
                let what = if c.is_control() {
                    format!("U+{:04X} (a control character)", u32::from(c))
                } else {
                    format!("'{c}' (U+{:04X})", u32::from(c))
                };
                let mut r = Refusal::item(
                    reason::CHAR_NOT_IN_CODE_PAGE,
                    index,
                    format!(
                        "{what} cannot be printed in code page {}",
                        caps.code_page.name()
                    ),
                );
                r.character = Some(c);
                return Err(r);
            }
        }
    }
    Ok(())
}

fn char_len(s: &str) -> usize {
    s.chars().count()
}

/// Word-wrap `text` to `width` characters. A text that fits is kept as it is; otherwise it
/// breaks at spaces, and a word longer than the line is cut into line-long pieces. Never empty;
/// no piece is longer than `width` (a `width` of 0 is taken as 1).
pub fn wrap(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    if char_len(text) <= width {
        return vec![text.to_string()];
    }
    let mut lines: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut cur_len = 0usize;
    for word in text.split(' ').filter(|w| !w.is_empty()) {
        let wlen = char_len(word);
        if wlen > width {
            if cur_len > 0 {
                lines.push(std::mem::take(&mut cur));
            }
            let chars: Vec<char> = word.chars().collect();
            let mut pieces: Vec<String> = chars.chunks(width).map(|c| c.iter().collect()).collect();
            // The last piece stays open: the next word may still fit after it.
            cur = pieces.pop().unwrap_or_default();
            cur_len = char_len(&cur);
            lines.extend(pieces);
        } else if cur_len == 0 {
            cur = word.to_string();
            cur_len = wlen;
        } else if cur_len + 1 + wlen <= width {
            cur.push(' ');
            cur.push_str(word);
            cur_len += 1 + wlen;
        } else {
            lines.push(std::mem::replace(&mut cur, word.to_string()));
            cur_len = wlen;
        }
    }
    if cur_len > 0 || lines.is_empty() {
        lines.push(cur);
    }
    lines
}

/// The lines of a `text` item: `"\n"` starts a new line, each line is wrapped to `width`.
pub fn text_lines(text: &str, width: usize) -> Vec<String> {
    text.split('\n').flat_map(|p| wrap(p, width)).collect()
}

/// The lines of a `pair` item at `width`: `left` at the left edge, `right` at the right edge of
/// the same line, at least one space between. A `left` that does not fit wraps and `right`
/// stays on the last line (that line is wrapped narrower when needed). Only when `right` is too
/// long to share a line with one character of `left` and a space does it go right-aligned on
/// its own line(s).
pub fn pair_lines(left: &str, right: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let (ll, rl) = (char_len(left), char_len(right));
    if rl == 0 {
        return wrap(left, width);
    }
    if ll == 0 {
        return wrap(right, width)
            .into_iter()
            .map(|r| right_aligned(&r, width))
            .collect();
    }
    if ll + 1 + rl <= width {
        return vec![format!("{left}{}{right}", " ".repeat(width - ll - rl))];
    }
    if rl + 2 > width {
        let mut out = wrap(left, width);
        out.extend(
            wrap(right, width)
                .into_iter()
                .map(|r| right_aligned(&r, width)),
        );
        return out;
    }
    let mut out = wrap(left, width);
    let mut last = out.pop().unwrap_or_default();
    if char_len(&last) + 1 + rl > width {
        let mut tail = wrap(&last, width - rl - 1);
        last = tail.pop().unwrap_or_default();
        out.extend(tail);
    }
    let gap = width - char_len(&last) - rl;
    out.push(format!("{last}{}{right}", " ".repeat(gap)));
    out
}

fn right_aligned(s: &str, width: usize) -> String {
    format!("{}{s}", " ".repeat(width.saturating_sub(char_len(s))))
}

/// The Ukrainian alphabet, capitals then small letters.
const UKRAINIAN_UPPER: &str = "АБВГҐДЕЄЖЗИІЇЙКЛМНОПРСТУФХЦЧШЩЬЮЯ";
const UKRAINIAN_LOWER: &str = "абвгґдеєжзиіїйклмнопрстуфхцчшщьюя";

/// The test sheet of a printer: its name and capabilities, a ruler of the full width, the
/// Ukrainian alphabet in its code page (the letters it lacks are listed by code), the code
/// page's upper half byte by byte, each text size, a pair, a QR if it has one, and a cut (skipped
/// and reported on a printer without a cutter). Only characters the page has are used.
pub fn test_sheet(name: &str, method: Method, caps: &Capabilities) -> Vec<Item> {
    let w = usize::from(caps.chars_per_line);
    let page = caps.code_page;
    let text = |t: String| Item::Text {
        text: t,
        align: Align::Left,
        bold: false,
        size: Size::Normal,
    };
    let rule = |c: &str| Item::Rule { ch: c.to_string() };
    let method = match method {
        Method::EscposTcp => "escpos_tcp",
        Method::File => "file",
        Method::Windows => "windows",
    };
    let base = match caps.base {
        print_contract::Base::Mm58 => "58mm",
        print_contract::Base::Mm80 => "80mm",
    };
    let cut = match caps.cut {
        Cut::None => "none",
        Cut::Partial => "partial",
        Cut::Full => "full",
    };
    let qr = match caps.qr {
        Qr::Native => "native",
        Qr::None => "none",
    };
    let mut items = vec![
        Item::Text {
            text: "PRINT TEST".into(),
            align: Align::Center,
            bold: true,
            size: Size::Double,
        },
        Item::Text {
            text: name.to_string(),
            align: Align::Center,
            bold: false,
            size: Size::Normal,
        },
        rule("="),
        text(format!("method: {method}")),
        text(format!("base: {base}")),
        text(format!("chars per line: {w}")),
        text(format!(
            "code page: {}, number {}",
            page.name(),
            caps.code_page_number
        )),
        text(format!("cut: {cut}")),
        text(format!("qr: {qr}")),
        text(format!(
            "drawer: {}",
            if caps.drawer { "yes" } else { "no" }
        )),
        rule("-"),
        text("ruler:".into()),
        text(ruler_tens(w)),
        text(ruler_units(w)),
        rule("-"),
        text("Ukrainian:".into()),
    ];
    let mut missing = Vec::new();
    for alphabet in [UKRAINIAN_UPPER, UKRAINIAN_LOWER] {
        let mut have = String::new();
        for c in alphabet.chars() {
            if page.encode(c).is_some() {
                have.push(c);
            } else {
                missing.push(format!("U+{:04X}", u32::from(c)));
            }
        }
        items.push(text(have));
    }
    if !missing.is_empty() {
        items.push(text(format!(
            "not in {}: {}",
            page.name(),
            missing.join(" ")
        )));
    }
    items.push(text(format!("{} bytes 80-FF:", page.name())));
    for (row, chunk) in page.high_half().chunks(16).enumerate() {
        let chars: String = chunk
            .iter()
            .map(|&c| if page.encode(c).is_some() { c } else { '.' })
            .collect();
        items.push(text(format!("{:X}x {chars}", row + 8)));
    }
    items.push(rule("-"));
    for (label, size) in [
        ("normal", Size::Normal),
        ("double height", Size::DoubleHeight),
        ("double width", Size::DoubleWidth),
        ("double", Size::Double),
    ] {
        items.push(Item::Text {
            text: label.into(),
            align: Align::Left,
            bold: false,
            size,
        });
    }
    items.push(Item::Text {
        text: "bold".into(),
        align: Align::Left,
        bold: true,
        size: Size::Normal,
    });
    items.push(Item::Pair {
        left: "pair: left".into(),
        right: "right 123.45".into(),
        bold: false,
    });
    if caps.qr == Qr::Native {
        items.push(Item::Qr {
            data: format!("print-service test: {name}"),
            size: None,
        });
    }
    items.push(Item::Feed { lines: 3 });
    items.push(Item::Cut {});
    items
}

/// `         1         2   …` — the tens of the ruler.
pub fn ruler_tens(width: usize) -> String {
    (1..=width)
        .map(|i| {
            if i % 10 == 0 {
                char::from(b'0' + ((i / 10) % 10) as u8)
            } else {
                ' '
            }
        })
        .collect()
}

/// `1234567890123…` — the units of the ruler.
pub fn ruler_units(width: usize) -> String {
    (1..=width)
        .map(|i| char::from(b'0' + (i % 10) as u8))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrap_keeps_fitting_text_and_cuts_long_words() {
        assert_eq!(wrap("a  b", 10), vec!["a  b"]);
        assert_eq!(wrap("one two three", 7), vec!["one two", "three"]);
        assert_eq!(wrap("abcdefghij k", 4), vec!["abcd", "efgh", "ij k"]);
        assert_eq!(wrap("", 5), vec![""]);
    }

    #[test]
    fn text_lines_break_at_newline() {
        assert_eq!(text_lines("a\n\nb", 5), vec!["a", "", "b"]);
    }

    #[test]
    fn ruler_is_the_full_width() {
        assert_eq!(ruler_units(12), "123456789012");
        assert_eq!(ruler_tens(12), "         1  ");
        assert_eq!(ruler_tens(32).chars().count(), 32);
    }
}
