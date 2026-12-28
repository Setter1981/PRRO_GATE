//! A reader of the service's own ESC/POS: it knows exactly the commands `render.rs` may send and
//! takes nothing else.

use print_service::codepage::CodePage;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Token {
    Init,
    CodePage(u8),
    Align(u8),
    Mode(u8),
    Feed(u8),
    /// `0x41` full, `0x42` partial.
    Cut(u8),
    Drawer,
    Qr {
        size: u8,
        data: Vec<u8>,
    },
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
    match b {
        [0x1B, b'@', ..] => Some((Token::Init, 2)),
        [0x1B, b't', n, ..] => Some((Token::CodePage(*n), 3)),
        [0x1B, b'a', n @ 0..=2, ..] => Some((Token::Align(*n), 3)),
        [0x1B, b'!', n, ..] if n & !0x38 == 0 => Some((Token::Mode(*n), 3)),
        [0x1B, b'd', n, ..] => Some((Token::Feed(*n), 3)),
        [0x1D, b'V', n @ (0x41 | 0x42), 0, ..] => Some((Token::Cut(*n), 4)),
        [0x1B, b'p', 0, 80, 0, ..] => Some((Token::Drawer, 5)),
        [0x1D, b'(', b'k', ..] => qr(b),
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
        [low, high, 0x31, 0x50, 0x30, rest @ ..] => {
            Some((usize::from(*low) + 256 * usize::from(*high), rest))
        }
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
