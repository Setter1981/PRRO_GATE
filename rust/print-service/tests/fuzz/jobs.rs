//! Jobs and printers' profiles, and what the contract's tables say of a character — written out here
//! again, not taken from the service.

use print_contract::v2::{self, Profile, Unencodable};
use print_contract::{Align, Base, Cut, Item, Size};
use print_service::codepage::CodePage;
use proptest::option::of;
use proptest::prelude::*;
use proptest::sample::select;

/// Letters of receipts, some of which each code page lacks.
const SPECIAL: &[char] = &[
    'і', 'І', 'ї', 'Ї', 'є', 'Є', 'ґ', 'Ґ', '«', '»', '„', '“', '”', '‘', '’', 'ʼ', '–', '—', '…',
    '\u{A0}', '№', '€', '₴', '☺', '═', '😀', '°', 'ў', '\u{2011}', '\u{2212}', '×', '\u{202F}',
    '\u{2009}', '🧾', '𝐀',
];

fn word() -> impl Strategy<Value = String> {
    prop_oneof![
        5 => "[a-zA-Z0-9.,]{1,14}",
        5 => "[а-щьюяА-ЩЬЮЯіїєІЇЄ]{1,14}",
        2 => proptest::collection::vec(select(SPECIAL), 1..4).prop_map(String::from_iter),
        1 => "[a-zа-я]{15,150}",
    ]
}

/// Words, with one or more spaces between them.
fn line() -> impl Strategy<Value = String> {
    let space = prop_oneof![8 => Just(" "), 1 => Just(""), 1 => Just("   ")];
    proptest::collection::vec((word(), space), 0..9)
        .prop_map(|words| words.into_iter().flat_map(|(w, s)| [w, s.into()]).collect())
}

/// A text of a `text` item, of several lines sometimes.
fn text() -> impl Strategy<Value = String> {
    proptest::collection::vec(line(), 1..4).prop_map(|lines| lines.join("\n"))
}

/// The left part of a pair, a name; its right part, a sum mostly.
fn pair() -> impl Strategy<Value = (String, String)> {
    let sum = prop_oneof![
        6 => "[0-9]{1,7}\\.[0-9]{2}( [А-Г])?",
        1 => "[0-9 ]{0,60}",
        1 => line(),
    ];
    (line(), sum)
}

fn align() -> impl Strategy<Value = Align> {
    select(&[Align::Left, Align::Center, Align::Right][..])
}

fn size() -> impl Strategy<Value = Size> {
    const ALL: [Size; 4] = [
        Size::Normal,
        Size::DoubleHeight,
        Size::DoubleWidth,
        Size::Double,
    ];
    select(&ALL[..])
}

fn qr_data() -> impl Strategy<Value = String> {
    prop_oneof![
        4 => "https://example\\.com/[a-z0-9&=?]{1,60}",
        2 => "[а-яіїє \n]{1,20}",
        // Across the length whose high byte is not zero.
        3 => "[0-9A-Za-z]{240,300}",
        1 => (2000..=2331usize).prop_map(|n| "7".repeat(n)),
    ]
}

/// An item every printer takes, a QR code aside.
fn good_item() -> impl Strategy<Value = Item> {
    prop_oneof![
        5 => (text(), align(), any::<bool>(), size())
            .prop_map(|(text, align, bold, size)| Item::Text { text, align, bold, size }),
        5 => (pair(), any::<bool>())
            .prop_map(|((left, right), bold)| Item::Pair { left, right, bold }),
        2 => prop_oneof![Just('-'), Just('='), Just('*'), select(SPECIAL)]
            .prop_map(|c| Item::Rule { ch: c.to_string() }),
        3 => (qr_data(), of(1..=16u8)).prop_map(|(data, size)| Item::Qr { data, size }),
        1 => any::<u8>().prop_map(|lines| Item::Feed { lines }),
        1 => Just(Item::Cut {}),
        1 => Just(Item::Drawer {}),
    ]
}

/// A text with a character that no printer may be given, or any at all.
fn wild_text() -> impl Strategy<Value = String> {
    let wild = prop_oneof![
        select(&['\u{1B}', '\u{1D}', '\0', '\u{7F}', '\u{9B}', '\t', '\r', '\u{98}'][..]),
        any::<char>(),
    ];
    (line(), wild, line()).prop_map(|(a, c, b)| format!("{a}{c}{b}"))
}

/// An item that is refused, or nearly so.
fn wild_item() -> impl Strategy<Value = Item> {
    prop_oneof![
        3 => wild_text().prop_map(|text| Item::Text {
            text,
            align: Align::Left,
            bold: false,
            size: Size::Normal,
        }),
        1 => (wild_text(), wild_text())
            .prop_map(|(left, right)| Item::Pair { left, right, bold: false }),
        1 => (line(), line())
            .prop_map(|(a, b)| Item::Pair { left: format!("{a}\n{b}"), right: b, bold: false }),
        1 => prop_oneof![Just(String::new()), wild_text()].prop_map(|ch| Item::Rule { ch }),
        2 => (
            prop_oneof![Just(0), 2332..2400usize, 1..9usize],
            of(prop_oneof![Just(0), 17..=255u8]),
        )
            .prop_map(|(n, size)| Item::Qr { data: "1".repeat(n), size }),
    ]
}

