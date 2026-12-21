//! Repository for `print_settings` (MAIN database, `migrations/048`): a register's
//! receipt-printing settings — paper width, auto-print from the cash console, the card-slip
//! block, the footer text.
//!
//! Read by [`get`] only, which answers the defaults when the register has no row (the print page
//! works before anyone opens the settings): `services::print_view`'s one profile mapping (THE
//! register profile of every printed form — the admin print page and the print block alike; a
//! stored document under its own header, `document_register_print`, an X / period report under
//! today's, `register_print`) and the admin UI. Written by [`upsert`] only, inside the caller's `BEGIN IMMEDIATE` transaction (the admin
//! settings page, with its audit row).

use prro_print::{Paper, RegisterProfile};
use sqlx::SqlitePool;

use crate::db::tx::WriteTxConn;

/// At most this many footer lines.
pub const FOOTER_MAX_LINES: usize = 5;
/// At most this many characters on one footer line (counted in characters, not bytes).
pub const FOOTER_MAX_LINE_CHARS: usize = 64;

/// A register's print settings, as stored — or the defaults when no row exists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredPrintSettings {
    /// The paper roll: 57 (the 57/58 mm roll) or 80 mm.
    pub paper: Paper,
    /// The cash console opens the print page of the document it issued, printing on load.
    pub console_auto_print: bool,
    /// The card-slip block on a receipt paid by card.
    pub show_slip: bool,
    /// The client's footer under a sale: at most [`FOOTER_MAX_LINES`] lines separated by LF,
    /// each at most [`FOOTER_MAX_LINE_CHARS`] characters ([`normalise_footer`]); empty — none.
    pub footer_text: String,
    /// RFC 3339 UTC of the last change; `None` — no row, these are the defaults.
    pub updated_at: Option<String>,
}

impl Default for StoredPrintSettings {
    /// No row: the narrow paper (operator decision D1, [`Paper::DEFAULT`]), no auto-print, the
    /// card-slip block on (D6, [`RegisterProfile::DEFAULT_SHOW_SLIP`]), no footer.
    fn default() -> Self {
        StoredPrintSettings {
            paper: Paper::DEFAULT,
            console_auto_print: false,
            show_slip: RegisterProfile::DEFAULT_SHOW_SLIP,
            footer_text: String::new(),
            updated_at: None,
        }
    }
}

impl StoredPrintSettings {
    /// The footer as the layout takes it, one entry per line; none when empty.
    pub fn footer_lines(&self) -> Vec<String> {
        if self.footer_text.is_empty() {
            return Vec::new();
        }
        self.footer_text.split('\n').map(str::to_string).collect()
    }
}

/// The stored width of a paper roll: 57 or 80.
pub fn paper_mm(paper: Paper) -> i64 {
    match paper {
        Paper::Mm58 => 57,
        Paper::Mm80 => 80,
    }
}

/// A paper roll from its stored / requested width; `None` for anything but 57 or 80.
pub fn paper_from_mm(mm: i64) -> Option<Paper> {
    match mm {
        57 => Some(Paper::Mm58),
        80 => Some(Paper::Mm80),
        _ => None,
    }
}

/// Why a footer text is refused (line numbers from 1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FooterError {
    TooManyLines,
    LineTooLong { line: usize },
    ControlCharacter { line: usize },
}

/// An invisible or text-direction formatting character `char::is_control` lets through: soft
/// hyphen, zero-width space / joiners and direction marks, line / paragraph separators, the
/// bidirectional embeddings and isolates, word joiner and invisible operators, the byte-order
/// mark. On a receipt they hide or reorder text.
pub fn is_invisible_format(c: char) -> bool {
    matches!(
        c,
        '\u{00AD}'
            | '\u{200B}'..='\u{200F}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{2069}'
            | '\u{FEFF}'
    )
}

/// The footer text as stored: line ends made LF, trailing spaces of every line and trailing
/// empty lines dropped; refused when it has more than [`FOOTER_MAX_LINES`] lines, a line longer
/// than [`FOOTER_MAX_LINE_CHARS`] characters, a control character (a tab included) or an
/// invisible formatting character ([`is_invisible_format`]).
pub fn normalise_footer(raw: &str) -> Result<String, FooterError> {
    let unified = raw.replace("\r\n", "\n").replace('\r', "\n");
    let mut lines: Vec<&str> = unified.split('\n').map(str::trim_end).collect();
    while lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    if lines.len() > FOOTER_MAX_LINES {
        return Err(FooterError::TooManyLines);
    }
    for (i, line) in lines.iter().enumerate() {
        if line
            .chars()
            .any(|c| c.is_control() || is_invisible_format(c))
        {
            return Err(FooterError::ControlCharacter { line: i + 1 });
        }
        if line.chars().count() > FOOTER_MAX_LINE_CHARS {
            return Err(FooterError::LineTooLong { line: i + 1 });
        }
    }
    Ok(lines.join("\n"))
}

