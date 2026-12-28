//! What version 2 prints beyond a receipt: enlarged, underlined and inverse text, tables, images, the
//! logos of the printer's memory. By examples, byte for byte; every job there may be is lane R's matter
//! (`tests/fuzz/receipt.rs`).

mod support;

use base64::prelude::{Engine, BASE64_STANDARD};
use print_contract::v2::{Item, StoredLogo, Unencodable, MAX_IMAGE_DATA};
use print_contract::Base;
use print_service::caps::Capabilities;
use print_service::fit;
use print_service::plan::{plan, Cmd, Grid, PageInfo};
use print_service::render::{esc, Frame};
use serde_json::{json, Value};
use support::{described_job as job, printed, Service, StubPrinter};

const LEFT: [u8; 3] = [0x1B, b'a', 0];
const CENTRE: [u8; 3] = [0x1B, b'a', 1];
const NORMAL: [u8; 3] = [0x1B, b'!', 0];

fn mm58() -> Value {
    json!({"base": "58mm"})
}

/// The bytes of a plain text of one item: `look` before its lines, `end` after them.
fn text(look: &[u8], lines: &str, end: &[u8]) -> Vec<u8> {
    [&LEFT[..], &NORMAL, look, lines.as_bytes(), end].concat()
}

/// A PNG in base64: rows of `width` dots, each 0 (black) to 255 (white).
fn png(width: u32, dots: &[u8]) -> String {
    let mut file = Vec::new();
    let mut encoder = png::Encoder::new(&mut file, width, dots.len() as u32 / width);
    encoder.set_color(png::ColorType::Grayscale);
    let mut writer = encoder.write_header().unwrap();
    writer.write_image_data(dots).unwrap();
    writer.finish().unwrap();
    BASE64_STANDARD.encode(file)
}

// ── text ─────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn enlarged_letters_take_as_many_times_the_room() {
    let stub = StubPrinter::recording().await;
    let items = json!([
        {"kind": "text", "text": "A 17", "width": 4, "height": 3},
        // 32 / 4 characters to the line.
        {"kind": "text", "text": "abcdefgh ij k", "width": 4},
        // 42 / 8 in the small font.
        {"kind": "text", "text": "123456", "width": 8, "height": 8, "condensed": true},
        {"kind": "text", "text": "plain"},
    ]);
    let want = |a: u8, two: &str, b: u8, c: u8, three: &str| {
        let back = [0x1D, b'!', 0];
        let small = [0x1B, b'M', 1, 0x1D, b'!', c];
        [
            text(&[0x1D, b'!', a], "A 17\n", &back),
            text(&[0x1D, b'!', b], two, &back),
            text(&small, three, &[0x1D, b'!', 0, 0x1B, b'M', 0]),
            text(&[], "plain\n", &[]),
        ]
        .concat()
    };
    let (a, bytes) = printed(&stub, &job(&stub.address(), &mm58(), &items)).await;
    assert_eq!(
        bytes,
        want(0x32, "abcdefgh\nij k\n", 0x30, 0x77, "12345\n6\n")
    );
    assert!(a["text_scale_lowered"].is_null(), "{a}");

    let two = json!({"base": "58mm", "max_text_scale": 2});
    let (a, bytes) = printed(&stub, &job(&stub.address(), &two, &items)).await;
    assert_eq!(bytes, want(0x11, "abcdefgh ij k\n", 0x10, 0x11, "123456\n"));
    assert_eq!(a["text_scale_lowered"], true, "{a}");
    // The four sizes of version 1 are not asked in times.
    let double = json!([{"kind": "text", "text": "x", "size": "double"}]);
    let one = json!({"base": "58mm", "max_text_scale": 1});
    let (a, bytes) = printed(&stub, &job(&stub.address(), &one, &double)).await;
    assert_eq!(bytes, [&LEFT[..], &[0x1B, b'!', 0x30], b"x\n"].concat());
    assert!(a["text_scale_lowered"].is_null(), "{a}");
}

#[tokio::test]
async fn underlined_and_inverse_end_with_their_item() {
    let stub = StubPrinter::recording().await;
    let items = json!([
        {"kind": "text", "text": "a\nb", "underline": true},
        {"kind": "text", "text": "c", "inverse": true},
        {"kind": "text", "text": "d", "inverse": true, "underline": true, "width": 2},
        {"kind": "text", "text": "e"},
    ]);
    let (_, bytes) = printed(&stub, &job(&stub.address(), &mm58(), &items)).await;
    let line = |n: u8| [0x1B, b'-', n];
    let white = |n: u8| [0x1D, b'B', n];
    let all = [&[0x1D, b'!', 0x10][..], &line(1), &white(1)].concat();
    let none = [&white(0)[..], &line(0), &[0x1D, b'!', 0]].concat();
    let want = [
        text(&line(1), "a\nb\n", &line(0)),
        text(&white(1), "c\n", &white(0)),
        text(&all, "d\n", &none),
        text(&[], "e\n", &[]),
    ];
    assert_eq!(bytes, want.concat());
}

