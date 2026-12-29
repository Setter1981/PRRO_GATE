//! Jobs and printers' profiles, and what the contract's tables say of a character — written out here
//! again, not taken from the service.

use std::ops::{Range, RangeInclusive};

use print_contract::v2::{
    self, Barcode, BarcodeText, Beep, Cell, Column, DensityCommand, Images, Profile, StatusQuery,
    StoredLogo, StuckJob, Unencodable,
};
use print_contract::{Align, Base, Cut, Item, Size};
use print_service::codepage::CodePage;
use proptest::collection::vec;
use proptest::option::{of, weighted};
use proptest::prelude::*;
use proptest::sample::select;

use crate::images::image;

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

/// An item every printer takes, a QR code aside. (Boxed, as the others that much is built of: whole
/// they are larger than a test's stack.)
fn good_item() -> BoxedStrategy<Item> {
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
    .boxed()
}

/// A text with a character that no printer may be given, or any at all.
fn wild_text() -> impl Strategy<Value = String> {
    let wild = prop_oneof![
        select(&['\u{1B}', '\u{1D}', '\0', '\u{7F}', '\u{9B}', '\t', '\r', '\u{98}'][..]),
        any::<char>(),
    ];
    (line(), wild, line()).prop_map(|(a, c, b)| format!("{a}{c}{b}"))
}

/// Control characters and nothing else: not seen, and yet not to be lost.
fn unseen() -> impl Strategy<Value = String> {
    "[\t\r\n\x1B\x0B\x7F\u{85}]{1,3}"
}

/// Whether nothing but control characters is in `text`.
fn is_unseen(text: &str) -> bool {
    !text.is_empty() && text.chars().all(char::is_control)
}

/// Whether a job has such a text or cell.
pub fn has_unseen(items: &[v2::Item]) -> bool {
    items.iter().any(|item| match item {
        v2::Item::Text { text, .. } => is_unseen(text),
        v2::Item::Table { rows, .. } => rows.iter().flatten().any(|cell| is_unseen(&cell.text)),
        _ => false,
    })
}

/// A row whose every cell is such, or every one but a sum that goes under it.
fn unseen_table() -> impl Strategy<Value = v2::Item> {
    let columns = columns(2..5, 1..=3, true);
    (columns, vec(unseen(), 5), any::<[bool; 3]>()).prop_map(|(columns, texts, flags)| {
        let [with_sum, nowrap, condensed] = flags;
        let cells = texts.into_iter().take(columns.len());
        let mut row: Vec<Cell> = cells
            .map(|text| Cell {
                text,
                bold: false,
                nowrap,
            })
            .collect();
        if with_sum {
            row[0] = Cell {
                // Wider than any column but on the widest lines.
                text: "1 250 000.00".into(),
                bold: true,
                nowrap: true,
            };
        }
        v2::Item::Table {
            columns,
            rows: vec![row],
            condensed,
        }
    })
}

