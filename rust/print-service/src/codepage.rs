//! Code pages: which characters a printer can print, and their bytes.
//!
//! A receipt printer prints one byte per character. The lower half (0x20..=0x7E) is ASCII on
//! every page; the upper half (0x80..=0xFF) is the page's own. A character the page does not have
//! is **refused** by the caller of [`CodePage::encode`]; for a printer that a version 2 request
//! describes it is replaced before that ([`crate::substitute`]), unless its profile says `refuse`.
//!
//! Three Cyrillic pages are known. Only two of them can print Ukrainian:
//!
//! | page | Ukrainian `і І ґ Ґ` | `є Є ї Ї` | usual number (Epson table, `ESC t n`) |
//! |---|---|---|---|
//! | `cp866` | **no** | yes | 17 (`PC866`) |
//! | `cp1125` | yes | yes | 44 (`PC1125`) |
//! | `cp1251` | yes | yes | 46 (`WPC1251`) |
//!
//! The number is the printer's, not the page's: other makers number their tables differently,
//! so the settings can give it (`code_page_number`); the test sheet shows whether it is right.

use std::sync::OnceLock;

/// A code page the service can encode text for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodePage {
    Cp866,
    Cp1125,
    Cp1251,
}

/// Marks a byte of the upper half that prints nothing (a C1 control or an unassigned byte).
const ABSENT: char = '\0';

impl CodePage {
    /// Every known page, for messages.
    pub const ALL: [CodePage; 3] = [CodePage::Cp866, CodePage::Cp1125, CodePage::Cp1251];

    pub fn parse(name: &str) -> Option<CodePage> {
        CodePage::ALL.into_iter().find(|p| p.name() == name)
    }

    pub fn name(self) -> &'static str {
        match self {
            CodePage::Cp866 => "cp866",
            CodePage::Cp1125 => "cp1125",
            CodePage::Cp1251 => "cp1251",
        }
    }

    /// The number of this page in Epson's `ESC t n` table — the usual one; a printer of
    /// another make may need another number (the `code_page_number` setting).
    pub fn default_number(self) -> u8 {
        match self {
            CodePage::Cp866 => 17,
            CodePage::Cp1125 => 44,
            CodePage::Cp1251 => 46,
        }
    }

    /// The byte of `c` on this page; `None` when the page cannot print it. Control characters
    /// (below 0x20, 0x7F, the C1 range) are never printable here.
    pub fn encode(self, c: char) -> Option<u8> {
        if (' '..='~').contains(&c) {
            return Some(c as u8);
        }
        if c == ABSENT {
            return None;
        }
        let high = self.high_half();
        high.iter().position(|&h| h == c).map(|i| 0x80 + i as u8)
    }

    /// The characters of bytes 0x80..=0xFF (index 0 = byte 0x80); `'\0'` where the byte prints
    /// nothing.
    pub fn high_half(self) -> &'static [char; 128] {
        static CP866: OnceLock<[char; 128]> = OnceLock::new();
        static CP1125: OnceLock<[char; 128]> = OnceLock::new();
        static CP1251: OnceLock<[char; 128]> = OnceLock::new();
        match self {
            CodePage::Cp866 => CP866.get_or_init(|| decode_high(encoding_rs::IBM866)),
            CodePage::Cp1251 => CP1251.get_or_init(|| decode_high(encoding_rs::WINDOWS_1251)),
            CodePage::Cp1125 => CP1125.get_or_init(|| {
                // cp1125 (the Ukrainian DOS page, RST 2018-91) is cp866 except bytes 0xF2..=0xF9,
                // where cp866 has Є є Ї ї Ў ў ° ∙ and cp1125 has Ґ ґ Є є І і Ї ї.
                let mut t = decode_high(encoding_rs::IBM866);
                let tail = ['Ґ', 'ґ', 'Є', 'є', 'І', 'і', 'Ї', 'ї'];
                for (i, c) in tail.into_iter().enumerate() {
                    t[0xF2 - 0x80 + i] = c;
                }
                t
            }),
        }
    }
}

/// The upper half of a single-byte encoding, by decoding each byte on its own.
fn decode_high(enc: &'static encoding_rs::Encoding) -> [char; 128] {
    let mut out = [ABSENT; 128];
    for (i, slot) in out.iter_mut().enumerate() {
        let byte = [0x80 + i as u8];
        let (text, had_errors) = enc.decode_without_bom_handling(&byte);
        let c = text.chars().next().unwrap_or(ABSENT);
        // C1 controls (windows-1251 maps its unassigned 0x98 to U+0098) print nothing.
        if !had_errors && !('\u{80}'..='\u{9F}').contains(&c) {
            *slot = c;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ukrainian_letters_sit_where_the_pages_put_them() {
        let p = CodePage::Cp1251;
        let got: Vec<Option<u8>> = "ІіЇїЄєҐґ".chars().map(|c| p.encode(c)).collect();
        let want = [0xB2, 0xB3, 0xAF, 0xBF, 0xAA, 0xBA, 0xA5, 0xB4];
        assert_eq!(got, want.map(Some));

        let p = CodePage::Cp1125;
        let got: Vec<Option<u8>> = "ҐґЄєІіЇї".chars().map(|c| p.encode(c)).collect();
        assert_eq!(got, (0xF2..=0xF9).map(Some).collect::<Vec<_>>());

        let p = CodePage::Cp866;
        assert_eq!(p.encode('Є'), Some(0xF2));
        assert_eq!(p.encode('ї'), Some(0xF5));
        for c in "ІіҐґ".chars() {
            assert_eq!(p.encode(c), None, "{c}");
        }
    }

    #[test]
    fn russian_and_ascii_and_controls() {
        for p in CodePage::ALL {
            assert_eq!(p.encode('A'), Some(0x41));
            assert_eq!(p.encode('~'), Some(0x7E));
            assert_eq!(p.encode('\n'), None);
            assert_eq!(p.encode('\u{1B}'), None);
            assert_eq!(p.encode('\u{7F}'), None);
            assert_eq!(p.encode('\u{98}'), None);
            assert_eq!(p.encode('\0'), None);
            assert!(p.encode('Ж').is_some());
            assert!(p.encode('я').is_some());
        }
        assert_eq!(CodePage::Cp866.encode('А'), Some(0x80));
        assert_eq!(CodePage::Cp1251.encode('А'), Some(0xC0));
        assert_eq!(CodePage::Cp1251.encode('я'), Some(0xFF));
        assert_eq!(CodePage::Cp1251.encode('№'), Some(0xB9));
    }

    #[test]
    fn windows_1251_has_no_0x98() {
        assert_eq!(CodePage::Cp1251.high_half()[0x98 - 0x80], ABSENT);
    }

    #[test]
    fn names_parse_back() {
        for p in CodePage::ALL {
            assert_eq!(CodePage::parse(p.name()), Some(p));
        }
        assert_eq!(CodePage::parse("cp437"), None);
    }
}
