//! What goes on paper for a character the printer cannot print: a receipt that was issued must be
//! printed, with its letters a little poorer rather than not at all.
//!
//! The character itself comes first, always. Only when the printer's code page lacks it, the
//! [`TABLE`] is asked, and only a row whose own characters the page has is used; what the table
//! has nothing for is `?`. This is done to the job's items before they are laid out, so the width
//! and the wrapping are counted with what is printed. Control characters are no code page's matter:
//! they are left where they are, and refuse the job.

use print_contract::v2::Item;
use print_contract::{Align, Size};

/// The stand-ins, best first. One place, documented in `print_contract::v2`.
pub const TABLE: &[(char, &[&str])] = &[
    ('і', &["i"]),
    ('І', &["I"]),
    ('ї', &["i"]),
    ('Ї', &["I"]),
    ('є', &["e"]),
    ('Є', &["E"]),
    ('ґ', &["г"]),
    ('Ґ', &["Г"]),
    ('«', &["\""]),
    ('»', &["\""]),
    ('„', &["\""]),
    ('“', &["\""]),
    ('”', &["\""]),
    ('‘', &["'"]),
    ('’', &["'"]),
    ('ʼ', &["'"]),
    ('–', &["-"]),
    ('—', &["-"]),
    // The no-break hyphen, the minus sign.
    ('\u{2011}', &["-"]),
    ('\u{2212}', &["-"]),
    ('×', &["x"]),
    ('…', &["..."]),
    ('\u{A0}', &[" "]),
    // The narrow no-break space (thousands are often parted by it), the thin space.
    ('\u{202F}', &[" "]),
    ('\u{2009}', &[" "]),
    ('№', &["N"]),
    ('€', &["EUR"]),
    ('₴', &["грн", "UAH"]),
];

/// Every code page has it.
const NOTHING_BETTER: &str = "?";

/// How many different characters [`Substituted`] names.
pub const NAMED: usize = 8;

/// The characters of a job that were printed as something else.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Substituted {
    pub count: usize,
    /// The first [`NAMED`] different ones, in the order they were met.
    pub characters: Vec<char>,
}

impl Substituted {
    fn add(&mut self, c: char) {
        self.count += 1;
        if self.characters.len() < NAMED && !self.characters.contains(&c) {
            self.characters.push(c);
        }
    }

    /// `text` with what the printer does not print replaced.
    fn text(&mut self, text: &str, prints: &dyn Fn(char) -> bool) -> String {
        let mut out = String::with_capacity(text.len());
        for c in text.chars() {
            if prints(c) || c.is_control() {
                out.push(c);
            } else {
                self.add(c);
                out.push_str(stand_in(c, prints));
            }
        }
        out
    }

    /// The data of a code that is printed as text: control characters are replaced in it too, for
    /// nobody typed it as a text. A line feed ends a line.
    pub fn data(&mut self, data: &str, prints: &dyn Fn(char) -> bool) -> String {
        let mut shown = String::with_capacity(data.len());
        for c in data.chars() {
            if c.is_control() && c != '\n' {
                self.add(c);
                shown.push_str(NOTHING_BETTER);
            } else {
                shown += &self.text(c.encode_utf8(&mut [0; 4]), prints);
            }
        }
        shown
    }

    /// `item` as a printer that prints only what `prints` says can print it, on a line of
    /// `chars_per_line`. The data of a code is not text.
    pub fn item(
        &mut self,
        item: &Item,
        chars_per_line: u16,
        prints: &dyn Fn(char) -> bool,
    ) -> Item {
        match item {
            Item::Text {
                text,
                align,
                bold,
                size,
                condensed,
            } => Item::Text {
                text: self.text(text, prints),
                align: *align,
                bold: *bold,
                size: *size,
                condensed: *condensed,
            },
            Item::Pair {
                left,
                right,
                bold,
                condensed,
            } => Item::Pair {
                left: self.text(left, prints),
                right: self.text(right, prints),
                bold: *bold,
                condensed: *condensed,
            },
            Item::Rule { ch } => rule(ch, chars_per_line, prints, self),
            Item::Qr { .. }
            | Item::Barcode { .. }
            | Item::Feed { .. }
            | Item::Cut {}
            | Item::Drawer {} => item.clone(),
        }
    }
}

