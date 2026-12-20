//! Layout and bytes: golden bytes of one fixed job on both bases, `pair` at both widths, the
//! code page refusal, the test sheet's content.

use print_contract::{reason, Align, Base, Cut, Item, Method, Size, SkippedItem};
use print_service::caps::{Capabilities, Overrides};
use print_service::render::{pair_lines, render, ruler_units, test_sheet, text_lines};

fn hex(s: &str) -> Vec<u8> {
    s.split_whitespace()
        .map(|b| u8::from_str_radix(b, 16).unwrap())
        .collect()
}

fn caps(base: Base, o: Overrides) -> Capabilities {
    Capabilities::build(base, &o).unwrap()
}

/// The fixed job of the golden tests.
fn fixed_job() -> Vec<Item> {
    vec![
        Item::Text {
            text: "Чек".into(),
            align: Align::Center,
            bold: true,
            size: Size::Double,
        },
        Item::Text {
            text: "Хліб".into(),
            align: Align::Left,
            bold: false,
            size: Size::Normal,
        },
        Item::Rule { ch: "=".into() },
        Item::Pair {
            left: "Хліб".into(),
            right: "25.00".into(),
            bold: false,
        },
        Item::Qr {
            data: "1".into(),
            size: None,
        },
        Item::Feed { lines: 2 },
        Item::Cut {},
        Item::Drawer {},
    ]
}

#[test]
fn golden_bytes_58mm_cp1125_without_cutter_and_drawer() {
    let c = caps(
        Base::Mm58,
        Overrides {
            code_page: Some("cp1125".into()),
            ..Overrides::default()
        },
    );
    let r = render(&fixed_job(), &c).unwrap();
    let mut want = hex("1B 40 1B 74 2C");
    want.extend(hex("1B 61 01 1B 21 38 97 A5 AA 0A"));
    want.extend(hex("1B 61 00 1B 21 00 95 AB F7 A1 0A"));
    want.extend(hex("1B 61 00 1B 21 00"));
    want.extend([0x3D; 32]);
    want.extend(hex("0A"));
    want.extend(hex("1B 61 00 1B 21 00 95 AB F7 A1"));
    want.extend([0x20; 23]);
    want.extend(b"25.00\n");
    want.extend(hex("1B 61 01 \
         1D 28 6B 04 00 31 41 32 00 \
         1D 28 6B 03 00 31 43 05 \
         1D 28 6B 03 00 31 45 31 \
         1D 28 6B 04 00 31 50 30 31 \
         1D 28 6B 03 00 31 51 30 \
         1B 61 00"));
    want.extend(hex("1B 64 02"));
    assert_eq!(r.bytes, want);
    assert_eq!(
        r.skipped,
        vec![
            SkippedItem {
                index: 6,
                kind: "cut".into()
            },
            SkippedItem {
                index: 7,
                kind: "drawer".into()
            }
        ]
    );
}

#[test]
fn golden_bytes_80mm_cp1251_with_cutter_and_drawer() {
    let c = caps(
        Base::Mm80,
        Overrides {
            code_page: Some("cp1251".into()),
            drawer: Some(true),
            ..Overrides::default()
        },
    );
    let r = render(&fixed_job(), &c).unwrap();
    let mut want = hex("1B 40 1B 74 2E");
    want.extend(hex("1B 61 01 1B 21 38 D7 E5 EA 0A"));
    want.extend(hex("1B 61 00 1B 21 00 D5 EB B3 E1 0A"));
    want.extend(hex("1B 61 00 1B 21 00"));
    want.extend([0x3D; 48]);
    want.extend(hex("0A"));
    want.extend(hex("1B 61 00 1B 21 00 D5 EB B3 E1"));
    want.extend([0x20; 39]);
    want.extend(b"25.00\n");
    want.extend(hex("1B 61 01 \
         1D 28 6B 04 00 31 41 32 00 \
         1D 28 6B 03 00 31 43 06 \
         1D 28 6B 03 00 31 45 31 \
         1D 28 6B 04 00 31 50 30 31 \
         1D 28 6B 03 00 31 51 30 \
         1B 61 00"));
    want.extend(hex("1B 64 02"));
    want.extend(hex("1D 56 42 00"));
    want.extend(hex("1B 70 00 50 00"));
    assert_eq!(r.bytes, want);
    assert!(r.skipped.is_empty());
}