// ── tables ───────────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_table_stands_in_columns_and_a_sum_is_never_cut() {
    let stub = StubPrinter::recording().await;
    let row = |name: &str, n: &str, sum: &str| {
        json!([{"text": name}, {"text": n},
               {"text": sum, "bold": true, "nowrap": true}])
    };
    // 30 characters without the spaces between: 15, 5 and 10.
    let items = json!([{
        "kind": "table",
        "columns": [{"share": 3}, {"share": 1, "align": "center"}, {"share": 2, "align": "right"}],
        "rows": [row("Хліб", "2", "25.00"), row("Кава мелена, пачка", "10", "1 234 567.00")],
    }]);
    let (_, bytes) = printed(&stub, &job(&stub.address(), &mm58(), &items)).await;
    let bold = |text: &str| [&[0x1B, b'E', 1], text.as_bytes(), &[0x1B, b'E', 0]].concat();
    let cp866 = |text: &str| -> Vec<u8> {
        let page = print_service::codepage::CodePage::Cp866;
        let bytes: Option<Vec<u8>> = text.chars().map(|c| page.encode(c)).collect();
        bytes.unwrap()
    };
    let want = [
        &LEFT[..],
        &NORMAL,
        &cp866("Хлiб              2        "),
        &bold("25.00"),
        b"\n",
        &cp866("Кава мелена,     10"),
        b"\n",
        &cp866("пачка"),
        b"\n",
        &[b' '; 20],
        &bold("1 234 567.00"),
        b"\n",
    ];
    assert_eq!(bytes, want.concat());

    // In the small font the last column has 13 characters: the sum is in its place.
    let mut small = items.clone();
    small[0]["condensed"] = json!(true);
    let (_, bytes) = printed(&stub, &job(&stub.address(), &mm58(), &small)).await;
    assert_eq!(bytes[6..9], [0x1B, b'M', 1]);
    assert!(bytes.ends_with(&[0x0A, 0x1B, b'M', 0]));
    let lines = bytes.iter().filter(|b| **b == 0x0A).count();
    assert_eq!(lines, 2);
}

// ── images ───────────────────────────────────────────────────────────────────

/// Sixteen dots by two: eight black ones and eight white ones, then the other way round.
fn squares() -> String {
    let (black, white) = ([0; 8], [255; 8]);
    png(16, &[black, white, white, black].concat())
}

#[tokio::test]
async fn an_image_goes_as_a_picture_at_its_place() {
    let stub = StubPrinter::recording().await;
    for (align, blank) in [("left", 0), ("center", 23), ("right", 46)] {
        let items = json!([{"kind": "image", "data": squares(), "align": align}]);
        // `none`: what the printer has for QR codes says nothing of images.
        for qr in ["native", "raster", "none"] {
            let profile = json!({"base": "58mm", "qr": qr});
            let (a, bytes) = printed(&stub, &job(&stub.address(), &profile, &items)).await;
            assert!(a["image_skipped"].is_null(), "{a}");
            let across = blank + 2;
            let mut want = [&LEFT[..], &[0x1D, b'v', b'0', 0, across, 0, 2, 0]].concat();
            for row in [[0xFF, 0], [0, 0xFF]] {
                want.extend((0..blank).map(|_| 0));
                want.extend(row);
            }
            assert_eq!(bytes, want, "{align} {qr}");
        }
    }
    let items = json!([{"kind": "image", "data": squares(), "width_dots": 8}]);
    let profile = json!({"base": "58mm", "qr": "bit_image"});
    let (_, bytes) = printed(&stub, &job(&stub.address(), &profile, &items)).await;
    // Twice smaller: of each four dots two are black by columns, and the rows differ.
    let mut want = [&LEFT[..], &[0x1B, b'3', 24, 0x1B, b'*', 33, 8, 0]].concat();
    want.extend([0x80, 0, 0].repeat(8));
    want.extend([0x0A, 0x1B, b'2']);
    assert_eq!(bytes, want);
}