/// An item that is refused, or nearly so.
fn wild_item() -> BoxedStrategy<Item> {
    prop_oneof![
        1 => unseen().prop_map(|text| Item::Text {
            text,
            align: Align::Left,
            bold: false,
            size: Size::Normal,
        }),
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
    .boxed()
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

fn barcode() -> impl Strategy<Value = v2::Item> {
    let data = prop_oneof![
        2 => "[ -~]{1,48}",
        2 => "[0-9]{1,48}",
        // Short ones, which fit any paper; runs of digits at the beginning, in the middle, at the end.
        4 => "[A-Z]{0,2}[0-9]{1,8}",
        2 => "[0-9]{1,5}[A-Za-z{-]{1,2}[0-9]{1,5}",
        3 => "[A-Z][0-9]{1,9}[A-Z]",
    ];
    let text = of(select(&[BarcodeText::Below, BarcodeText::None][..]));
    (data, of(v2::BARCODE_HEIGHTS), text).prop_map(|(data, height, text)| v2::Item::Barcode {
        data,
        height,
        text,
    })
}

/// A QR code too large for a narrow paper; the control characters in it are no text's.
fn large_qr() -> impl Strategy<Value = v2::Item> {
    let data = "[а-яіґ☺\x1B\t\r\n]{700,1100}";
    (data, of(1..=16u8)).prop_map(|(data, size)| v2::Item::Qr { data, size })
}

/// A text of all that version 2 has for one.
fn text_2() -> impl Strategy<Value = v2::Item> {
    let scale = || weighted(0.8, v2::TEXT_SCALES);
    let looks = (align(), any::<[bool; 4]>(), (scale(), scale()));
    (line(), looks).prop_map(|(text, (align, flags, (width, height)))| v2::Item::Text {
        text,
        align,
        bold: flags[0],
        size: None,
        condensed: flags[1],
        width,
        height,
        underline: flags[2],
        inverse: flags[3],
    })
}

/// So many columns, each of a width or of a share.
fn columns(
    many: Range<usize>,
    each: RangeInclusive<u16>,
    by_share: bool,
) -> impl Strategy<Value = Vec<Column>> {
    let column = (each, align()).prop_map(move |(n, align)| Column {
        width: (!by_share).then_some(n),
        share: by_share.then_some(n),
        align,
    });
    vec(column, many)
}

/// A name, of several lines sometimes, or a sum that is not to be broken.
fn cell() -> impl Strategy<Value = Cell> {
    let word = prop_oneof![
        6 => "[a-zа-яіґ.]{1,12}",
        1 => "[a-z]{13,40}",
        1 => select(SPECIAL).prop_map(String::from),
    ];
    let name = vec(word, 0..5).prop_map(|words| words.join(" "));
    let sum = "[0-9]{1,3}( [0-9]{3}){0,2}\\.[0-9]{2}( ₴)?";
    let text = prop_oneof![
        5 => (name, any::<bool>()).prop_map(|(name, two)| if two { name.replacen(' ', "\n", 1) } else { name }),
        3 => sum,
    ];
    (text, any::<[bool; 2]>()).prop_map(|(text, [bold, whole])| Cell {
        nowrap: whole && !text.contains('\n'),
        text,
        bold,
    })
}

fn table(columns: impl Strategy<Value = Vec<Column>>) -> impl Strategy<Value = v2::Item> {
    let rows = vec(vec(cell(), 8), 1..4);
    (columns, rows, any::<bool>()).prop_map(|(columns, mut rows, condensed)| {
        for row in &mut rows {
            row.truncate(columns.len());
        }
        v2::Item::Table {
            columns,
            rows,
            condensed,
        }
    })
}

/// Columns that fit the narrowest line there is, 16 characters.
fn narrow_columns() -> impl Strategy<Value = Vec<Column>> {
    prop_oneof![
        3 => columns(1..5, 1..=3, true),
        1 => columns(5..9, 1..=1, true),
        2 => columns(1..4, 1..=4, false),
    ]
}

/// A table that may be too wide, or has a letter that may not be printed.
fn wild_table() -> BoxedStrategy<v2::Item> {
    let wide = prop_oneof![columns(1..9, 1..=30, false), columns(1..9, 1..=500, true)];
    let wild = (table(narrow_columns()), wild_text(), any::<bool>());
    let wild = wild.prop_map(|(mut table, text, nowrap)| {
        if let v2::Item::Table { rows, .. } = &mut table {
            let cell = rows.last_mut().and_then(|row| row.last_mut());
            *cell.unwrap() = Cell {
                text,
                bold: false,
                nowrap,
            };
        }
        table
    });
    prop_oneof![2 => table(wide), 1 => wild].boxed()
}

/// An item of version 2 nothing is wrong with: those of version 1, in the small font sometimes, more
/// QR codes, and all that version 1 has not.
fn good_item_2() -> BoxedStrategy<v2::Item> {
    let of_version_1 = (good_item(), any::<bool>()).prop_map(|(item, small)| {
        let mut item = v2::Item::from(item);
        if let v2::Item::Text { condensed, .. } | v2::Item::Pair { condensed, .. } = &mut item {
            *condensed = small;
        }
        item
    });
    let qr = (qr_data(), of(1..=16u8)).prop_map(|(data, size)| v2::Item::Qr { data, size });
    let width = of(prop_oneof![1..=60u16, 200..=1300u16]);
    let image = (image(), align(), width).prop_map(|(data, align, width_dots)| v2::Item::Image {
        data,
        align,
        width_dots,
    });
    let logo = of(1..=255u8).prop_map(|number| v2::Item::Logo { number });
    prop_oneof![
        12 => of_version_1,
        5 => barcode(),
        4 => qr,
        2 => large_qr(),
        5 => text_2(),
        4 => table(narrow_columns()),
        4 => image,
        4 => logo,
    ]
    .boxed()
}

/// [`good_items`] of version 2.
pub fn good_items_2() -> impl Strategy<Value = Vec<v2::Item>> {
    proptest::collection::vec(good_item_2(), 1..8)
}

/// [`items`] of version 2.
pub fn items_2() -> impl Strategy<Value = Vec<v2::Item>> {
    let wild = prop_oneof![
        3 => wild_item().prop_map(v2::Item::from),
        1 => wild_table(),
        3 => unseen_table(),
    ];
    let wild =
        (good_items_2(), wild, good_items_2()).prop_map(|(a, x, b)| [a, vec![x], b].concat());
    prop_oneof![3 => good_items_2(), 1 => wild]
}

fn base() -> impl Strategy<Value = Base> {
    select(&[Base::Mm58, Base::Mm80][..])
}

/// How dark, by which command.
fn density() -> impl Strategy<Value = (Option<DensityCommand>, Option<i16>)> {
    prop_oneof![
        2 => Just((None, None)),
        1 => Just((Some(DensityCommand::None), None)),
        2 => (-6..=8i16).prop_map(|n| (Some(DensityCommand::GsParenK), Some(n))),
        2 => (0..=255i16).prop_map(|n| (Some(DensityCommand::Dc2Hash), Some(n))),
    ]
}

/// A profile with all that version 2 has.
pub fn profile_2() -> BoxedStrategy<Profile> {
    let qr = prop_oneof![
        2 => Just(v2::Qr::Native),
        6 => Just(v2::Qr::Raster),
        6 => Just(v2::Qr::BitImage),
        1 => Just(v2::Qr::None),
    ];
    const BARCODES: &[Barcode] = &[
        Barcode::Native,
        Barcode::Raster,
        Barcode::Raster,
        Barcode::None,
    ];
    let more = (
        weighted(0.9, qr),
        weighted(0.8, prop_oneof![Just(200), 200..=400u16, 200..=1200u16]),
        weighted(0.8, select(BARCODES)),
        of(prop_oneof![Just(16), 16..=128u16]),
        weighted(0.8, select(&[Beep::None, Beep::Bel, Beep::EscB][..])),
        density(),
    );
    const LOGOS: &[StoredLogo] = &[StoredLogo::None, StoredLogo::FsP, StoredLogo::GsParenL];
    let of_items = (
        weighted(0.8, prop_oneof![1..=3u8, v2::TEXT_SCALES]),
        weighted(0.3, select(&[Images::Picture, Images::None][..])),
        weighted(0.8, select(LOGOS)),
        of(select(&[StatusQuery::None, StatusQuery::DleEot][..])),
        of(any::<bool>()),
        of(prop_oneof![2 => Just(0), 1 => Just(200), 3 => 200..=1200u16]),
        of(select(&[StuckJob::Leave, StuckJob::Cancel][..])),
    );
    let whole = (profile(), more, of_items).prop_map(|(p, more, of_items)| {
        let (qr, dots_per_line, barcode, chars_per_line_condensed, beep, density) = more;
        let (max_text_scale, image, stored_logo, status, check_before_print, area, stuck) =
            of_items;
        Profile {
            qr,
            dots_per_line,
            print_area_dots: area,
            barcode,
            chars_per_line_condensed,
            beep,
            density_command: density.0,
            density: density.1,
            max_text_scale,
            image,
            stored_logo,
            status,
            check_before_print,
            queue_stuck_job: stuck,
            ..p
        }
    });
    whole.boxed()
}

/// A profile of a printer that takes commands, with what version 1 has too; all of it is valid.
pub fn profile() -> BoxedStrategy<Profile> {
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
    let whole = (paper, around).prop_map(|(paper, around)| {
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
    });
    whole.boxed()
}

/// A profile with the contract's defaults filled in.
#[derive(Debug, Clone)]
pub struct Sheet {
    pub width: usize,
    /// In the small font.
    pub condensed: usize,
    pub dots: usize,
    pub dots_of_the_base: usize,
    /// The width of the paper the printer is told.
    pub print_area: Option<u16>,
    pub page: CodePage,
    pub number: u8,
    pub cut: Cut,
    pub has_qr: bool,
    pub qr: v2::Qr,
    pub qr_size: u8,
    pub barcode: Barcode,
    pub beep: Beep,
    pub density: Option<(DensityCommand, i16)>,
    pub max_scale: u8,
    pub images: bool,
    pub logo: StoredLogo,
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
        let (condensed, dots) = match p.base {
            Base::Mm58 => (42, 384),
            Base::Mm80 => (64, 576),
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
            condensed: p.chars_per_line_condensed.map_or(condensed, usize::from),
            dots: p.dots_per_line.map_or(dots, usize::from),
            dots_of_the_base: dots,
            print_area: match (p.print_area_dots, p.base) {
                (Some(0), _) | (None, Base::Mm80) => None,
                (None, Base::Mm58) => Some(p.dots_per_line.unwrap_or(384)),
                (told, _) => told,
            },
            page,
            number: p.code_page_number.unwrap_or(number),
            cut: p.cut.unwrap_or(cut),
            has_qr: p.qr != Some(v2::Qr::None),
            qr: p.qr.unwrap_or(v2::Qr::Native),
            qr_size: p.qr_size.unwrap_or(qr_size),
            barcode: p.barcode.unwrap_or(Barcode::Native),
            beep: p.beep.unwrap_or(Beep::None),
            density: p.density_command.zip(p.density),
            max_scale: p.max_text_scale.unwrap_or(8),
            images: p.image != Some(Images::None),
            logo: p.stored_logo.unwrap_or(StoredLogo::None),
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