#[test]
fn a_full_cut_is_function_b_65() {
    let c = caps(
        Base::Mm80,
        Overrides {
            cut: Some(Cut::Full),
            ..Overrides::default()
        },
    );
    let r = render(&[Item::Cut {}], &c).unwrap();
    assert_eq!(r.bytes, hex("1B 40 1B 74 11 1D 56 41 00"));
}

#[test]
fn pair_fits_on_one_line_at_both_widths() {
    let want32 = format!("Bread{}25.00", " ".repeat(22));
    assert_eq!(pair_lines("Bread", "25.00", 32), vec![want32]);
    let want48 = format!("Bread{}25.00", " ".repeat(38));
    assert_eq!(pair_lines("Bread", "25.00", 48), vec![want48]);
    // Exactly the width: one space between.
    let left = "abcdefghijklmnopqrstuvwxyz";
    assert_eq!(pair_lines(left, "25.00", 32), vec![format!("{left} 25.00")]);
    let left = "abcdefghijklmnopqrstuvwxyzabcdefghijklmnop"; // 42
    assert_eq!(pair_lines(left, "25.00", 48), vec![format!("{left} 25.00")]);
    // Cyrillic counts in characters, not bytes.
    let line = &pair_lines("Хліб житній", "25.00", 32)[0];
    assert_eq!(line.chars().count(), 32);
    assert_eq!(line, &format!("Хліб житній{}25.00", " ".repeat(16)));
}

#[test]
fn pair_wraps_the_left_and_keeps_the_right_on_the_last_line() {
    assert_eq!(
        pair_lines("Milk chocolate with hazelnuts 90 g", "25.00", 32),
        vec![
            "Milk chocolate with hazelnuts 90".to_string(),
            format!("g{}25.00", " ".repeat(26)),
        ]
    );
    // The same pair fits at 48.
    assert_eq!(
        pair_lines("Milk chocolate with hazelnuts 90 g", "25.00", 48),
        vec![format!(
            "Milk chocolate with hazelnuts 90 g{}25.00",
            " ".repeat(9)
        )]
    );
    // The left fits the line alone but not with the right: its last line is wrapped narrower.
    let left = "Dark chocolate with hazelnuts and almonds 100 g";
    assert_eq!(
        pair_lines(left, "125.00", 48),
        vec![
            "Dark chocolate with hazelnuts and almonds".to_string(),
            format!("100 g{}125.00", " ".repeat(37)),
        ]
    );
    assert_eq!(
        pair_lines(left, "125.00", 32),
        vec![
            "Dark chocolate with hazelnuts".to_string(),
            format!("and almonds 100 g{}125.00", " ".repeat(9)),
        ]
    );
}

#[test]
fn a_right_part_too_long_to_share_a_line_goes_on_its_own() {
    let right = "r".repeat(31);
    assert_eq!(
        pair_lines("Total", &right, 32),
        vec!["Total".to_string(), format!(" {right}")]
    );
}

#[test]
fn double_width_text_wraps_at_half_the_line() {
    assert_eq!(
        text_lines("abcd efgh ijkl mnop", 16),
        vec!["abcd efgh ijkl", "mnop"]
    );
    let c = caps(Base::Mm58, Overrides::default());
    let item = Item::Text {
        text: "abcd efgh ijkl mnop".into(),
        align: Align::Left,
        bold: false,
        size: Size::DoubleWidth,
    };
    let r = render(&[item], &c).unwrap();
    let mut want = hex("1B 40 1B 74 11 1B 61 00 1B 21 20");
    want.extend(b"abcd efgh ijkl\nmnop\n");
    assert_eq!(r.bytes, want);
}

