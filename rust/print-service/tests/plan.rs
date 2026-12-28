//! The layout shared by every method, and the drawing plan of a `windows_driver` printer: golden
//! command lists on 58 mm / 80 mm paper at 203 dpi, pages, margins, the QR read back from the
//! plan's rectangles. Pure: every platform.

use print_contract::{reason, Align, Base, Item, Size, SkippedItem};
use print_service::caps::{Capabilities, Overrides};
use print_service::plan::{
    font_box, metrics, mm10_to_px, plan, qr_matrix, Cmd, FontBox, Grid, Metrics, PageInfo,
    PlanError, QrMatrix,
};
use print_service::render::{drawing_layout, layout, render, Block, Layout, Look};

/// The fixed job of the golden tests (`tests/render_bytes.rs`).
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

fn driver(base: Base) -> Capabilities {
    Capabilities::for_driver(base, None).unwrap()
}

fn text_item(t: &str) -> Item {
    Item::Text {
        text: t.into(),
        align: Align::Left,
        bold: false,
        size: Size::Normal,
    }
}

fn page(w: u32, h: u32, dpi: u32, custom: bool) -> PageInfo {
    PageInfo {
        printable_w: w,
        printable_h: h,
        dpi_x: dpi,
        dpi_y: dpi,
        custom_length: custom,
    }
}

/// 58 mm paper: 48 mm printable, 384 dots at 203 dpi; 80 mm: 72 mm, 576 dots.
const W58: u32 = 384;
const W80: u32 = 576;

fn grid(cpl: u16) -> Grid {
    Grid {
        chars_per_line: cpl,
        margin_left: 0,
        margin_right: 0,
    }
}

fn text(x: u32, y: u32, cell_w: u32, cell_h: u32, bold: bool, t: &str) -> Cmd {
    Cmd::Text {
        x,
        y,
        cell_w,
        cell_h,
        bold,
        white: false,
        text: t.into(),
    }
}

fn rect(x: u32, y: u32, w: u32, h: u32) -> Cmd {
    Cmd::Rect { x, y, w, h }
}

fn planned(items: &[Item], caps: &Capabilities, page: &PageInfo, grid: &Grid) -> Vec<Cmd> {
    let l = drawing_layout(items, caps).unwrap();
    plan(&l, page, grid).unwrap().cmds
}

/// The modules the rectangles `rects` paint, for a QR of `n` modules a side whose top-left module
/// is at `(qx, qy)`, each `mx` × `my` pixels. Every rectangle must lie on whole modules of one row.
fn modules_of(rects: &[Cmd], n: u32, qx: u32, qy: u32, mx: u32, my: u32) -> Vec<Vec<bool>> {
    let mut m = vec![vec![false; n as usize]; n as usize];
    for r in rects {
        let Cmd::Rect { x, y, w, h } = *r else {
            panic!("not a rectangle among the QR's: {r:?}")
        };
        assert!(
            x >= qx && y >= qy,
            "{r:?} is outside the QR at ({qx}, {qy})"
        );
        assert_eq!((x - qx) % mx, 0, "{r:?} does not start on a module");
        assert_eq!(w % mx, 0, "{r:?} is not whole modules wide");
        assert_eq!((y - qy) % my, 0, "{r:?} does not start on a row");
        assert_eq!(h, my, "{r:?} is not one row high");
        let (row, col) = ((y - qy) / my, (x - qx) / mx);
        for c in col..col + w / mx {
            assert!(c < n && row < n, "{r:?} is outside the QR");
            assert!(!m[row as usize][c as usize], "{r:?} paints a module twice");
            m[row as usize][c as usize] = true;
        }
    }
    m
}

fn matrix(code: &QrMatrix) -> Vec<Vec<bool>> {
    (0..code.width)
        .map(|y| (0..code.width).map(|x| code.dark(x, y)).collect())
        .collect()
}

// ── the layout, shared ───────────────────────────────────────────────────────