/// What is printed for `c`, which the printer does not print.
fn stand_in(c: char, prints: &dyn Fn(char) -> bool) -> &'static str {
    let rows = TABLE.iter().filter(|(from, _)| *from == c);
    rows.flat_map(|(_, to)| to.iter().copied())
        .find(|to| to.chars().all(prints))
        .unwrap_or(NOTHING_BETTER)
}

/// A rule is one character, counted once. Its stand-in may be longer: then it is the line itself,
/// filled with the stand-in — a line of text prints the same bytes as a rule.
fn rule(ch: &str, chars_per_line: u16, prints: &dyn Fn(char) -> bool, s: &mut Substituted) -> Item {
    // More than one character is a bad item, and is refused as it is.
    let one = ch.chars().count() == 1;
    let ch = if one {
        s.text(ch, prints)
    } else {
        ch.to_string()
    };
    if !one || ch.chars().count() == 1 {
        return Item::Rule { ch };
    }
    Item::Text {
        text: ch
            .chars()
            .cycle()
            .take(usize::from(chars_per_line))
            .collect(),
        align: Align::Left,
        bold: false,
        size: Size::Normal,
        condensed: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codepage::CodePage;

    fn on(page: CodePage, text: &str) -> (String, usize, String) {
        let mut s = Substituted::default();
        let out = s.text(text, &|c| page.encode(c).is_some());
        (out, s.count, s.characters.iter().collect())
    }

    #[test]
    fn a_character_the_page_has_is_never_replaced() {
        for page in CodePage::ALL {
            for (c, _) in TABLE {
                let (out, count, _) = on(page, &c.to_string());
                let has = page.encode(*c).is_some();
                assert_eq!((out == c.to_string(), count), (has, usize::from(!has)));
            }
        }
        // Each page has some of the table's characters.
        assert_eq!(on(CodePage::Cp866, "їЄ№").0, "їЄ№");
        assert_eq!(on(CodePage::Cp1125, "іґ№").0, "іґ№");
        assert_eq!(on(CodePage::Cp1251, "іґ«»„“”‘’–—…€№").1, 0);
    }

    #[test]
    fn every_row_is_used_where_the_page_lacks_the_character() {
        let table = "і І ґ Ґ « » „ “ ” ‘ ’ ʼ – — … € ₴";
        let (out, count, first) = on(CodePage::Cp866, table);
        assert_eq!(out, "i I г Г \" \" \" \" \" ' ' ' - - ... EUR грн");
        assert_eq!((count, first.as_str()), (17, "іІґҐ«»„“"));
        // How trading programs write sums; no page of the three has any of these.
        for page in CodePage::ALL {
            let (out, count, _) = on(page, "\u{2212}1\u{202F}234\u{2009}грн 2×3 К\u{2011}2");
            assert_eq!((out.as_str(), count), ("-1 234 грн 2x3 К-2", 5), "{page:?}");
        }
        // The rows no page of this service needs, on a page of ASCII alone.
        let mut s = Substituted::default();
        let out = s.text("їЇєЄґ№\u{A0}₴☃", &|c| c.is_ascii());
        assert_eq!((out.as_str(), s.count), ("iIeE?N UAH?", 9));
    }

    #[test]
    fn a_control_character_is_left_for_the_refusal() {
        let (out, count, _) = on(CodePage::Cp866, "a\u{1B}\n\u{85}b😀");
        assert_eq!((out.as_str(), count), ("a\u{1B}\n\u{85}b?", 1));
    }

    #[test]
    fn the_data_of_a_code_printed_as_text_has_no_control_character_left() {
        let mut s = Substituted::default();
        let out = s.data("a\u{1B}\nі\r", &|c| CodePage::Cp866.encode(c).is_some());
        assert_eq!((out.as_str(), s.count), ("a?\ni?", 3));
    }

    #[test]
    fn a_rule_is_one_character_and_fills_the_line() {
        let page = CodePage::Cp866;
        let rule = |ch: &str| {
            let item = Item::Rule { ch: ch.into() };
            let mut s = Substituted::default();
            let item = s.item(&item, 32, &|c| page.encode(c).is_some());
            (item, s.count)
        };
        let short = |ch: &str| Item::Rule { ch: ch.into() };
        assert_eq!(rule("═"), (short("═"), 0));
        assert_eq!(rule("—"), (short("-"), 1));
        assert_eq!(rule("——"), (short("——"), 0));
        let (Item::Text { text, .. }, 1) = rule("€") else {
            panic!("{:?}", rule("€"))
        };
        assert_eq!(text, format!("{}EU", "EUR".repeat(10)));
    }
}