#[test]
fn a_character_outside_the_code_page_is_refused_with_its_item_and_character() {
    let c = caps(Base::Mm58, Overrides::default()); // cp866: no Ukrainian і
    let items = vec![
        Item::Text {
            text: "Хлеб".into(),
            align: Align::Left,
            bold: false,
            size: Size::Normal,
        },
        Item::Pair {
            left: "Хліб".into(),
            right: "1".into(),
            bold: false,
        },
    ];
    let e = render(&items, &c).unwrap_err();
    assert_eq!(e.code, reason::CHAR_NOT_IN_CODE_PAGE);
    assert_eq!(e.item_index, Some(1));
    assert_eq!(e.character, Some('і'));
    assert!(e.text.contains("U+0456"), "{}", e.text);
    assert!(e.text.contains("cp866"), "{}", e.text);

    // A control character is refused too (it would reach the printer as a command).
    let items = vec![Item::Text {
        text: "a\u{1B}p".into(),
        align: Align::Left,
        bold: false,
        size: Size::Normal,
    }];
    let e = render(&items, &c).unwrap_err();
    assert_eq!(e.character, Some('\u{1B}'));
}

#[test]
fn bad_items_are_refused_with_their_index() {
    let c = caps(Base::Mm80, Overrides::default());
    let rule = Item::Rule { ch: "=-".into() };
    let e = render(&[rule], &c).unwrap_err();
    assert_eq!((e.code, e.item_index), (reason::BAD_ITEM, Some(0)));
    let qr = Item::Qr {
        data: String::new(),
        size: None,
    };
    let e = render(&[Item::Feed { lines: 1 }, qr], &c).unwrap_err();
    assert_eq!((e.code, e.item_index), (reason::BAD_ITEM, Some(1)));
    let qr = Item::Qr {
        data: "x".into(),
        size: Some(17),
    };
    assert_eq!(render(&[qr], &c).unwrap_err().code, reason::BAD_ITEM);
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

#[test]
fn the_test_sheet_has_the_ruler_and_the_ukrainian_letters_in_the_printers_code_page() {
    let c = caps(
        Base::Mm58,
        Overrides {
            code_page: Some("cp1251".into()),
            ..Overrides::default()
        },
    );
    let r = render(&test_sheet("front", Method::EscposTcp, &c), &c).unwrap();
    assert!(contains(&r.bytes, ruler_units(32).as_bytes()));
    // А Б В Г Ґ Д Е Є Ж З И І Ї Й К Л in windows-1251.
    assert!(contains(
        &r.bytes,
        &hex("C0 C1 C2 C3 A5 C4 C5 AA C6 C7 C8 B2 AF C9 CA CB")
    ));
    // а б в г ґ д е є ж з и і ї й.
    assert!(contains(
        &r.bytes,
        &hex("E0 E1 E2 E3 B4 E4 E5 BA E6 E7 E8 B3 BF E9")
    ));
    assert!(contains(&r.bytes, b"code page: cp1251, number 46"));
    assert!(contains(&r.bytes, b"front"));
    assert!(!contains(&r.bytes, b"not in cp1251"));
    // A QR (the printer has one); the cut is skipped (no cutter on the 58 mm base).
    assert!(contains(&r.bytes, &hex("1D 28 6B 03 00 31 51 30")));
    assert_eq!(r.skipped.len(), 1);
    assert_eq!(r.skipped[0].kind, "cut");

    // 80 mm, cp866: the ruler is 48 wide, є is there, і and ґ are listed by code.
    let c = caps(
        Base::Mm80,
        Overrides {
            qr: Some(print_contract::Qr::None),
            ..Overrides::default()
        },
    );
    let r = render(&test_sheet("back", Method::File, &c), &c).unwrap();
    assert!(contains(&r.bytes, ruler_units(48).as_bytes()));
    // А Б В Г Д Е Є Ж З И Ї Й in cp866 (no Ґ, no І).
    assert!(contains(
        &r.bytes,
        &hex("80 81 82 83 84 85 F2 86 87 88 F4 89")
    ));
    assert!(contains(
        &r.bytes,
        b"not in cp866: U+0490 U+0406 U+0491 U+0456"
    ));
    assert!(!contains(&r.bytes, &hex("1D 28 6B")));
    assert!(contains(&r.bytes, &hex("1D 56 42 00")));
    assert!(r.skipped.is_empty());
}
