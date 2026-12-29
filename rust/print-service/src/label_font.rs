//! A TrueType font for a label printer's memory (`POST /v2/label/font`): checked, and the printer's
//! bytes made. Pure, as [`crate::label`] is. Of the file only its first four bytes are looked at; whether
//! the font fits into the memory, and what letters it has, the service does not know.

use std::time::Duration;

use base64::prelude::{Engine, BASE64_STANDARD};
use print_contract::v2::label::{Font, FontAction, LabelLanguage, LabelProfile, MAX_FONT_BYTES};
use print_contract::v2::reason;

use crate::label::{Page, Piece, Ready};
use crate::render::Refusal;
use crate::{tspl, zpl};

/// A font of the kind that is loaded: by the ending of its name.
pub(crate) fn is_truetype(font: &str) -> bool {
    font.to_ascii_uppercase().ends_with(".TTF")
}

/// What a font is called in a printer. Both languages have 8 characters and the ending; TSPL tells
/// capitals from small letters, so only capitals are taken.
pub(crate) fn is_font_name(name: &str) -> bool {
    let right = |c: char| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_';
    let name = name.strip_suffix(".TTF").unwrap_or_default();
    (1..=8).contains(&name.len()) && name.chars().all(right)
}

/// The bytes that load `font` into a printer that understands `profile`, or delete it there.
pub fn ready(font: &Font, profile: &LabelProfile) -> Result<Ready, Refusal> {
    let pieces = pieces(font, profile.language);
    let pieces = pieces.map_err(|e| Refusal::new(reason::BAD_REQUEST, format!("font.{e}")))?;
    Ok(Ready::of(pieces, Page::Utf8))
}

/// Whether a job of `bytes` goes over a serial port of this speed within the time a font has: 10 bits
/// each, and a fifth on top. It is known before anything is sent, and a font cut off in the middle is
/// the worst that can happen: the printer may take the next label for the rest of it.
pub fn in_time(bytes: usize, baud: u32, limit: Duration) -> Result<(), Refusal> {
    let needed = Duration::from_micros(bytes as u64 * 12_000_000 / u64::from(baud));
    if needed <= limit {
        return Ok(());
    }
    let text = format!(
        "the font needs {} s at {baud} baud, and has {} s (font_write_timeout_ms of the service's \
         settings); nothing was sent. Load it over USB or the network, or raise the speed or the \
         setting",
        needed.as_secs_f64().ceil(),
        limit.as_secs_f64()
    );
    Err(Refusal::new(reason::CONNECTION_TOO_SLOW, text))
}

fn pieces(font: &Font, language: LabelLanguage) -> Result<Vec<Piece>, String> {
    let name = font.name.as_str();
    if !is_font_name(name) {
        return Err(format!(
            "name {name:?} must be 1 to 8 of A to Z, 0 to 9 and \"_\", and .TTF: \"SANS.TTF\""
        ));
    }
    let memory = font.memory.unwrap_or_default();
    match (font.action, &font.data) {
        (FontAction::Load, None) => Err("data is missing: the font's file in base64".into()),
        (FontAction::Load, Some(data)) => {
            // Its guide has letters and digits alone for the name of a file that is loaded.
            if language == LabelLanguage::Zpl && name.contains('_') {
                return Err(format!("name {name:?}: zpl loads no name with \"_\""));
            }
            let file = file(data)?;
            let head = match language {
                LabelLanguage::Tspl => tspl::load_font(name, memory, file.len()),
                LabelLanguage::Zpl => zpl::load_font(name, memory, file.len()),
            };
            Ok(vec![Piece::Commands(head.into_bytes()), Piece::Data(file)])
        }
        (FontAction::Delete, Some(_)) => Err("data is for \"action\": \"load\" only".into()),
        (FontAction::Delete, None) => {
            let line = match language {
                LabelLanguage::Tspl => tspl::delete_font(name, memory),
                LabelLanguage::Zpl => zpl::delete_font(name, memory),
            };
            Ok(vec![Piece::Commands(line.into_bytes())])
        }
    }
}

/// The file in `data`, if it begins as a TrueType font does.
fn file(data: &str) -> Result<Vec<u8>, String> {
    let file = BASE64_STANDARD
        .decode(data)
        .map_err(|e| format!("data is not base64: {e}"))?;
    let count = file.len();
    if count > MAX_FONT_BYTES {
        return Err(format!(
            "data has {count} bytes, more than {MAX_FONT_BYTES}"
        ));
    }
    begins_as_truetype(&file).map_err(|e| format!("data is {e}"))?;
    Ok(file)
}

/// Whether the first four bytes of a font's file are those of a TrueType font; `Err`: what it is instead.
pub(crate) fn begins_as_truetype(file: &[u8]) -> Result<(), &'static str> {
    match file.get(..4) {
        Some(b"\0\x01\0\0" | b"true") => Ok(()),
        Some(b"OTTO") => Err(
            "a font with outlines of the other kind (OTTO, usually .otf): take its TrueType version",
        ),
        Some(b"ttcf") => {
            Err("a collection of fonts (ttcf, usually .ttc): take one font of it")
        }
        _ => Err("not a TrueType font: it does not begin as one"),
    }
}