/// The items of a job nothing is wrong with, a letter the code page lacks aside.
pub fn good_items() -> impl Strategy<Value = Vec<Item>> {
    proptest::collection::vec(good_item(), 1..8)
}

/// The items of a job; one in four has an item that may well be refused.
pub fn items() -> impl Strategy<Value = Vec<Item>> {
    let wild = (good_items(), wild_item(), good_items()).prop_map(|(mut a, x, b)| {
        a.push(x);
        a.extend(b);
        a
    });
    prop_oneof![3 => good_items(), 1 => wild]
}

/// The same items as version 2 has them.
pub fn of_version_2(items: &[Item]) -> Vec<v2::Item> {
    items.iter().cloned().map(v2::Item::from).collect()
}

fn base() -> impl Strategy<Value = Base> {
    select(&[Base::Mm58, Base::Mm80][..])
}

/// A profile of a printer that takes commands; all of it is valid.
pub fn profile() -> impl Strategy<Value = Profile> {
    let paper = (
        base(),
        of(prop_oneof![Just(16), 16..=128u16]),
        of(select(CodePage::ALL.to_vec())),
        of(any::<u8>()),
        of(select(&[Cut::None, Cut::Partial, Cut::Full][..])),
        of(prop_oneof![4 => Just(v2::Qr::Native), 1 => Just(v2::Qr::None)]),
    );
    let around = (
        of(1..=16u8),
        of(any::<bool>()),
        of(any::<u8>()),
        of(any::<u8>()),
        of(any::<bool>()),
        of(select(&[Unencodable::Substitute, Unencodable::Refuse][..])),
    );
    (paper, around).prop_map(|(paper, around)| {
        let (base, chars_per_line, page, code_page_number, cut, qr) = paper;
        let (qr_size, drawer, feed_before, feed_after, cut_after, unencodable) = around;
        Profile {
            chars_per_line,
            code_page: page.map(|p| p.name().to_string()),
            code_page_number,
            cut,
            qr,
            qr_size,
            drawer,
            feed_before,
            feed_after,
            cut_after,
            unencodable,
            ..Profile::of(base)
        }
    })
}

/// A profile with the contract's defaults filled in.
#[derive(Debug, Clone)]
pub struct Sheet {
    pub width: usize,
    pub page: CodePage,
    pub number: u8,
    pub cut: Cut,
    pub has_qr: bool,
    pub qr_size: u8,
    pub drawer: bool,
    pub feed_before: u8,
    pub feed_after: u8,
    pub cut_after: bool,
    pub substitutes: bool,
}

impl From<&Profile> for Sheet {
    fn from(p: &Profile) -> Sheet {
        let (width, cut, qr_size) = match p.base {
            Base::Mm58 => (32, Cut::None, 5),
            Base::Mm80 => (48, Cut::Partial, 6),
        };
        let page = p.code_page.as_deref().unwrap_or("cp866");
        let (page, number) = match page {
            "cp866" => (CodePage::Cp866, 17),
            "cp1125" => (CodePage::Cp1125, 44),
            "cp1251" => (CodePage::Cp1251, 46),
            other => panic!("{other}"),
        };
        Sheet {
            width: p.chars_per_line.map_or(width, usize::from),
            page,
            number: p.code_page_number.unwrap_or(number),
            cut: p.cut.unwrap_or(cut),
            has_qr: p.qr != Some(v2::Qr::None),
            qr_size: p.qr_size.unwrap_or(qr_size),
            drawer: p.drawer.unwrap_or(false),
            feed_before: p.feed_before.unwrap_or(0),
            feed_after: p.feed_after.unwrap_or(0),
            cut_after: p.cut_after.unwrap_or(false),
            substitutes: p.unencodable != Some(Unencodable::Refuse),
        }
    }
}

/// Whether `page` has `c`.
pub fn has(page: CodePage, c: char) -> bool {
    (' '..='~').contains(&c) || (c != '\0' && page.high_half().contains(&c))
}

/// What the contract says is printed for a `c` that `has` does not have.
pub fn stand_in(c: char, has: impl Fn(char) -> bool) -> &'static str {
    let first = match c {
        'і' | 'ї' => "i",
        'І' | 'Ї' => "I",
        'є' => "e",
        'Є' => "E",
        'ґ' => "г",
        'Ґ' => "Г",
        '«' | '»' | '„' | '“' | '”' => "\"",
        '‘' | '’' | 'ʼ' => "'",
        '–' | '—' | '\u{2011}' | '\u{2212}' => "-",
        '…' => "...",
        '\u{A0}' | '\u{202F}' | '\u{2009}' => " ",
        '×' => "x",
        '№' => "N",
        '€' => "EUR",
        '₴' => "грн",
        _ => "?",
    };
    if first.chars().all(&has) {
        first
    } else if c == '₴' {
        "UAH"
    } else {
        "?"
    }
}