#[tokio::test]
async fn an_image_and_a_logo_the_printer_has_not_are_left_out_of_the_job() {
    let stub = StubPrinter::recording().await;
    let items = json!([
        {"kind": "image", "data": squares()},
        {"kind": "text", "text": "x"},
        {"kind": "logo"},
    ]);
    let profile = json!({"base": "58mm", "image": "none", "beep": "bel"});
    let mut body = job(&stub.address(), &profile, &items);
    body["beep"] = json!(true);
    let (a, bytes) = printed(&stub, &body).await;
    // The beep is after the last item that prints.
    assert_eq!(bytes, text(&[], "x\n", &[0x07]));
    let told = ["image_skipped", "logo_skipped"].map(|key| a[key] == json!(true));
    assert_eq!(told, [true, true], "{a}");
    let skipped = json!([{"index": 0, "kind": "image"}, {"index": 2, "kind": "logo"}]);
    assert_eq!(a["skipped"], skipped, "{a}");
}

// ── logos ────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_logo_is_named_to_the_printer_by_its_number() {
    let stub = StubPrinter::recording().await;
    let items = json!([{"kind": "logo"}, {"kind": "logo", "number": 255}]);
    for (stored, first, last) in [
        ("fs_p", &[0x1C, b'p', 1, 0][..], &[0x1C, b'p', 255, 0][..]),
        (
            "gs_paren_l",
            &[0x1D, b'(', b'L', 6, 0, 48, 69, 32, 32, 1, 1],
            &[0x1D, b'(', b'L', 6, 0, 48, 69, 34, 96, 1, 1],
        ),
    ] {
        let profile = json!({"base": "58mm", "stored_logo": stored});
        let (a, bytes) = printed(&stub, &job(&stub.address(), &profile, &items)).await;
        let want = [&CENTRE[..], first, &LEFT, &CENTRE, last, &LEFT].concat();
        assert_eq!(bytes, want, "{stored}");
        assert!(a["logo_skipped"].is_null(), "{a}");
    }
    // Every number has two characters of its own, none of them a control character.
    let mut keys = Vec::new();
    for number in 1..=255 {
        let bytes = esc::logo(StoredLogo::GsParenL, number);
        assert!(bytes[7..9].iter().all(|b| (32..=126).contains(b)));
        keys.push([bytes[7], bytes[8]]);
    }
    assert_eq!(keys[94..96], [[32, 126], [33, 32]]);
    keys.dedup();
    assert_eq!(keys.len(), 255);
}

// ── what is refused ──────────────────────────────────────────────────────────

#[tokio::test]
async fn an_item_with_anything_wrong_is_a_bad_request_naming_the_field() {
    let stub = StubPrinter::recording().await;
    let svc = Service::start("").await;
    let of_text = |key: &str, value: Value| {
        let mut item = json!({"kind": "text", "text": "x", "width": 2});
        item[key] = value;
        item
    };
    let table =
        |columns: Value, rows: Value| json!({"kind": "table", "columns": columns, "rows": rows});
    let one = json!([[{"text": "x"}]]);
    let image = |data: String| json!({"kind": "image", "data": data});
    let not_png = BASE64_STANDARD.encode("GIF89a");
    let mut cut = BASE64_STANDARD.decode(squares()).unwrap();
    cut.truncate(50);
    let mut narrow = image(squares());
    narrow["width_dots"] = json!(0);
    for (item, named) in [
        (of_text("size", json!("normal")), "text.size"),
        (of_text("width", json!(0)), "text.width 0"),
        (of_text("width", json!(9)), "text.width 9"),
        (of_text("height", json!(0)), "text.height 0"),
        (of_text("height", json!(9)), "text.height 9"),
        (table(json!([]), json!([[]])), "table.columns"),
        (table(json!([{"width": 33}]), one.clone()), "table.columns"),
        (
            table(json!([{"width": 1, "share": 1}]), one.clone()),
            "table.columns[0]",
        ),
        (table(json!([{"width": 1}]), json!([])), "table.rows"),
        (
            table(json!([{"width": 1}]), json!([[{"text": "x"}], []])),
            "table.rows[1]",
        ),
        (
            table(json!([{"width": 1}]), json!([[{"text": 5}]])),
            "table.rows[0][0].text",
        ),
        (table(json!([{"width": 1}]), json!([5])), "table.rows[0]"),
        (
            table(json!([{"width": 1, "wide": 2}]), one.clone()),
            "table.columns[0]: unknown field `wide`",
        ),
        (image("not base64".into()), "image.data"),
        (image(not_png), "image.data"),
        (image(BASE64_STANDARD.encode(cut)), "image.data"),
        (image("A".repeat(MAX_IMAGE_DATA + 4)), "image.data"),
        (image(png(1, &[0; 4097])), "4097 dots high"),
        (narrow, "image.width_dots"),
        (json!({"kind": "logo", "number": 0}), "logo.number"),
        (json!({"kind": "logo", "number": 256}), "logo.number"),
    ] {
        // The good item before it is not printed either.
        let items = json!([{"kind": "text", "text": "x"}, item]);
        let body = job(&stub.address(), &mm58(), &items).to_string();
        for path in ["/v2/print", "/v2/preview"] {
            let (code, a) = svc.post_raw(path, &body).await;
            let reason = a["reason_code"].as_str();
            assert_eq!((code, reason), (400, Some("bad_request")), "{named}: {a}");
            let said = a["reason_text"].as_str().unwrap();
            assert!(said.contains(named) && said.contains("item 1"), "{said}");
        }
    }
    assert!(stub.jobs().is_empty());
}