#[test]
fn the_layout_of_the_fixed_job_is_the_grid_every_method_prints() {
    let caps = Capabilities::build(
        Base::Mm80,
        &Overrides {
            code_page: Some("cp1251".into()),
            drawer: Some(true),
            ..Overrides::default()
        },
    )
    .unwrap();
    let l = layout(&fixed_job(), &caps).unwrap();
    let want = Layout {
        chars_per_line: 48,
        blocks: vec![
            Block::Lines {
                index: 0,
                align: Align::Center,
                bold: true,
                size: Size::Double,
                condensed: None,
                look: Look::default(),
                lines: vec!["Чек".into()],
            },
            Block::Lines {
                index: 1,
                align: Align::Left,
                bold: false,
                size: Size::Normal,
                condensed: None,
                look: Look::default(),
                lines: vec!["Хліб".into()],
            },
            Block::Rule {
                index: 2,
                ch: '=',
                line: "=".repeat(48),
            },
            Block::Lines {
                index: 3,
                align: Align::Left,
                bold: false,
                size: Size::Normal,
                condensed: None,
                look: Look::default(),
                lines: vec![format!("Хліб{}25.00", " ".repeat(39))],
            },
            Block::Qr {
                index: 4,
                data: "1".into(),
                size: 6,
            },
            Block::Feed { lines: 2 },
            Block::Cut {
                kind: print_contract::Cut::Partial,
            },
            Block::Drawer,
        ],
        skipped: vec![],
    };
    assert_eq!(l, want);
    // The driver's layout of the same job: the same lines, the cut and drawer skipped.
    let d = drawing_layout(&fixed_job(), &driver(Base::Mm80)).unwrap();
    assert_eq!(d.blocks[..6], want.blocks[..6]);
    assert_eq!(d.blocks.len(), 6);
    assert_eq!(
        d.skipped,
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
fn the_driver_layout_is_not_held_to_a_code_page_but_refuses_controls_and_emoji() {
    // cp866 has no Ukrainian і: the bytes are refused, the drawing is not.
    let caps = driver(Base::Mm58);
    let items = vec![text_item("Хліб і ґудзик")];
    assert_eq!(
        render(&items, &caps).unwrap_err().code,
        reason::CHAR_NOT_IN_CODE_PAGE
    );
    assert!(drawing_layout(&items, &caps).is_ok());

    let items = vec![text_item("ok"), text_item("a\u{7}b")];
    let e = drawing_layout(&items, &caps).unwrap_err();
    assert_eq!(e.code, reason::CHAR_NOT_IN_CODE_PAGE);
    assert_eq!((e.item_index, e.character), (Some(1), Some('\u{7}')));
    assert!(e.text.contains("U+0007"), "{}", e.text);

    let items = vec![Item::Pair {
        left: "Кава ☕".into(),
        right: "😀".into(),
        bold: false,
    }];
    let e = drawing_layout(&items, &caps).unwrap_err();
    assert_eq!((e.item_index, e.character), (Some(0), Some('😀')));
    assert!(e.text.contains("U+1F600"), "{}", e.text);
    // A rule's character too; a "\n" in text only ends a line.
    let e = drawing_layout(&[Item::Rule { ch: "\t".into() }], &caps).unwrap_err();
    assert_eq!(e.character, Some('\t'));
    assert!(drawing_layout(&[text_item("a\nb")], &caps).is_ok());
    // The layout's own refusals stay.
    let e = drawing_layout(&[Item::Rule { ch: "ab".into() }], &caps).unwrap_err();
    assert_eq!((e.code, e.item_index), (reason::BAD_ITEM, Some(0)));
}

// ── the grid on the page ─────────────────────────────────────────────────────

#[test]
fn the_cell_fits_exactly_the_characters_per_line_and_the_remainder_centres_the_grid() {
    let rows = [
        // page width, dpi x / y, chars a line, margins (0.1 mm) → metrics
        ((W58, 203, 203), (32, 0, 0), (0, 384, 12, 24)),
        ((W80, 203, 203), (48, 0, 0), (0, 576, 12, 24)),
        // A chars_per_line override: 576 / 42 = 13, 30 px left over → 15 each side.
        ((W80, 203, 203), (42, 0, 0), (15, 546, 13, 26)),
        // A driver that reports 600 px: 600 / 48 = 12, 24 px left over.
        ((600, 203, 203), (48, 0, 0), (12, 576, 12, 24)),
        // Margins 2.5 mm each side at 203 dpi = 20 px each: 344 / 32 = 10, 24 left over.
        ((W58, 203, 203), (32, 25, 25), (32, 320, 10, 20)),
        // A left margin only (5 mm = 40 px): 344 / 32 = 10; 40 + 12.
        ((W58, 203, 203), (32, 50, 0), (52, 320, 10, 20)),
        // 300 dpi, 72 mm = 850 px: 850 / 48 = 17, 34 left over.
        ((850, 300, 300), (48, 0, 0), (17, 816, 17, 34)),
        // Twice the vertical resolution: the cell is still 2:1 in millimetres.
        ((W80, 203, 406), (48, 0, 0), (0, 576, 12, 48)),
    ];
    for ((w, dx, dy), (cpl, ml, mr), (gx, gw, cw, ch)) in rows {
        let p = PageInfo {
            printable_w: w,
            printable_h: 2000,
            dpi_x: dx,
            dpi_y: dy,
            custom_length: false,
        };
        let g = Grid {
            chars_per_line: cpl,
            margin_left: ml,
            margin_right: mr,
        };
        assert_eq!(
            metrics(&p, &g).unwrap(),
            Metrics {
                grid_x: gx,
                grid_w: gw,
                cell_w: cw,
                cell_h: ch
            },
            "page {w} px at {dx}x{dy} dpi, {cpl} a line, margins {ml}/{mr}"
        );
    }
    assert_eq!(mm10_to_px(25, 203), 20);
    assert_eq!(mm10_to_px(100, 203), 80);
    assert_eq!(mm10_to_px(0, 203), 0);
    // A page too narrow for the grid is said so, not drawn tiny.
    let e = metrics(&page(100, 2000, 203, false), &grid(48)).unwrap_err();
    assert!(e.contains("100 px"), "{e}");
    assert!(matches!(
        plan(
            &drawing_layout(&[text_item("x")], &driver(Base::Mm80)).unwrap(),
            &page(100, 2000, 203, false),
            &grid(48)
        ),
        Err(PlanError::Page(_))
    ));
}

#[test]
fn the_font_is_a_little_smaller_than_its_cell() {
    assert_eq!(
        font_box(12, 24),
        FontBox {
            w: 10,
            h: 22,
            dx: 1,
            dy: 1
        }
    );
    assert_eq!(
        font_box(24, 48),
        FontBox {
            w: 20,
            h: 44,
            dx: 2,
            dy: 2
        }
    );
    assert_eq!(
        font_box(4, 8),
        FontBox {
            w: 3,
            h: 7,
            dx: 0,
            dy: 0
        }
    );
}

// ── golden plans ─────────────────────────────────────────────────────────────

#[test]
fn golden_plan_58mm_203dpi() {
    let l = drawing_layout(&fixed_job(), &driver(Base::Mm58)).unwrap();
    let p = plan(&l, &page(W58, 2000, 203, false), &grid(32)).unwrap();
    let head = [
        text(156, 0, 24, 48, true, "Чек"),
        text(0, 48, 12, 24, false, "Хліб"),
        rect(0, 81, 384, 2),
        rect(0, 85, 384, 2),
        text(
            0,
            96,
            12,
            24,
            false,
            &format!("Хліб{}25.00", " ".repeat(23)),
        ),
    ];
    assert_eq!(p.cmds[..5], head[..]);
    // The QR: version 1 (21 modules), module 5 (the 58 mm default), centred: (384 − 105) / 2;
    // its quiet zone of 4 modules above it.
    let code = qr_matrix("1").unwrap();
    assert_eq!(code.width, 21);
    assert_eq!(
        modules_of(&p.cmds[5..], 21, 139, 120 + 20, 5, 5),
        matrix(&code)
    );
    // Laid end to end: 48 + 24 + 24 + 24 + (21 + 8) × 5 + 2 feed lines × 24.
    assert_eq!(p.length, 313);
    assert_eq!(p.pages, 1);
    assert_eq!(
        p.metrics,
        Metrics {
            grid_x: 0,
            grid_w: 384,
            cell_w: 12,
            cell_h: 24
        }
    );
}

#[test]
fn golden_plan_80mm_203dpi() {
    let l = drawing_layout(&fixed_job(), &driver(Base::Mm80)).unwrap();
    let p = plan(&l, &page(W80, 2000, 203, false), &grid(48)).unwrap();
    let head = [
        text(252, 0, 24, 48, true, "Чек"),
        text(0, 48, 12, 24, false, "Хліб"),
        rect(0, 81, 576, 2),
        rect(0, 85, 576, 2),
        text(
            0,
            96,
            12,
            24,
            false,
            &format!("Хліб{}25.00", " ".repeat(39)),
        ),
    ];
    assert_eq!(p.cmds[..5], head[..]);
    let code = qr_matrix("1").unwrap();
    assert_eq!(
        modules_of(&p.cmds[5..], 21, 225, 120 + 24, 6, 6),
        matrix(&code)
    );
    assert_eq!(p.length, 120 + 29 * 6 + 48);
    assert_eq!(p.pages, 1);
}

#[test]
fn bold_double_and_alignment() {
    let caps = driver(Base::Mm80);
    let item = |t: &str, align, bold, size| Item::Text {
        text: t.into(),
        align,
        bold,
        size,
    };
    let items = vec![
        item("AB", Align::Center, true, Size::Double),
        item("AB", Align::Right, false, Size::DoubleHeight),
        item("AB", Align::Left, true, Size::DoubleWidth),
        item("AB", Align::Center, false, Size::Normal),
        // Double width wraps at half the line: 25 letters are 24 + 1.
        item(&"x".repeat(25), Align::Left, false, Size::DoubleWidth),
        // An empty line takes its place and draws nothing.
        item("", Align::Left, false, Size::Normal),
        item("z", Align::Right, false, Size::Normal),
    ];
    let cmds = planned(&items, &caps, &page(W80, 2000, 203, false), &grid(48));
    assert_eq!(
        cmds,
        vec![
            text((576 - 48) / 2, 0, 24, 48, true, "AB"),
            text(576 - 24, 48, 12, 48, false, "AB"),
            text(0, 96, 24, 24, true, "AB"),
            text((576 - 24) / 2, 120, 12, 24, false, "AB"),
            text(0, 144, 24, 24, false, &"x".repeat(24)),
            text(0, 168, 24, 24, false, "x"),
            text(576 - 12, 216, 12, 24, false, "z"),
        ]
    );
}

#[test]
fn a_rule_of_dashes_is_one_line_of_equals_two_and_of_another_character_that_character() {
    let caps = driver(Base::Mm58);
    let rule = |c: &str| Item::Rule { ch: c.into() };
    let cmds = planned(
        &[rule("-"), rule("="), rule("*")],
        &caps,
        &page(W58, 2000, 203, false),
        &grid(32),
    );
    assert_eq!(
        cmds,
        vec![
            rect(0, 11, 384, 2),
            rect(0, 24 + 9, 384, 2),
            rect(0, 24 + 13, 384, 2),
            text(0, 48, 12, 24, false, &"*".repeat(32)),
        ]
    );
}

#[test]
fn margins_and_a_chars_per_line_override_move_and_size_the_grid() {
    let items = vec![text_item("Хліб"), Item::Rule { ch: "-".into() }];
    let caps = driver(Base::Mm58);
    let g = Grid {
        chars_per_line: 32,
        margin_left: 25,
        margin_right: 25,
    };
    assert_eq!(
        planned(&items, &caps, &page(W58, 2000, 203, false), &g),
        vec![text(32, 0, 10, 20, false, "Хліб"), rect(32, 20 + 9, 320, 1)]
    );
    let g = Grid {
        chars_per_line: 32,
        margin_left: 50,
        margin_right: 0,
    };
    assert_eq!(
        planned(&items, &caps, &page(W58, 2000, 203, false), &g),
        vec![text(52, 0, 10, 20, false, "Хліб"), rect(52, 20 + 9, 320, 1)]
    );
    let caps = Capabilities::for_driver(Base::Mm80, Some(42)).unwrap();
    let wide = vec![Item::Pair {
        left: "Хліб".into(),
        right: "25.00".into(),
        bold: false,
    }];
    assert_eq!(
        planned(&wide, &caps, &page(W80, 2000, 203, false), &grid(42)),
        vec![text(
            15,
            0,
            13,
            26,
            false,
            &format!("Хліб{}25.00", " ".repeat(33))
        )]
    );
}

// ── pages ────────────────────────────────────────────────────────────────────

fn long_receipt(lines: usize) -> Vec<Item> {
    (0..lines)
        .map(|i| text_item(&format!("line {i}")))
        .collect()
}

/// The texts of `cmds` in order, and the pages they are on.
fn texts_by_page(cmds: &[Cmd]) -> Vec<(u32, String)> {
    let mut page = 1;
    let mut out = Vec::new();
    for c in cmds {
        match c {
            Cmd::PageBreak => page += 1,
            Cmd::Text { text, .. } => out.push((page, text.clone())),
            Cmd::Rect { .. } => {}
        }
    }
    out
}

#[test]
fn a_long_receipt_on_a_page_as_long_as_the_job_has_no_page_break() {
    let l = drawing_layout(&long_receipt(120), &driver(Base::Mm80)).unwrap();
    // The page height the driver reported before is no limit on a granted length.
    let p = plan(&l, &page(W80, 590, 203, true), &grid(48)).unwrap();
    assert!(!p.cmds.contains(&Cmd::PageBreak));
    assert_eq!(p.pages, 1);
    assert_eq!(p.length, 120 * 24);
    assert_eq!(
        p.cmds.last(),
        Some(&text(0, 119 * 24, 12, 24, false, "line 119"))
    );
}

#[test]
fn a_long_receipt_on_short_pages_goes_on_page_by_page_without_losing_or_repeating_a_line() {
    let l = drawing_layout(&long_receipt(120), &driver(Base::Mm80)).unwrap();
    // 590 px hold 24 lines of 24 px (576); the 25th would straddle the page's end.
    let p = plan(&l, &page(W80, 590, 203, false), &grid(48)).unwrap();
    assert_eq!(p.pages, 5);
    assert_eq!(p.cmds.iter().filter(|c| **c == Cmd::PageBreak).count(), 4);
    let got = texts_by_page(&p.cmds);
    let want: Vec<(u32, String)> = (0..120)
        .map(|i| (i / 24 + 1, format!("line {i}")))
        .collect();
    assert_eq!(got, want);
    for c in &p.cmds {
        if let Cmd::Text { y, cell_h, .. } = c {
            assert!(y + cell_h <= 590, "{c:?} straddles the page's end");
        }
    }
    assert_eq!(p.length, 120 * 24);
}

#[test]
fn a_qr_never_straddles_a_page() {
    let mut items = long_receipt(20);
    items.push(Item::Qr {
        data: "https://example.com/r/1042".into(),
        size: None,
    });
    items.push(text_item("after"));
    let l = drawing_layout(&items, &driver(Base::Mm80)).unwrap();
    let p = plan(&l, &page(W80, 590, 203, false), &grid(48)).unwrap();
    assert_eq!(p.pages, 2);
    let brk = p.cmds.iter().position(|c| *c == Cmd::PageBreak).unwrap();
    // Everything before the break is the 20 lines; the QR starts the second page below its
    // quiet zone, and the next line follows it there.
    assert_eq!(brk, 20);
    let code = qr_matrix("https://example.com/r/1042").unwrap();
    let n = code.width;
    let rects: Vec<Cmd> = p.cmds[brk + 1..p.cmds.len() - 1].to_vec();
    let qx = (576 - n * 6) / 2;
    assert_eq!(modules_of(&rects, n, qx, 4 * 6, 6, 6), matrix(&code));
    assert_eq!(
        p.cmds.last(),
        Some(&text(0, (n + 8) * 6, 12, 24, false, "after"))
    );
}

// ── QR ───────────────────────────────────────────────────────────────────────

/// The plan's QR rectangles of a job of one QR item.
fn one_qr(data: &str, size: Option<u8>, page: &PageInfo, g: &Grid) -> Result<Vec<Cmd>, PlanError> {
    let caps = driver(Base::Mm80);
    let l = drawing_layout(
        &[Item::Qr {
            data: data.into(),
            size,
        }],
        &caps,
    )
    .unwrap();
    plan(&l, page, g).map(|p| p.cmds)
}

/// The module size (x) of a plan's QR: the width of the narrowest rectangle's module grid.
fn module_of(cmds: &[Cmd], n: u32) -> (u32, u32, u32, u32) {
    let xs: Vec<(u32, u32, u32, u32)> = cmds
        .iter()
        .map(|c| match *c {
            Cmd::Rect { x, y, w, h } => (x, y, w, h),
            ref other => panic!("{other:?}"),
        })
        .collect();
    let qx = xs.iter().map(|r| r.0).min().unwrap();
    let qy = xs.iter().map(|r| r.1).min().unwrap();
    let right = xs.iter().map(|r| r.0 + r.2).max().unwrap();
    let mx = (right - qx) / n;
    let my = xs[0].3;
    (qx, qy, mx, my)
}

#[test]
fn the_qr_module_is_the_whole_pixels_the_asked_size_gives_at_least_two() {
    let code = qr_matrix("1").unwrap();
    let n = code.width;
    // 203 dpi: the size in dots is the size in pixels (1 → the minimum 2).
    for size in 1..=16u8 {
        let cmds = one_qr("1", Some(size), &page(W80, 2000, 203, false), &grid(48)).unwrap();
        let (qx, qy, mx, my) = module_of(&cmds, n);
        let want = u32::from(size).max(2);
        assert_eq!((mx, my), (want, want), "size {size}");
        assert_eq!(qx, (576 - n * want) / 2, "size {size}: centred");
        assert_eq!(qy, 4 * want, "size {size}: below its quiet zone");
        assert_eq!(modules_of(&cmds, n, qx, qy, mx, my), matrix(&code));
    }
    // 300 dpi: size × 300 / 203 pixels, rounded down.
    for (size, want) in [(1u8, 2u32), (2, 2), (3, 4), (5, 7), (6, 8), (16, 23)] {
        let cmds = one_qr("1", Some(size), &page(850, 3000, 300, false), &grid(48)).unwrap();
        let (_, _, mx, my) = module_of(&cmds, n);
        assert_eq!((mx, my), (want, want), "size {size} at 300 dpi");
    }
    // Twice the vertical resolution: the modules stay square on paper.
    let p = PageInfo {
        printable_w: W80,
        printable_h: 4000,
        dpi_x: 203,
        dpi_y: 406,
        custom_length: false,
    };
    let cmds = one_qr("1", Some(6), &p, &grid(48)).unwrap();
    let (qx, qy, mx, my) = module_of(&cmds, n);
    assert_eq!((mx, my), (6, 12));
    assert_eq!(modules_of(&cmds, n, qx, qy, mx, my), matrix(&code));
}

#[test]
fn a_qr_wider_than_the_grid_gets_smaller_modules_and_one_that_cannot_fit_is_refused() {
    let data = "x".repeat(500);
    let code = qr_matrix(&data).unwrap();
    let n = code.width;
    assert!(
        n * 16 > W58,
        "the test needs a QR wider than 58 mm paper at size 16"
    );
    let cmds = one_qr(&data, Some(16), &page(W58, 3000, 203, false), &grid(32)).unwrap();
    let (qx, qy, mx, my) = module_of(&cmds, n);
    assert_eq!(mx, W58 / n);
    assert_eq!(my, mx);
    assert!(n * mx <= 384);
    assert_eq!(modules_of(&cmds, n, qx, qy, mx, my), matrix(&code));

    // The longest data (version 40, 177 modules) still fits 58 mm at 2 px...
    let longest = "x".repeat(print_contract::MAX_QR_DATA_BYTES);
    assert_eq!(qr_matrix(&longest).unwrap().width, 177);
    let cmds = one_qr(&longest, None, &page(W58, 3000, 203, true), &grid(32)).unwrap();
    assert_eq!(module_of(&cmds, 177).2, 2);
    // ... not a grid of 288 px: refused, naming the item.
    let e = one_qr(&longest, None, &page(300, 3000, 203, true), &grid(32)).unwrap_err();
    let PlanError::Item(r) = e else {
        panic!("{e:?}")
    };
    assert_eq!((r.code, r.item_index), (reason::BAD_ITEM, Some(0)));
    assert!(r.text.contains("177 modules"), "{}", r.text);
    // On a paged printer the QR fits one page too: smaller modules on a short page.
    let cmds = one_qr(
        &data,
        Some(6),
        &page(W80, (n + 8) * 4, 203, false),
        &grid(48),
    )
    .unwrap();
    assert_eq!(module_of(&cmds, n).2, 4);
}

#[test]
fn the_qr_is_the_items_text_in_byte_mode_error_correction_m() {
    use qrcode::bits::Bits;
    use qrcode::{Color, EcLevel, QrCode, Version};
    // The reference: the smallest version whose byte mode holds the UTF-8 text, level M.
    let reference = |data: &str| -> Vec<Vec<bool>> {
        for v in 1..=40 {
            let mut bits = Bits::new(Version::Normal(v));
            if bits.push_byte_data(data.as_bytes()).is_ok()
                && bits.push_terminator(EcLevel::M).is_ok()
            {
                let code = QrCode::with_bits(bits, EcLevel::M).unwrap();
                let w = code.width();
                return (0..w)
                    .map(|y| (0..w).map(|x| code[(x, y)] == Color::Dark).collect())
                    .collect();
            }
        }
        panic!("too long");
    };
    for data in [
        "1",
        "https://example.com/check?id=1042&fn=0000000001",
        "Чек №17 ₴ 25.00 Хліб житній",
        "ВВВВВВВВВВВВВВВВ",
    ] {
        assert_eq!(matrix(&qr_matrix(data).unwrap()), reference(data), "{data}");
    }
    // Why byte mode is chosen by hand: left to itself the encoder puts these UTF-8 bytes in its
    // Kanji mode, and a phone would read Japanese characters instead of the text.
    let auto =
        QrCode::with_error_correction_level("ВВВВВВВВВВВВВВВВ".as_bytes(), EcLevel::M).unwrap();
    let w = auto.width();
    let auto: Vec<Vec<bool>> = (0..w)
        .map(|y| (0..w).map(|x| auto[(x, y)] == Color::Dark).collect())
        .collect();
    assert_ne!(auto, reference("ВВВВВВВВВВВВВВВВ"));
}
