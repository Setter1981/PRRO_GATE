//! A reader of the service's own ESC/POS: it knows exactly the commands `render.rs` and `picture.rs`
//! may send and takes nothing else.

use print_contract::v2::{Beep, DensityCommand};
use print_service::codepage::CodePage;

/// Dots, row by row; `true` is black.
pub type Dots = Vec<Vec<bool>>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Token {
    Init,
    CodePage(u8),
    Density(DensityCommand, i16),
    Align(u8),
    Mode(u8),
    /// 0 the usual font, 1 the small one.
    Font(u8),
    Feed(u8),
    Beep(Beep),
    /// `0x41` full, `0x42` partial.
    Cut(u8),
    Drawer,
    Qr {
        size: u8,
        data: Vec<u8>,
    },
    Barcode {
        size: u8,
        height: u8,
        /// The data under the bars.
        text: bool,
        data: Vec<u8>,
    },
    /// A band of a picture: a raster image.
    Raster(Dots),
    /// The same as a column image of 24 dots, its line feed included.
    Columns(Dots),
    /// How far a line feed goes on, in dots; `None`: the printer's usual way.
    Spacing(Option<u8>),
    /// A printed line, without its line feed.
    Line(String),
}

/// The whole of `bytes` as commands and printed lines on `page`.
pub fn read(bytes: &[u8], page: CodePage) -> Result<Vec<Token>, String> {
    let mut rest = bytes;
    let mut tokens = Vec::new();
    while !rest.is_empty() {
        let (token, len) = next(rest, page).ok_or_else(|| {
            let shown = &rest[..rest.len().min(16)];
            format!(
                "neither a command of ours nor a printed line at byte {}: {shown:02X?}",
                bytes.len() - rest.len()
            )
        })?;
        tokens.push(token);
        rest = &rest[len..];
    }
    Ok(tokens)
}

fn next(b: &[u8], page: CodePage) -> Option<(Token, usize)> {
    use DensityCommand::{Dc2Hash, GsParenK};
    match b {
        [0x1B, b'@', ..] => Some((Token::Init, 2)),
        [0x1B, b't', n, ..] => Some((Token::CodePage(*n), 3)),
        [0x1D, b'(', b'K', 2, 0, 49, m, ..] => {
            Some((Token::Density(GsParenK, i16::from(m.cast_signed())), 7))
        }
        [0x12, b'#', n, ..] => Some((Token::Density(Dc2Hash, i16::from(*n)), 3)),
        [0x1B, b'a', n @ 0..=2, ..] => Some((Token::Align(*n), 3)),
        [0x1B, b'!', n, ..] if n & !0x38 == 0 => Some((Token::Mode(*n), 3)),
        [0x1B, b'M', n @ 0..=1, ..] => Some((Token::Font(*n), 3)),
        [0x1B, b'd', n, ..] => Some((Token::Feed(*n), 3)),
        [0x07, ..] => Some((Token::Beep(Beep::Bel), 1)),
        [0x1B, b'B', 2, 2, ..] => Some((Token::Beep(Beep::EscB), 4)),
        [0x1D, b'V', n @ (0x41 | 0x42), 0, ..] => Some((Token::Cut(*n), 4)),
        [0x1B, b'p', 0, 80, 0, ..] => Some((Token::Drawer, 5)),
        [0x1D, b'(', b'k', ..] => qr(b),
        [0x1D, b'H', ..] => barcode(b),
        [0x1D, b'v', b'0', 0, ..] => raster(b),
        [0x1B, b'*', 33, ..] => columns(b),
        [0x1B, b'3', n, ..] => Some((Token::Spacing(Some(*n)), 3)),
        [0x1B, b'2', ..] => Some((Token::Spacing(None), 2)),
        _ => {
            let len = b.iter().position(|&x| x == 0x0A)?;
            let line: Option<String> = b[..len].iter().map(|&x| letter(x, page)).collect();
            Some((Token::Line(line?), len + 1))
        }
    }
}

/// What a printable byte prints on `page`.
fn letter(byte: u8, page: CodePage) -> Option<char> {
    match byte {
        0x20..=0x7E => Some(char::from(byte)),
        0x80..=0xFF => Some(page.high_half()[usize::from(byte) - 0x80]).filter(|c| *c != '\0'),
        _ => None,
    }
}

/// The five commands of one QR code: model, module size, error correction, data, print.
fn qr(b: &[u8]) -> Option<(Token, usize)> {
    let rest = b.strip_prefix(&[0x1D, 0x28, 0x6B, 4, 0, 0x31, 0x41, 0x32, 0])?;
    let rest = rest.strip_prefix(&[0x1D, 0x28, 0x6B, 3, 0, 0x31, 0x43])?;
    let (size, rest) = rest.split_first()?;
    let rest = rest.strip_prefix(&[0x1D, 0x28, 0x6B, 3, 0, 0x31, 0x45, 0x31])?;
    let rest = rest.strip_prefix(&[0x1D, 0x28, 0x6B])?;
    let (len, rest) = match rest {
        [low, high, 0x31, 0x50, 0x30, rest @ ..] => Some((both(*low, *high), rest)),
        _ => None,
    }?;
    let data = rest.get(..len.checked_sub(3)?)?;
    let end = rest[data.len()..].strip_prefix(&[0x1D, 0x28, 0x6B, 3, 0, 0x31, 0x51, 0x30])?;
    let token = Token::Qr {
        size: *size,
        data: data.to_vec(),
    };
    Some((token, b.len() - end.len()))
}

/// The four commands of one bar code: the letters, the height, the module, the code.
fn barcode(b: &[u8]) -> Option<(Token, usize)> {
    let (head, rest) = b.split_at_checked(13)?;
    match head {
        [0x1D, b'H', text @ (0 | 2), 0x1D, b'h', height, 0x1D, b'w', size, 0x1D, b'k', 73, len] => {
            let data = rest.get(..usize::from(*len))?;
            let token = Token::Barcode {
                size: *size,
                height: *height,
                text: *text == 2,
                data: data.to_vec(),
            };
            Some((token, 13 + data.len()))
        }
        _ => None,
    }
}

/// A number of two bytes, the low one first.
fn both(low: u8, high: u8) -> usize {
    usize::from(low) + 256 * usize::from(high)
}

/// Eight dots of a byte, the highest bit first.
fn dots(bytes: &[u8]) -> Vec<bool> {
    let eight = |b: &u8| {
        let b = *b;
        (0..8).map(move |i| b & (0x80 >> i) != 0)
    };
    bytes.iter().flat_map(eight).collect()
}

fn raster(b: &[u8]) -> Option<(Token, usize)> {
    let (head, rest) = b.split_at_checked(8)?;
    let (across, rows) = (both(head[4], head[5]), both(head[6], head[7]));
    let data = rest.get(..across * rows)?;
    let picture = data.chunks(across.max(1)).map(dots).collect();
    Some((Token::Raster(picture), 8 + data.len()))
}

fn columns(b: &[u8]) -> Option<(Token, usize)> {
    let (head, rest) = b.split_at_checked(5)?;
    let data = rest.get(..3 * both(head[3], head[4]))?;
    let columns: Dots = data.chunks(3).map(dots).collect();
    let row = |y: usize| columns.iter().map(|c| c[y]).collect();
    let feed = rest.get(data.len())?;
    let picture = Token::Columns((0..24).map(row).collect());
    (*feed == 0x0A).then_some((picture, 6 + data.len()))
}