// ── the preview and the drawn page ───────────────────────────────────────────

#[tokio::test]
async fn a_preview_shows_tables_images_and_logos() {
    let svc = Service::start("").await;
    let items = json!([
        {"kind": "text", "text": "17", "width": 8, "height": 6, "underline": true, "inverse": true},
        {"kind": "table", "columns": [{"width": 4}, {"width": 5, "align": "right"}],
         "rows": [[{"text": "a", "bold": true}, {"text": "1.00", "bold": true}],
                  [{"text": "b", "bold": true}, {"text": "2.00"}]]},
        {"kind": "image", "data": squares(), "align": "right"},
        {"kind": "logo", "number": 7},
    ]);
    let profile = json!({"base": "58mm", "stored_logo": "fs_p", "max_text_scale": 6});
    let mut body = job("192.0.2.10:9100", &profile, &items);
    let (code, a) = svc.post_raw("/v2/preview", &body.to_string()).await;
    assert_eq!(code, 200, "{a}");
    let want = json!([
        {"kind": "text", "text": "17", "align": "left", "scale": [6, 6], "underline": true,
         "inverse": true},
        {"kind": "text", "text": "a     1.00", "align": "left", "bold": true},
        {"kind": "text", "text": "b     2.00", "align": "left"},
        {"kind": "image", "text": "[image 16x2]", "align": "right"},
        {"kind": "logo", "text": "[logo 7]", "align": "center"},
    ]);
    assert_eq!(a["lines"], want, "{a}");
    assert_eq!(a["text_scale_lowered"], true, "{a}");

    // A driver and a folder have no logos in them, whatever the profile says.
    for connection in [
        json!({"kind": "windows_driver", "printer": "P"}),
        json!({"kind": "file", "dir": "/tmp/out"}),
    ] {
        body["printer"]["connection"] = connection;
        let (code, a) = svc.post_raw("/v2/preview", &body.to_string()).await;
        assert_eq!((code, &a["logo_skipped"]), (200, &json!(true)), "{a}");
    }
}

/// 58 mm of paper by a driver: 384 dots, cells of 12 by 24.
#[test]
fn the_drivers_page_has_them_too() {
    let items: Vec<Item> = serde_json::from_value(json!([
        {"kind": "text", "text": "AB", "width": 2, "height": 3, "underline": true},
        {"kind": "text", "text": "C D", "align": "right", "inverse": true, "underline": true},
        {"kind": "table", "columns": [{"width": 3}, {"width": 3}],
         "rows": [[{"text": "a", "bold": true}, {"text": "b"}]]},
        {"kind": "image", "data": png(3, &[0, 0, 255, 255, 255, 0]), "align": "right"},
        {"kind": "text", "text": "z"},
    ]))
    .unwrap();
    let caps = Capabilities::for_driver(Base::Mm58, None).unwrap();
    let ready = fit::ready(&items, &caps, &Frame::default(), Unencodable::Refuse, true).unwrap();
    let page = PageInfo {
        printable_w: 384,
        printable_h: 2000,
        dpi_x: 203,
        dpi_y: 203,
        custom_length: false,
    };
    let grid = Grid {
        chars_per_line: 32,
        margin_left: 0,
        margin_right: 0,
    };
    let text = |at: (u32, u32), cell: (u32, u32), bold: bool, white: bool, text: &str| Cmd::Text {
        x: at.0,
        y: at.1,
        cell_w: cell.0,
        cell_h: cell.1,
        bold,
        white,
        text: text.into(),
    };
    let rect = |x, y, w, h| Cmd::Rect { x, y, w, h };
    let cell = (12, 24);
    let want = [
        text((0, 0), (24, 72), false, false, "AB"),
        rect(0, 66, 48, 6),
        rect(348, 72, 36, 24),
        text((348, 72), cell, false, true, "C D"),
        text((0, 96), cell, true, false, "a"),
        text((12, 96), cell, false, false, "   b"),
        rect(381, 120, 2, 1),
        rect(383, 121, 1, 1),
        text((0, 122), cell, false, false, "z"),
    ];
    assert_eq!(plan(&ready.layout, &page, &grid).unwrap().cmds, want);
}