/// The register's print settings; the defaults when it has no row.
pub async fn get(pool: &SqlitePool, fiscal_number: &str) -> sqlx::Result<StoredPrintSettings> {
    let row: Option<(i64, i64, i64, String, String)> = sqlx::query_as(
        "SELECT paper_width_mm, console_auto_print, show_slip, footer_text, updated_at \
         FROM print_settings WHERE fiscal_number = ?",
    )
    .bind(fiscal_number)
    .fetch_optional(pool)
    .await?;
    let Some((mm, auto, slip, footer_text, updated_at)) = row else {
        return Ok(StoredPrintSettings::default());
    };
    Ok(StoredPrintSettings {
        // The table's CHECK admits 57 and 80 only.
        paper: paper_from_mm(mm).unwrap_or(Paper::DEFAULT),
        console_auto_print: auto == 1,
        show_slip: slip == 1,
        footer_text,
        updated_at: Some(updated_at),
    })
}

/// Write the register's print settings (one statement, in the caller's write transaction). The
/// caller checked the register exists and normalised the footer ([`normalise_footer`]); the
/// table's CHECKs refuse an out-of-range value anyway.
pub async fn upsert(
    tx: &mut WriteTxConn<'_>,
    fiscal_number: &str,
    settings: &StoredPrintSettings,
    updated_at: &str,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO print_settings (fiscal_number, paper_width_mm, console_auto_print, \
         show_slip, footer_text, updated_at) VALUES (?, ?, ?, ?, ?, ?) \
         ON CONFLICT (fiscal_number) DO UPDATE SET paper_width_mm = excluded.paper_width_mm, \
         console_auto_print = excluded.console_auto_print, show_slip = excluded.show_slip, \
         footer_text = excluded.footer_text, updated_at = excluded.updated_at",
    )
    .bind(fiscal_number)
    .bind(paper_mm(settings.paper))
    .bind(i64::from(settings.console_auto_print))
    .bind(i64::from(settings.show_slip))
    .bind(&settings.footer_text)
    .bind(updated_at)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paper_widths_round_trip_and_nothing_else_is_a_paper() {
        for p in [Paper::Mm58, Paper::Mm80] {
            assert_eq!(paper_from_mm(paper_mm(p)), Some(p));
        }
        for bad in [0, 56, 58, 79, 81, -57] {
            assert_eq!(paper_from_mm(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_footer_is_normalised_and_bounded() {
        assert_eq!(normalise_footer(""), Ok(String::new()));
        assert_eq!(normalise_footer(" \r\n\r\n"), Ok(String::new()));
        assert_eq!(
            normalise_footer("Дякуємо!  \r\nЧекаємо знову\r\n\r\n"),
            Ok("Дякуємо!\nЧекаємо знову".to_string())
        );
        assert_eq!(normalise_footer("a\rb"), Ok("a\nb".to_string()));
        let five = ["1", "2", "3", "4", "5"].join("\n");
        assert_eq!(normalise_footer(&five), Ok(five.clone()));
        assert_eq!(
            normalise_footer(&format!("{five}\n6")),
            Err(FooterError::TooManyLines)
        );
        let full = "ї".repeat(FOOTER_MAX_LINE_CHARS);
        assert_eq!(normalise_footer(&full), Ok(full.clone()));
        assert_eq!(
            normalise_footer(&format!("ok\n{full}ї")),
            Err(FooterError::LineTooLong { line: 2 })
        );
        assert_eq!(
            normalise_footer("a\tb"),
            Err(FooterError::ControlCharacter { line: 1 })
        );
        assert_eq!(
            normalise_footer("a\n\u{1b}[1m"),
            Err(FooterError::ControlCharacter { line: 2 })
        );
    }

    #[test]
    fn invisible_formatting_characters_are_refused_ordinary_text_is_not() {
        for c in [
            '\u{00AD}', '\u{200B}', '\u{200F}', '\u{2028}', '\u{2029}', '\u{202A}', '\u{202E}',
            '\u{2060}', '\u{2064}', '\u{2066}', '\u{2069}', '\u{FEFF}',
        ] {
            assert_eq!(
                normalise_footer(&format!("Дякуємо{c}!")),
                Err(FooterError::ControlCharacter { line: 1 }),
                "U+{:04X}",
                u32::from(c)
            );
        }
        let ordinary = "Обов’язково п'ятниця №5 «Знижки» — 100 ₴";
        assert_eq!(normalise_footer(ordinary), Ok(ordinary.to_string()));
        // Visible neighbours of the ranges are ordinary characters.
        for c in ['\u{00AC}', '\u{2010}', '\u{2030}', '₴', '’'] {
            assert!(!is_invisible_format(c), "U+{:04X}", u32::from(c));
        }
    }

    #[test]
    fn the_longest_footer_fits_the_tables_own_bound() {
        // migrations/048: CHECK (length(footer_text) <= 330).
        let longest = FOOTER_MAX_LINES * FOOTER_MAX_LINE_CHARS + (FOOTER_MAX_LINES - 1);
        assert!(longest <= 330, "{longest}");
    }

    #[test]
    fn footer_lines_split_on_lf_and_none_when_empty() {
        let mut s = StoredPrintSettings::default();
        assert!(s.footer_lines().is_empty());
        s.footer_text = "a\n\nb".to_string();
        assert_eq!(s.footer_lines(), vec!["a", "", "b"]);
    }
}
