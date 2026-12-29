//! `POST /v2/label`: a label in the language of a label printer. The bytes of every item and every
//! media in both languages, what is refused, and the way of a label through the service.

mod support;

use std::time::Duration;

use base64::prelude::{Engine, BASE64_STANDARD};
use print_contract::v2::label::{Label, LabelProfile, Record};
use print_service::drawn::Fonts;
use print_service::label::{check_profile, ready, time_of_a_batch, Ready};
use print_service::Settings;
use serde_json::{json, Value};
use support::{refusing_address, Service, StubPrinter};

const SOON: Duration = Duration::from_secs(10);

// ── the bytes ────────────────────────────────────────────────────────────────

fn made(label: &Value, profile: &Value) -> Ready {
    let label: Label = serde_json::from_value(label.clone()).unwrap();
    let profile: LabelProfile = serde_json::from_value(profile.clone()).unwrap();
    check_profile(&profile).unwrap();
    ready(&label, &profile, &Fonts::default()).unwrap_or_else(|r| panic!("{r:?}"))
}

fn label(items: &Value) -> Value {
    json!({"width_mm": 58, "height_mm": 40, "items": items})
}

/// The commands of one item, as a person reads them and as bytes.
fn command(language: &str, item: &Value) -> (String, Vec<u8>) {
    let profile = json!({"language": language});
    let with = made(&label(&json!([item])), &profile);
    let (before, after) = match language {
        "tspl" => (TSPL_HEAD, TSPL_TAIL),
        _ => (ZPL_HEAD, ZPL_TAIL),
    };
    let shown = with.shown();
    let shown = shown.strip_prefix(before).unwrap().strip_suffix(after);
    let bytes = with.bytes();
    let bytes = bytes[before.len()..bytes.len() - after.len()].to_vec();
    (shown.unwrap().to_string(), bytes)
}

const TSPL_HEAD: &str = "SIZE 58 mm,40 mm\r\nGAP 2 mm,0 mm\r\nCLS\r\nCODEPAGE 1251\r\n";
const TSPL_TAIL: &str = "PRINT 1,1\r\n";
const ZPL_HEAD: &str = "^XA\n^CI28\n^PW464\n^LL320\n^MNY\n";
const ZPL_TAIL: &str = "^PQ1\n^XZ";

fn bar_code(symbology: &str, data: &str) -> Value {
    json!({"kind": "barcode", "x_mm": 0, "y_mm": 0, "symbology": symbology, "data": data})
}

/// A PNG in base64, drawn by rows of `#` and `.`.
fn picture(rows: &[&str]) -> String {
    let dots = rows.concat();
    let dots = dots.bytes().map(|c| if c == b'#' { 0 } else { 255 });
    png(rows[0].len() as u32, &dots.collect::<Vec<u8>>())
}

fn png(width: u32, dots: &[u8]) -> String {
    let mut file = Vec::new();
    let mut encoder = png::Encoder::new(&mut file, width, dots.len() as u32 / width);
    encoder.set_color(png::ColorType::Grayscale);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().unwrap();
    writer.write_image_data(dots).unwrap();
    writer.finish().unwrap();
    BASE64_STANDARD.encode(file)
}

#[test]
fn every_item_has_its_command_in_both_languages() {
    let image = picture(&["#.#", "..#"]);
    for (item, tspl, zpl) in [
        (
            json!({"kind": "text", "x_mm": 2, "y_mm": 2.5, "text": "Хліб 1"}),
            "TEXT 16,20,\"2\",0,1,1,\"Хліб 1\"\r\n",
            "^FO16,20^A0N,20,20^FDХліб 1^FS\n",
        ),
        (
            json!({"kind": "text", "x_mm": 0, "y_mm": 39.9, "text": "a", "font": "3", "scale_x": 2,
                   "scale_y": 10, "rotate": 90}),
            "TEXT 0,319,\"3\",90,2,10,\"a\"\r\n",
            "^FO0,319^A3R,200,40^FDa^FS\n",
        ),
        (
            json!({"kind": "barcode", "x_mm": 2, "y_mm": 10, "symbology": "code128",
                   "data": "A 1042-77"}),
            "BARCODE 16,80,\"128\",80,1,0,2,2,\"A 1042-77\"\r\n",
            "^FO16,80^BY2,3^BCN,80,Y,N,N^FDA 1042-77^FS\n",
        ),
        (
            json!({"kind": "barcode", "x_mm": 2, "y_mm": 10, "symbology": "code39", "data": "A-1",
                   "height_mm": 5, "text": "none", "module": 3, "rotate": 270}),
            "BARCODE 16,80,\"39\",40,0,270,3,9,\"A-1\"\r\n",
            "^FO16,80^BY3,3^B3B,N,40,N,N^FDA-1^FS\n",
        ),
        (
            json!({"kind": "barcode", "x_mm": 2, "y_mm": 10, "symbology": "ean13",
                   "data": "4006381333931", "text": "below"}),
            "BARCODE 16,80,\"EAN13\",80,1,0,2,2,\"400638133393\"\r\n",
            "^FO16,80^BY2,3^BEN,80,Y,N^FD400638133393^FS\n",
        ),
        (
            json!({"kind": "barcode", "x_mm": 2, "y_mm": 10, "symbology": "ean8", "data": "9638507",
                   "module": 8}),
            "BARCODE 16,80,\"EAN8\",80,1,0,8,8,\"9638507\"\r\n",
            "^FO16,80^BY8,3^B8N,80,Y,N^FD9638507^FS\n",
        ),
        (
            json!({"kind": "barcode", "x_mm": 2, "y_mm": 10, "symbology": "upca",
                   "data": "036000291452", "rotate": 180}),
            "BARCODE 16,80,\"UPCA\",80,1,180,2,2,\"03600029145\"\r\n",
            "^FO16,80^BY2,3^BUI,80,Y,N,Y^FD03600029145^FS\n",
        ),
        (
            json!({"kind": "barcode", "x_mm": 2, "y_mm": 10, "symbology": "itf", "data": "123456"}),
            "BARCODE 16,80,\"25\",80,1,0,2,6,\"123456\"\r\n",
            "^FO16,80^BY2,3^B2N,80,Y,N,N^FD123456^FS\n",
        ),
        (
            json!({"kind": "barcode", "x_mm": 2, "y_mm": 10, "symbology": "code93", "data": "AB-12"}),
            "BARCODE 16,80,\"93\",80,1,0,2,6,\"AB-12\"\r\n",
            "^FO16,80^BY2,3^BAN,80,Y,N,N^FDAB-12^FS\n",
        ),
        (
            json!({"kind": "barcode", "x_mm": 2, "y_mm": 10, "symbology": "itf14",
                   "data": "1540014128876"}),
            "BARCODE 16,80,\"ITF14\",80,1,0,2,6,\"1540014128876\"\r\n",
            "^FO16,80^BY2,3^B2N,80,Y,N,N^FD15400141288763^FS\n",
        ),
        (
            json!({"kind": "datamatrix", "x_mm": 40, "y_mm": 10, "data": "Lot ~7_\"A\""}),
            "DMATRIX 320,80,144,240,c126,x4,\"Lot ~~7_\\[\"]A\\[\"]\"\r\n",
            "^FO320,80^BXN,4,200,,,,_^FH^FDLot _7E7_5F_5F\"A\"^FS\n",
        ),
        (
            json!({"kind": "pdf417", "x_mm": 2, "y_mm": 10, "data": "a\\b \"1\""}),
            "PDF417 16,80,448,80,0,E3,W2,\"a\\b \\[\"]1\\[\"]\"\r\n",
            "^FO16,80^BY2,3,80^B7N,,3^FDa\\\\b \"1\"^FS\n",
        ),
        (
            json!({"kind": "pdf417", "x_mm": 2, "y_mm": 10, "data": "a", "module": 3,
                   "height_mm": 20, "rotate": 90}),
            "PDF417 16,80,240,160,270,E3,W3,\"a\"\r\n",
            "^FO16,80^BY3,3,160^B7R,,3^FDa^FS\n",
        ),
        (
            json!({"kind": "qr", "x_mm": 40, "y_mm": 10, "data": "https://shop.example/?a=1,2"}),
            "QRCODE 320,80,M,4,A,0,M2,\"https://shop.example/?a=1,2\"\r\n",
            "^FO320,80^BQN,2,4^FDMA,https://shop.example/?a=1,2^FS\n",
        ),
        (
            json!({"kind": "image", "x_mm": 1, "y_mm": 1, "data": image}),
            "BITMAP 8,8,1,2,0,<2 bytes>\r\n",
            "^FO8,8^GFA,2,2,1,<4 bytes>^FS\n",
        ),
        (
            json!({"kind": "line", "x_mm": 0, "y_mm": 20, "width_mm": 58, "height_mm": 0.5}),
            "BAR 0,160,464,4\r\n",
            "^FO0,160^GB464,4,4^FS\n",
        ),
        (
            json!({"kind": "line", "x_mm": 1, "y_mm": 0, "width_mm": 0.01, "height_mm": 40}),
            "BAR 8,0,1,320\r\n",
            "^FO8,0^GB1,320,1^FS\n",
        ),
        (
            json!({"kind": "box", "x_mm": 1, "y_mm": 1, "width_mm": 56, "height_mm": 38}),
            "BOX 8,8,455,311,2\r\n",
            "^FO8,8^GB448,304,2^FS\n",
        ),
        (
            json!({"kind": "box", "x_mm": 1, "y_mm": 1, "width_mm": 10, "height_mm": 2,
                   "thickness_mm": 30}),
            "BOX 8,8,87,23,16\r\n",
            "^FO8,8^GB80,16,16^FS\n",
        ),
    ] {
        assert_eq!(command("tspl", &item).0, tspl, "{item}");
        assert_eq!(command("zpl", &item).0, zpl, "{item}");
    }
}

/// What `^` or a quote would do in a text, and what the letters are on the wire.
#[test]
fn a_text_stays_a_text() {
    let text = |text: &str| json!({"kind": "text", "x_mm": 0, "y_mm": 0, "text": text});
    let (shown, bytes) = command("tspl", &text("Сир \"Їжак\", 5% ^A~_"));
    let quoted = "\"Сир \\[\"]Їжак\\[\"], 5% ^A~_\"\r\n";
    assert_eq!(shown, format!("TEXT 0,0,\"2\",0,1,1,{quoted}"));
    let mut want = b"TEXT 0,0,\"2\",0,1,1,\"\xD1\xE8\xF0 \\[\"]".to_vec();
    want.extend(b"\xAF\xE6\xE0\xEA\\[\"], 5% ^A~_\"\r\n");
    assert_eq!(bytes, want);

    let (shown, bytes) = command("zpl", &text("Сир \"Їжак\", 5% ^A~_"));
    let field = "^FH^FDСир \"Їжак\", 5% _5EA_7E_5F^FS\n";
    assert_eq!(shown, format!("^FO0,0^A0N,20,20{field}"));
    assert_eq!(bytes, shown.as_bytes());
    // Without `^FH` a `_` is a `_`.
    let (shown, _) = command("zpl", &text("a_5E"));
    assert_eq!(shown, "^FO0,0^A0N,20,20^FDa_5E^FS\n");

    // The data of codes.
    let code = |data: &str| bar_code("code128", data);
    let (shown, _) = command("zpl", &code("a>b^c~d"));
    assert_eq!(shown, "^FO0,0^BY2,3^BCN,80,Y,N,N^FDa>0b><c>=d^FS\n");
    let (shown, _) = command("tspl", &code("5\"~"));
    assert_eq!(shown, "BARCODE 0,0,\"128\",80,1,0,2,2,\"5\\[\"]~\"\r\n");
    let qr = |data: &str| json!({"kind": "qr", "x_mm": 0, "y_mm": 0, "data": data, "cell": 5, "ecc": "H"});
    let (shown, _) = command("zpl", &qr("a^\nb"));
    assert_eq!(shown, "^FO0,0^BQN,2,5^FH^FDHA,a_5E_0Ab^FS\n");
    // Not of ASCII alone: as so many bytes of UTF-8, on every code page.
    let (shown, _) = command("zpl", &qr("Чай_"));
    assert_eq!(shown, "^FO0,0^BQN,2,5^FDHM,B0007Чай_^FS\n");
    let (_, bytes) = command("tspl", &qr("Чай\""));
    let want = "QRCODE 0,0,H,5,M,0,M2,\"B0007Чай\\[\"]\"\r\n";
    assert_eq!(bytes, want.as_bytes());
}

/// Whether the printer counts the bytes of a QR code before its own `\["]` becomes a quote or after, its
/// manual does not say. This is what it is told until paper shows it: the bytes a telephone will read.
#[test]
fn a_quote_in_a_counted_qr_code_is_counted_as_one() {
    let qr = json!({"kind": "qr", "x_mm": 0, "y_mm": 0, "data": "\"Чай\" 1"});
    let (_, bytes) = command("tspl", &qr);
    let want = "QRCODE 0,0,M,4,M,0,M2,\"B0010\\[\"]Чай\\[\"] 1\"\r\n";
    assert_eq!(bytes, want.as_bytes());
    // Of ASCII alone it is not counted.
    let qr = json!({"kind": "qr", "x_mm": 0, "y_mm": 0, "data": "\"a\""});
    let want = "QRCODE 0,0,M,4,A,0,M2,\"\\[\"]a\\[\"]\"\r\n";
    assert_eq!(command("tspl", &qr).0, want);
}

/// Goods with a mark: a GS1 DataMatrix begins with FNC1, and the values are ended by GS.
#[test]
fn a_datamatrix_of_marked_goods() {
    let code = |data: &str, rotate: u16| {
        json!({"kind": "datamatrix", "x_mm": 0, "y_mm": 0, "data": data, "module": 3,
               "rotate": rotate})
    };
    let mark = "\u{1D}010482000000001821A~1_\u{1D}93xYz=";
    let (shown, _) = command("tspl", &code(mark, 0));
    let want = "DMATRIX 0,0,464,320,c126,x3,\"~1010482000000001821A~~1_~]93xYz=\"\r\n";
    assert_eq!(shown, want);
    let (shown, _) = command("zpl", &code(mark, 0));
    let field = "^FH^FD_5F1010482000000001821A_7E1_5F_5F_5F]93xYz=^FS\n";
    assert_eq!(shown, format!("^FO0,0^BXN,3,200,,,,_{field}"));
    // Not a GS1 one: only what is in the data.
    let (shown, _) = command("zpl", &code("A\u{1D}B", 90));
    assert_eq!(shown, "^FO0,0^BXR,3,200,,,,_^FDA_]B^FS\n");
    let (shown, _) = command("tspl", &code("A\u{1D}B", 90));
    assert_eq!(shown, "DMATRIX 0,0,464,320,c126,x3,r90,\"A~]B\"\r\n");
}

#[test]
fn a_gs1_bar_code_begins_with_fnc1_and_has_one_for_each_separator() {
    let code = |data: &str| bar_code("gs1_128", data);
    for (data, tspl, zpl) in [
        // The manual's own example.
        (
            "0112345678901234",
            "!105!1020112345678901234",
            ">;>80112345678901234",
        ),
        // An odd digit, letters, and pairs of digits again.
        (
            "10A1234567\u{1D}2112345",
            "!105!10210!100A1!099234567!102211234!1005",
            ">;>810>6A1>5234567>8211234>65",
        ),
        (
            "10123\u{1D}21>a",
            "!105!1021012!1003!10221>a",
            ">;>81012>63>821>0a",
        ),
        ("10\"^~", "!105!10210!100\\[\"]^~", ">;>810>6\"><>="),
        // Two separators, each met in another set.
        (
            "010482\u{1D}21A\u{1D}9312",
            "!105!102010482!10221!100A!102!0999312",
            ">;>8010482>821>6A>8>59312",
        ),
    ] {
        let want = format!("BARCODE 0,0,\"128M\",80,1,0,2,2,\"{tspl}\"\r\n");
        assert_eq!(command("tspl", &code(data)).0, want);
        let want = format!("^FO0,0^BY2,3^BCN,80,Y,N,N^FD{zpl}^FS\n");
        assert_eq!(command("zpl", &code(data)).0, want);
    }
}

/// With a width a text is wrapped, and by the printer: the service sends it whole.
#[test]
fn a_text_in_a_box_is_wrapped_by_the_printer() {
    let text = |more: Value| {
        let mut item = json!({"kind": "text", "x_mm": 2, "y_mm": 20, "text": "a\\b \"c\"",
                              "width_mm": 50});
        let more = more.as_object().unwrap().clone();
        item.as_object_mut().unwrap().extend(more);
        item
    };
    let tspl_text = "\"a\\b \\[\"]c\\[\"]\"\r\n";
    let zpl_text = "^FDa\\\\b \"c\"^FS\n";
    for (more, tspl, zpl) in [
        // All the place down to the end of the label: 160 dots, 8 lines of 20.
        (
            json!({}),
            "16,160,400,160,\"2\",0,1,1,0,1,",
            "N,20,20^FB400,8,0,L",
        ),
        (
            json!({"lines": 3, "align": "center", "scale_y": 2}),
            "16,160,400,120,\"2\",0,1,2,0,2,",
            "N,40,20^FB400,3,0,C",
        ),
        (
            json!({"lines": 2, "align": "right", "rotate": 270}),
            "16,160,400,40,\"2\",270,1,1,0,3,",
            "B,20,20^FB400,2,0,R",
        ),
    ] {
        let want = format!("BLOCK {tspl}{tspl_text}");
        assert_eq!(command("tspl", &text(more.clone())).0, want);
        let want = format!("^FO16,160^A0{zpl}{zpl_text}");
        assert_eq!(command("zpl", &text(more.clone())).0, want);
    }
    // Fonts measured in points, and a loaded one of a height nobody told.
    for (font, height) in [("0", 58), ("X.BF2", 160)] {
        let mut item = text(json!({"font": font, "scale_y": 10}));
        if height == 58 {
            item["lines"] = json!(2);
        }
        let (shown, _) = command("tspl", &item);
        let want = format!("BLOCK 16,160,400,{height},\"{font}\",0,1,10,0,1,{tspl_text}");
        assert_eq!(shown, want);
    }
    let (shown, _) = command("zpl", &text(json!({"height_mm": 5})));
    let want = format!("^FO16,160^A0N,40,40^FB400,4,0,L{zpl_text}");
    assert_eq!(shown, want);
}

/// A font that was loaded into the printer: its size is in points, and TSPL takes them as they are.
#[test]
fn a_text_in_a_loaded_font() {
    let text = |font: &str, more: Value| {
        let mut item = json!({"kind": "text", "x_mm": 2, "y_mm": 20, "text": "Їжа, ґ і є",
                              "font": font});
        let more = more.as_object().unwrap().clone();
        item.as_object_mut().unwrap().extend(more);
        item
    };
    let twelve = || json!({"size_pt": 12});
    let (shown, bytes) = command("tspl", &text("SANS.TTF", twelve()));
    let head = "TEXT 16,160,\"SANS.TTF\",0,12,12,\"";
    assert_eq!(shown, format!("{head}Їжа, ґ і є\"\r\n"));
    // On the default page, and on the one that has every letter.
    let cp1251 = b"\xAF\xE6\xE0, \xB4 \xB3 \xBA\"\r\n";
    assert_eq!(bytes, [head.as_bytes(), cp1251].concat());
    let utf8 = json!({"language": "tspl", "code_page": "utf8"});
    let utf8 = made(&label(&json!([text("SANS.TTF", twelve())])), &utf8).bytes();
    let want = format!("\r\n{shown}PRINT 1,1\r\n");
    assert!(utf8.ends_with(want.as_bytes()));

    let (shown, bytes) = command("zpl", &text("E:SANS.TTF", twelve()));
    let want = "^FO16,160^A@N,34,34,E:SANS.TTF^FDЇжа, ґ і є^FS\n";
    assert_eq!((shown.as_str(), &*bytes), (want, want.as_bytes()));
    let tall = text("B:F_1.TTF", json!({"height_mm": 5, "rotate": 90}));
    let want = "^FO16,160^A@R,40,40,B:F_1.TTF^FDЇжа, ґ і є^FS\n";
    assert_eq!(command("zpl", &tall).0, want);
    // 1/72 inch each: 10 points are 28.2 dots at 203 dpi and 41.7 at 300.
    for (dpi, dots) in [(203, 28), (300, 42), (600, 83)] {
        let ten = text("R:SANS.TTF", json!({"size_pt": 10}));
        let profile = json!({"language": "zpl", "dpi": dpi});
        let shown = made(&label(&json!([ten])), &profile).shown();
        let want = format!("^A@N,{dots},{dots},R:SANS.TTF^FD");
        assert!(shown.contains(&want), "{shown}, not {want}");
    }

    // Wrapped: two lines of 28.2 dots each, and in TSPL no line is cut short by a part of a dot.
    let two = || json!({"size_pt": 10, "width_mm": 50, "lines": 2});
    let (shown, bytes) = command("tspl", &text("SANS.TTF", two()));
    let head = "BLOCK 16,160,400,58,\"SANS.TTF\",0,10,10,0,1,\"";
    assert_eq!(shown, format!("{head}Їжа, ґ і є\"\r\n"));
    assert_eq!(bytes, [head.as_bytes(), cp1251].concat());
    let want = "^FO16,160^A@N,28,28,R:SANS.TTF^FB400,2,0,L^FDЇжа, ґ і є^FS\n";
    assert_eq!(command("zpl", &text("R:SANS.TTF", two())).0, want);
}

/// A size is one dot at least, whatever the printer, and two places that differ are not one.
#[test]
fn a_small_item_is_not_lost() {
    for language in ["tspl", "zpl"] {
        for dpi in [203, 300, 600] {
            let profile = json!({"language": language, "dpi": dpi});
            for tenths in 1..=10 {
                let mm = f64::from(tenths) / 10.0;
                let items = json!([
                    {"kind": "line", "x_mm": 0, "y_mm": 0, "width_mm": mm, "height_mm": mm},
                    {"kind": "box", "x_mm": 0, "y_mm": 0, "width_mm": 20, "height_mm": 20,
                     "thickness_mm": mm},
                ]);
                let shown = lines(&label(&items), &profile).join("\n");
                let n = (mm * f64::from(dpi) / 25.4).round();
                assert!(n >= 1.0);
                let side = (20.0 * f64::from(dpi) / 25.4).round();
                let want = match language {
                    "tspl" => format!("BAR 0,0,{n},{n}\nBOX 0,0,{0},{0},{n}", side - 1.0),
                    _ => format!("^FO0,0^GB{n},{n},{n}^FS\n^FO0,0^GB{side},{side},{n}^FS"),
                };
                assert!(shown.contains(&want), "{shown}, not {want}");
            }
        }
    }
    // 0.2 mm apart at 203 dpi, the coarsest: every one at a dot of its own.
    let mut before = None;
    for n in 0..100 {
        let mm = f64::from(n) / 5.0;
        let item = json!({"kind": "line", "x_mm": mm, "y_mm": 0, "width_mm": 1, "height_mm": 1});
        let (shown, _) = command("tspl", &item);
        let at: u32 = shown[4..].split(',').next().unwrap().parse().unwrap();
        assert!(before < Some(at), "{mm} mm is at {at} too");
        before = Some(at);
    }
}

/// The settings of a label that are the printer's own when they are left out.
#[test]
fn what_is_said_of_the_label_as_a_whole() {
    let dot = json!([{"kind": "line", "x_mm": 0, "y_mm": 0, "width_mm": 1, "height_mm": 1}]);
    let of = |more: &Value, language: &str| {
        let mut label = json!({"width_mm": 58, "height_mm": 40, "copies": 6, "items": dot});
        let more = more.as_object().unwrap().clone();
        label.as_object_mut().unwrap().extend(more);
        let shown = lines(&label, &json!({"language": language}));
        // Between what every label has.
        let (before, after) = match language {
            "tspl" => (2, 4),
            _ => (5, 3),
        };
        assert!(shown.len() >= before + after, "{shown:?}");
        let own = shown[before..shown.len() - after].join("|");
        (own, shown.join("|"))
    };
    let tear = "SET CUTTER OFF|SET PARTIAL_CUTTER OFF|SET PEEL OFF|SET TEAR ON";
    for (more, tspl, zpl) in [
        (json!({}), "", ""),
        (json!({"direction": 0}), "DIRECTION 0", "^PON"),
        (json!({"direction": 1}), "DIRECTION 1", "^POI"),
        (
            json!({"print_mode": "direct_thermal"}),
            "SET RIBBON OFF",
            "^MTD",
        ),
        (
            json!({"print_mode": "thermal_transfer"}),
            "SET RIBBON ON",
            "^MTT",
        ),
        (json!({"after_print": "tear"}), tear, "^MMT"),
        (
            json!({"after_print": "peel"}),
            "SET CUTTER OFF|SET PARTIAL_CUTTER OFF|SET PEEL ON",
            "^MMP",
        ),
        (
            json!({"after_print": "cut", "cut": "full"}),
            "SET PEEL OFF|SET PARTIAL_CUTTER OFF|SET CUTTER 1",
            "^MMC",
        ),
        (
            json!({"offset_x_mm": 2, "offset_y_mm": 1.5}),
            "REFERENCE 16,12|SHIFT 0,0",
            "^LH16,12|^LS0|^LT0",
        ),
        (
            json!({"offset_x_mm": -2, "offset_y_mm": -15}),
            "REFERENCE 0,0|SHIFT -16,-120",
            "^LH0,0|^LS16|^LT-120",
        ),
        (
            json!({"offset_y_mm": -1}),
            "REFERENCE 0,0|SHIFT 0,-8",
            "^LH0,0|^LS0|^LT-8",
        ),
        (
            json!({"direction": 1, "offset_x_mm": 0, "after_print": "tear",
                   "print_mode": "direct_thermal"}),
            &*format!("SET RIBBON OFF|{tear}|DIRECTION 1|REFERENCE 0,0|SHIFT 0,0"),
            "^MTD|^MMT|^POI|^LH0,0|^LS0|^LT0",
        ),
    ] {
        assert_eq!(of(&more, "tspl").0, tspl, "{more}");
        let (own, all) = of(&more, "zpl");
        assert_eq!(own, zpl, "{more}");
        assert!(all.ends_with("|^PQ6|^XZ"), "{all}");
    }
    let cut = json!({"after_print": "cut", "cut_every": 3});
    let want = "SET PEEL OFF|SET PARTIAL_CUTTER OFF|SET CUTTER 3";
    assert_eq!(of(&cut, "tspl").0, want);
    let mut partial = cut.clone();
    partial["cut"] = json!("partial");
    let want = "SET PEEL OFF|SET CUTTER OFF|SET PARTIAL_CUTTER 3";
    assert_eq!(of(&partial, "tspl").0, want);
    let (own, all) = of(&cut, "zpl");
    assert_eq!(own, "^MMC");
    assert!(all.ends_with("|^PQ6,3,0,Y|^XZ"), "{all}");
    // The paper fed after the label is a part of its length.
    let fed = json!({"media": "continuous", "feed_mm": 12.5});
    let (_, tspl) = of(&fed, "tspl");
    assert!(tspl.starts_with("SIZE 58 mm,52.5 mm|GAP 0,0|CLS|"));
    let (_, zpl) = of(&fed, "zpl");
    assert!(zpl.contains("|^LL420|^MNN|"));
}

/// The bits of a picture: black is 0 in one language and 1 in the other, and what fills a row up to
/// a whole byte is white in both.
#[test]
fn a_picture_is_black_where_it_is_black() {
    let item = |rows: &[&str], more: &Value| {
        let mut item = json!({"kind": "image", "x_mm": 0, "y_mm": 0, "data": picture(rows)});
        let more = more.as_object().unwrap().clone();
        item.as_object_mut().unwrap().extend(more);
        item
    };
    let rows = ["#.#", "..#"];
    let (_, bytes) = command("tspl", &item(&rows, &json!({})));
    assert_eq!(bytes, b"BITMAP 0,0,1,2,0,\x5F\xDF\r\n");
    let (_, bytes) = command("zpl", &item(&rows, &json!({})));
    assert_eq!(bytes, b"^FO0,0^GFA,2,2,1,A020^FS\n");
    // Turned clockwise: `.#`, `..`, `##`.
    let (_, bytes) = command("zpl", &item(&rows, &json!({"rotate": 90})));
    assert_eq!(bytes, b"^FO0,0^GFA,3,3,1,4000C0^FS\n");
    let nine = ["########."];
    let (_, bytes) = command("tspl", &item(&nine, &json!({})));
    assert_eq!(bytes, b"BITMAP 0,0,2,1,0,\x00\xFF\r\n");
    // 1 mm is 8 dots: made twice smaller. It is never made larger.
    let (_, bytes) = command("zpl", &item(&nine, &json!({"width_mm": 1})));
    assert_eq!(bytes, b"^FO0,0^GFA,1,1,1,F0^FS\n");
    let (_, bytes) = command("zpl", &item(&nine, &json!({"width_mm": 50})));
    assert_eq!(bytes, b"^FO0,0^GFA,2,2,2,FF00^FS\n");
    // With no width said: what is left of the label, 8 dots.
    let mut last = item(&nine, &json!({}));
    last["x_mm"] = json!(57);
    let (_, bytes) = command("zpl", &last);
    assert_eq!(bytes, b"^FO456,0^GFA,1,1,1,F0^FS\n");
}

/// One `^GF` takes 99 999 bytes at most: a larger picture goes in parts, one under another.
#[test]
fn a_large_picture_goes_to_a_zpl_printer_in_parts() {
    let mut dots = vec![255; 800 * 1000];
    dots[800 * 999] = 0;
    let image = json!({"kind": "image", "x_mm": 0, "y_mm": 1, "data": png(800, &dots)});
    let label = json!({"width_mm": 100.5, "height_mm": 130, "items": [image]});
    let zpl = made(&label, &json!({"language": "zpl"}));
    let want = "^FO0,8^GFA,99900,99900,100,<199800 bytes>^FS\n\
                ^FO0,1007^GFA,100,100,100,<200 bytes>^FS\n";
    assert!(zpl.shown().contains(want), "{}", zpl.shown());
    let last = [&b"100,80"[..], &b"0".repeat(198), b"^FS\n^PQ1\n^XZ"].concat();
    assert!(zpl.bytes().ends_with(&last));
    let tspl = made(&label, &json!({"language": "tspl"})).shown();
    assert!(tspl.contains("BITMAP 0,8,100,1000,0,<100000 bytes>\r\n"));
}

#[test]
fn a_label_is_no_longer_than_a_raw_job() {
    let white = png(2100, &vec![255; 2100 * 2100]);
    let image = json!({"kind": "image", "x_mm": 0, "y_mm": 0, "data": white});
    let refused = |language: &str, items: Value| {
        let label = json!({"width_mm": 300, "height_mm": 300, "items": items});
        let label: Label = serde_json::from_value(label).unwrap();
        let profile = json!({"language": language, "dpi": 600});
        let profile = serde_json::from_value(profile).unwrap();
        ready(&label, &profile, &Fonts::default()).map_err(|r| (r.code, r.text))
    };
    assert!(refused("tspl", json!([image])).is_ok());
    for (language, items) in [("tspl", json!([image, image])), ("zpl", json!([image]))] {
        let (code, text) = refused(language, items).unwrap_err();
        assert_eq!(code, "bad_request");
        assert!(text.contains("more than 1048576"), "{text}");
    }
}

/// The lines of a label with nothing much on it.
fn lines(label: &Value, profile: &Value) -> Vec<String> {
    let shown = made(label, profile).shown();
    let lines = shown.split(['\r', '\n']).filter(|l| !l.is_empty());
    lines.map(String::from).collect()
}

#[test]
fn the_paper_the_copies_and_the_printers_settings() {
    let dot = json!([{"kind": "line", "x_mm": 0, "y_mm": 0, "width_mm": 1, "height_mm": 1}]);
    for (more, tspl, zpl) in [
        (json!({}), "GAP 2 mm,0 mm", "^MNY"),
        (
            json!({"media": "gap", "gap_mm": 3.5}),
            "GAP 3.5 mm,0 mm",
            "^MNY",
        ),
        (json!({"media": "black_mark"}), "BLINE 2 mm,0 mm", "^MNM"),
        (
            json!({"media": "black_mark", "gap_mm": 5}),
            "BLINE 5 mm,0 mm",
            "^MNM",
        ),
        (json!({"media": "continuous"}), "GAP 0,0", "^MNN"),
    ] {
        let mut label = json!({"width_mm": 30.5, "height_mm": 20, "copies": 12, "items": dot});
        let more = more.as_object().unwrap().clone();
        label.as_object_mut().unwrap().extend(more);
        let profile = json!({"language": "tspl", "code_page": "cp866", "density": 0, "speed": 18});
        let want = [
            "SIZE 30.5 mm,20 mm",
            tspl,
            "CLS",
            "CODEPAGE 866",
            "DENSITY 0",
            "SPEED 18",
            "BAR 0,0,8,8",
            "PRINT 1,12",
        ];
        assert_eq!(lines(&label, &profile), want);
        let profile = json!({"language": "zpl", "code_page": "utf8", "density": 5, "speed": 14,
                             "dpi": 300});
        let want = [
            "^XA",
            "^CI28",
            "^PW360",
            "^LL236",
            zpl,
            "~SD05",
            "^PR14",
            "^FO0,0^GB12,12,12^FS",
            "^PQ12",
            "^XZ",
        ];
        assert_eq!(lines(&label, &profile), want);
    }
}

#[test]
fn a_letter_the_code_page_lacks() {
    let text = "і ї є ґ № ☺";
    let label = label(&json!([{"kind": "text", "x_mm": 0, "y_mm": 0, "text": text}]));
    for (page, on_label, count, which) in [
        ("cp1251", "і ї є ґ № ?", 1, "☺"),
        ("cp866", "i ї є г № ?", 3, "іґ☺"),
        ("utf8", text, 0, ""),
    ] {
        let made = made(&label, &json!({"language": "tspl", "code_page": page}));
        let want = format!("\"2\",0,1,1,\"{on_label}\"\r\n");
        assert!(made.shown().contains(&want), "{}", made.shown());
        let names: String = made.substituted.characters.iter().collect();
        assert_eq!((made.substituted.count, names.as_str()), (count, which));
        let bytes = made.bytes();
        let head = bytes.split(|b| *b == b'\r').nth(3).unwrap();
        let named = match page {
            "utf8" => "\nCODEPAGE UTF-8",
            "cp866" => "\nCODEPAGE 866",
            _ => "\nCODEPAGE 1251",
        };
        assert_eq!(head, named.as_bytes());
    }
    let cp1251 = made(&label, &json!({"language": "tspl"})).bytes();
    let letters = b"\"\xB3 \xBF \xBA \xB4 \xB9 ?\"";
    assert!(cp1251.windows(letters.len()).any(|w| w == letters));
}

// ── what is refused ──────────────────────────────────────────────────────────

/// Through the service, on any connection.
fn request(address: &str, profile: &Value, label: &Value) -> Value {
    json!({"schema_version": 2, "mode": "wait", "label": label, "printer":
        {"connection": {"kind": "tcp", "address": address}, "label_profile": profile}})
}

async fn post(svc: &Service, path: &str, body: &Value) -> (u16, Value) {
    svc.post_raw(path, &body.to_string()).await
}

/// `reason` and a part of the text; the preview says the same.
async fn refused(svc: &Service, body: &Value, reason: &str, part: &str) -> Value {
    let (code, a) = post(svc, "/v2/label", body).await;
    let said = (code, a["outcome"].as_str(), a["reason_code"].as_str());
    assert_eq!(said, (400, Some("refused"), Some(reason)), "{a} for {part}");
    let text = a["reason_text"].as_str().unwrap();
    assert!(text.contains(part), "{text}, not {part}");
    let (code, shown) = post(svc, "/v2/label/preview", body).await;
    assert_eq!(code, 400, "{shown}");
    assert_eq!(shown["reason_code"], a["reason_code"], "{shown}");
    assert_eq!(shown["reason_text"], a["reason_text"], "{shown}");
    a
}

fn right_items() -> Value {
    json!([
        {"kind": "text", "x_mm": 1, "y_mm": 1, "text": "a"},
        {"kind": "barcode", "x_mm": 1, "y_mm": 5, "symbology": "ean13", "data": "400638133393"},
        {"kind": "qr", "x_mm": 1, "y_mm": 20, "data": "a"},
        {"kind": "image", "x_mm": 30, "y_mm": 20, "data": picture(&["#"])},
        {"kind": "line", "x_mm": 1, "y_mm": 30, "width_mm": 20, "height_mm": 1},
        {"kind": "box", "x_mm": 1, "y_mm": 32, "width_mm": 20, "height_mm": 5},
        {"kind": "text", "x_mm": 1, "y_mm": 1, "text": "a", "width_mm": 50},
        {"kind": "datamatrix", "x_mm": 40, "y_mm": 1, "data": "a"},
        {"kind": "pdf417", "x_mm": 1, "y_mm": 1, "data": "a"},
        {"kind": "barcode", "x_mm": 1, "y_mm": 5, "symbology": "gs1_128", "data": "10a"},
    ])
}

#[tokio::test]
async fn a_wrong_item_is_refused_by_its_number_and_its_field() {
    let stub = StubPrinter::recording().await;
    let svc = Service::start("").await;
    let body = |language: &str| {
        let profile = json!({"language": language});
        request(&stub.address(), &profile, &label(&right_items()))
    };
    for language in ["tspl", "zpl"] {
        #[rustfmt::skip]
        let wrong = [
            (0, "x_mm", json!(58), "text.x_mm 58 is not on the label"),
            (0, "x_mm", json!(-0.1), "text.x_mm -0.1 is not on the label"),
            (6, "overflow", json!("cut"), "text.overflow is for a text the service draws"),
            (0, "y_mm", json!(40), "text.y_mm 40 is not on the label"),
            (0, "y_mm", json!("1"), "text.y_mm: invalid type"),
            (0, "rotate", json!(45), "text.rotate 45 is not one of 0, 90"),
            (0, "font", json!("a\"b"), "text.font \"a\\\"b\" is not a font's"),
            (0, "font", json!(""), "text.font \"\" is not a font's name"),
            (0, "scale_x", json!(11), "text.scale_x 11 is outside 1..=10"),
            (0, "scale_y", json!(0), "text.scale_y 0 is outside 1..=10"),
            (0, "size", json!(2), "unknown field `size`"),
            (0, "size_pt", json!(10), "text.size_pt is for a TrueType font (NAME.TTF), and"),
            (0, "size_pt", json!(10.5), "text.size_pt: invalid type"),
            (1, "data", json!("12345"), "data of ean13 must be 12 digits, or 13"),
            (1, "data", json!("40063813339A"), "data of ean13 must be 12"),
            (1, "data", json!("4006381333932"), "check digit 2, and it must be 1"),
            (1, "symbology", json!("ean8"), "data of ean8 must be 7 digits, or 8"),
            (1, "symbology", json!("upca"), "check digit 3, and it must be 0"),
            (1, "data", json!("4006381333930 "), "data of ean13 must be 12"),
            (1, "symbology", json!("aztec"), "barcode.symbology: unknown variant"),
            (1, "height_mm", json!(0.5), "barcode.height_mm 0.5 is outside 1..=300"),
            (1, "module", json!(11), "barcode.module 11 is outside 1..=10"),
            (1, "text", json!("above"), "barcode.text: unknown variant"),
            (2, "data", json!(""), "qr.data must be 1 to 2331 bytes with ecc M"),
            (2, "data", json!("a\u{1B}"), "qr.data has U+001B"),
            (2, "cell", json!(11), "qr.cell 11 is outside 1..=10"),
            (2, "ecc", json!("m"), "qr.ecc: unknown variant"),
            (3, "data", json!("?"), "image.data is not base64"),
            (3, "width_mm", json!(0), "image.width_mm must be above 0"),
            (4, "width_mm", json!(57.5), "line: it ends at dot 468 across"),
            (4, "height_mm", json!(0), "line.height_mm must be above 0"),
            (4, "height_mm", json!(301), "line.height_mm 301 is outside"),
            (4, "rotate", json!(0), "unknown field `rotate`"),
            (5, "height_mm", json!(8.5), "box: it ends at dot 168 across and 324 down"),
            (5, "thickness_mm", json!(0), "box.thickness_mm 0 is outside"),
            (0, "lines", json!(2), "text.lines and align are for a text with width_mm"),
            (0, "align", json!("left"), "text.lines and align are for a text with"),
            (6, "lines", json!(51), "text.lines 51 is outside 1..=50"),
            (6, "lines", json!(0), "text.lines 0 is outside 1..=50"),
            (6, "align", json!("justify"), "text.align: unknown variant"),
            (6, "rotate", json!(90), "text.lines must be given for a text with width_mm"),
            (6, "width_mm", json!(57.5), "text: it ends at dot 468 across"),
            (6, "width_mm", json!(0), "text.width_mm must be above 0"),
            (7, "data", json!(""), "datamatrix.data must be 1 to 1556 characters"),
            (7, "data", json!("\u{1D}"), "datamatrix.data must be 1 to 1556"),
            (7, "data", json!("ї"), "datamatrix.data must be 1 to 1556"),
            (7, "data", json!("x".repeat(1557)), "datamatrix.data must be 1 to 1556"),
            (7, "module", json!(11), "datamatrix.module 11 is outside 1..=10"),
            (8, "data", json!("a\u{1D}"), "pdf417.data must be 1 to 1000 characters"),
            (8, "data", json!("x".repeat(1001)), "pdf417.data must be 1 to 1000"),
            (8, "module", json!(1), "pdf417.module 1 is outside 2..=9"),
            (8, "height_mm", json!(0.9), "pdf417.height_mm 0.9 is outside"),
            (9, "data", json!("1a2"), "barcode.data of gs1_128 must be 3 to 48"),
            (9, "data", json!("10"), "barcode.data of gs1_128 must be 3 to 48"),
            (9, "data", json!("\u{1D}10a"), "barcode.data of gs1_128 must be"),
            (9, "data", json!("10a\u{1D}"), "barcode.data of gs1_128 must be"),
            (9, "data", json!("10a\u{1D}b"), "barcode.data of gs1_128 must be"),
            (9, "symbology", json!("code93"), "data of code93 must be 1 to 48 digits"),
            (9, "symbology", json!("itf14"), "data of itf14 must be 13 digits, or 14"),
        ];
        for (n, field, value, part) in wrong {
            let mut body = body(language);
            body["label"]["items"][n][field] = value;
            let a = refused(&svc, &body, "bad_request", part).await;
            assert_eq!(a["item_index"], n, "{a}");
        }
        let mut wrong = body(language);
        wrong["label"]["items"][2] = json!({"kind": "rule"});
        let part = "known: text, barcode, qr, datamatrix";
        let a = refused(&svc, &wrong, "unknown_item", part).await;
        assert_eq!(a["item_index"], 2);
    }
    // A picture that is higher than what is left of the label: nothing of it is lost in silence.
    let mut high = body("tspl");
    high["label"]["items"][3]["data"] = json!(png(1, &[0; 200]));
    let part = "image: it ends at dot 241 across and 360 down";
    refused(&svc, &high, "bad_request", part).await;
    let long = |ecc: &str, bytes: usize| {
        let mut body = body("zpl");
        body["label"]["items"][2]["data"] = json!("x".repeat(bytes));
        body["label"]["items"][2]["ecc"] = json!(ecc);
        body
    };
    refused(&svc, &long("H", 1274), "bad_request", "1 to 1273 bytes").await;
    assert_eq!(stub.connections(), 0);
}

#[tokio::test]
async fn what_one_language_does_not_have_is_refused_in_it_alone() {
    let stub = StubPrinter::recording().await;
    let svc = Service::start("").await;
    let part = "with which tspl begins its own signs";
    #[rustfmt::skip]
    let wrong = [
        (0, "text", json!("a\\[R]"), "tspl", part),
        (2, "data", json!("\\["), "tspl", part),
        (0, "height_mm", json!(3), "tspl", "text.height_mm is not for tspl"),
        (1, "module", json!(9), "tspl", "barcode.module 9 is outside 1..=8"),
        (0, "font", json!("TSS24.BF2"), "zpl", "one character, A to Z or 0"),
        (0, "font", json!("a"), "zpl", "one character, A to Z or 0 to 9"),
        (2, "rotate", json!(90), "zpl", "qr.rotate 90 is not for zpl"),
        (7, "data", json!("\\["), "tspl", part),
        (8, "data", json!("\\["), "tspl", part),
        (9, "data", json!("10!"), "tspl", "has \"!\", and tspl takes it"),
    ];
    for (n, field, value, with, part) in wrong {
        for language in ["tspl", "zpl"] {
            let profile = json!({"language": language});
            let mut body = request(&stub.address(), &profile, &label(&right_items()));
            body["label"]["items"][n][field] = value.clone();
            if language == with {
                let a = refused(&svc, &body, "bad_request", part).await;
                assert_eq!(a["item_index"], n, "{a}");
            } else {
                let (code, a) = post(&svc, "/v2/label/preview", &body).await;
                assert_eq!(code, 200, "{field} in {language}: {a}");
            }
        }
    }
    let tall = |scales: Value| {
        let mut item = json!({"kind": "text", "x_mm": 0, "y_mm": 0, "text": "a", "height_mm": 3});
        let scales = scales.as_object().unwrap().clone();
        item.as_object_mut().unwrap().extend(scales);
        item
    };
    let (shown, _) = command("zpl", &tall(json!({})));
    assert_eq!(shown, "^FO0,0^A0N,24,24^FDa^FS\n");
    let profile = json!({"language": "zpl"});
    let both = label(&json!([tall(json!({"scale_y": 2}))]));
    let both = request(&stub.address(), &profile, &both);
    refused(&svc, &both, "bad_request", "height_mm or the scales").await;
    let mut body = request(&stub.address(), &profile, &label(&right_items()));
    body["label"]["after_print"] = json!("cut");
    body["label"]["cut"] = json!("partial");
    let part = "label.cut \"partial\" is not for zpl";
    refused(&svc, &body, "bad_request", part).await;
}

/// A loaded font has a size of its own kind, and none by itself.
#[tokio::test]
async fn a_loaded_font_without_its_size_is_refused() {
    let svc = Service::start("").await;
    let both = &["tspl", "zpl"][..];
    let (tspl, zpl) = (&both[..1], &both[1..]);
    let scales = "text.scale_x and scale_y are not for a TrueType font";
    #[rustfmt::skip]
    let wrong = [
        (both, "SANS.TTF", json!({}), "text.size_pt must be given for a TrueType font"),
        (both, "SANS.TTF", json!({"size_pt": 3}), "text.size_pt 3 is outside 4..=200"),
        (both, "SANS.TTF", json!({"size_pt": 201}), "text.size_pt 201 is outside 4..=200"),
        (both, "SANS.TTF", json!({"size_pt": 10, "scale_x": 1}), scales),
        (both, "SANS.TTF", json!({"scale_y": 2}), scales),
        (zpl, "SANS.TTF", json!({"size_pt": 10, "height_mm": 3}), "text.size_pt or height_mm"),
        (zpl, "sans.TTF", json!({"size_pt": 10}), "is not a font's name"),
        (zpl, "SANS12345.TTF", json!({"size_pt": 10}), "is not a font's name"),
        (zpl, "SANS.FNT", json!({"size_pt": 10}), "is not a font's name"),
        (tspl, "SANS.TTF", json!({"size_pt": 10, "height_mm": 3}), "scale_y is, or size_pt"),
        (tspl, "E:SANS.TTF", json!({"size_pt": 10}), "\"E:SANS.TTF\" is not a font's name"),
        (tspl, "X.BF2", json!({"width_mm": 20, "lines": 2}), "how high a line of this font is"),
    ];
    for (languages, font, more, part) in wrong {
        for language in languages {
            let drive = if *language == "zpl" { "E:" } else { "" };
            let mut item = json!({"kind": "text", "x_mm": 0, "y_mm": 0, "text": "a",
                                  "font": format!("{drive}{font}")});
            let more = more.as_object().unwrap().clone();
            item.as_object_mut().unwrap().extend(more);
            let profile = json!({"language": language});
            let body = request("192.0.2.10:9100", &profile, &label(&json!([item])));
            refused(&svc, &body, "bad_request", part).await;
        }
    }
    // A memory the printer has none of, or none at all.
    for font in ["Z:SANS.TTF", "SANS.TTF", ":SANS.TTF"] {
        let item = json!({"kind": "text", "x_mm": 0, "y_mm": 0, "text": "a", "font": font,
                          "size_pt": 10});
        let profile = json!({"language": "zpl"});
        let body = request("192.0.2.10:9100", &profile, &label(&json!([item])));
        refused(&svc, &body, "bad_request", "is not a font's name").await;
    }
}

#[tokio::test]
async fn a_wrong_label_or_printer_is_refused_by_its_field() {
    let stub = StubPrinter::recording().await;
    let svc = Service::start("").await;
    let right = |language: &str| {
        let profile = json!({"language": language});
        request(&stub.address(), &profile, &label(&right_items()))
    };
    let many = vec![right_items()[0].clone(); 201];
    #[rustfmt::skip]
    let wrong = [
        ("/label", "width_mm", json!(9.9), "bad_request", "label.width_mm 9.9 is outside 10..=300"),
        ("/label", "height_mm", json!(300.1), "bad_request", "label.height_mm 300.1 is outside"),
        ("/label", "width_mm", json!(58.25), "bad_request", "58.25 has more than one decimal"),
        ("/label", "width_mm", json!("58"), "bad_request", "label.width_mm: invalid type"),
        ("/label", "media", json!("roll"), "bad_request", "label.media: unknown variant"),
        ("/label", "gap_mm", json!(20.5), "bad_request", "label.gap_mm 20.5 is outside 0..=20"),
        ("/label", "copies", json!(0), "bad_request", "label.copies 0 is outside 1..=999"),
        ("/label", "copies", json!(1000), "bad_request", "label.copies 1000 is outside"),
        ("/label", "offset_x_mm", json!(20.5), "bad_request", "label.offset_x_mm 20.5 is outside -20..=20"),
        ("/label", "offset_y_mm", json!(-21), "bad_request", "label.offset_y_mm -21 is outside"),
        ("/label", "direction", json!(2), "bad_request", "label.direction 2 is outside 0..=1"),
        ("/label", "after_print", json!("rewind"), "bad_request", "label.after_print: unknown variant"),
        ("/label", "print_mode", json!("ink"), "bad_request", "label.print_mode: unknown variant"),
        ("/label", "cut_every", json!(2), "bad_request", "label.cut_every is for \"after_print\": \"cut\""),
        ("/label", "cut", json!("full"), "bad_request", "label.cut is for \"after_print\": \"cut\" only"),
        ("/label", "cut", json!("half"), "bad_request", "label.cut: unknown variant"),
        ("/label", "feed_mm", json!(5), "bad_request", "label.feed_mm is for continuous media only"),
        ("/label", "items", json!([]), "bad_request", "items is empty"),
        ("/label", "items", json!(many), "bad_request", "201 is outside 1..=200"),
        ("/label", "depth_mm", json!(1), "bad_request", "unknown field `depth_mm`"),
        ("", "label", json!([]), "bad_request", "label must be a label"),
        ("", "items", json!([]), "bad_request", "unknown field `items`"),
        ("", "schema_version", json!(1), "bad_schema_version", "must be 2"),
        ("", "job_id", json!(""), "bad_request", "job_id"),
        ("", "printer", json!(["front"]), "bad_request", "label printer's description"),
        ("/printer", "profile", json!({"base": "58mm"}), "bad_request", "unknown field `profile`"),
        ("/printer", "label_profile", json!({}), "bad_printer", "missing field `language`"),
        ("/printer/label_profile", "language", json!("epl"), "bad_printer", "label_profile.language: "),
        ("/printer/label_profile", "dpi", json!(204), "bad_printer", "label_profile: dpi 204 is not one of 203, 300, 600"),
        ("/printer/label_profile", "code_page", json!("cp1125"), "bad_printer", "label_profile.code_page: "),
        ("/printer/label_profile", "speed", json!(0), "bad_printer", "speed 0 is outside 1..="),
        ("/printer/label_profile", "tear", json!(1), "bad_request", "unknown field `tear`"),
        ("/printer/connection", "address", json!("x"), "bad_printer", "printer.connection: address"),
    ];
    for (at, field, value, reason, part) in wrong {
        for language in ["tspl", "zpl"] {
            let mut body = right(language);
            body.pointer_mut(at).unwrap()[field] = value.clone();
            let a = refused(&svc, &body, reason, part).await;
            assert_eq!(a["item_index"], Value::Null, "{a}");
        }
    }
    #[rustfmt::skip]
    let wrong = [
        ("tspl", "density", json!(16), "density 16 is outside 0..=15"),
        ("zpl", "density", json!(31), "density 31 is outside 0..=30"),
        ("tspl", "speed", json!(19), "speed 19 is outside 1..=18"),
        ("zpl", "speed", json!(15), "speed 15 is outside 1..=14"),
        ("zpl", "code_page", json!("cp1251"), "code_page \"cp1251\" is not for zpl"),
    ];
    for (language, field, value, part) in wrong {
        let mut body = right(language);
        body["printer"]["label_profile"][field] = value;
        refused(&svc, &body, "bad_printer", part).await;
    }
    let mut body = right("tspl");
    body["label"]["media"] = json!("continuous");
    body["label"]["gap_mm"] = json!(0);
    refused(&svc, &body, "bad_request", "gap_mm is not for continuous").await;
    for (feed, part) in [(100.5, "is outside 0..=100"), (1.25, "one decimal")] {
        let mut body = right("zpl");
        body["label"]["media"] = json!("continuous");
        body["label"]["feed_mm"] = json!(feed);
        refused(&svc, &body, "bad_request", part).await;
    }
    for every in [0, 1000] {
        let mut body = right("zpl");
        body["label"]["after_print"] = json!("cut");
        body["label"]["cut_every"] = json!(every);
        refused(&svc, &body, "bad_request", "is outside 1..=999").await;
    }
    // ZPL moves a label up by 120 dots at most, 240 at 600 dpi; TSPL by an inch.
    for (language, dpi, offset, right_one) in [
        ("zpl", 203, -15.1, false),
        ("zpl", 300, -10.1, true),
        ("zpl", 300, -11.0, false),
        ("zpl", 600, -10.1, true),
        ("zpl", 600, -11.0, false),
        ("zpl", 203, 20.0, true),
        ("tspl", 203, -20.0, true),
    ] {
        let mut body = right(language);
        body["printer"]["label_profile"]["dpi"] = json!(dpi);
        body["label"]["offset_y_mm"] = json!(offset);
        if right_one {
            let (code, a) = post(&svc, "/v2/label/preview", &body).await;
            assert_eq!(code, 200, "{offset} at {dpi}: {a}");
        } else {
            let part = "and zpl moves a label up by";
            refused(&svc, &body, "bad_request", part).await;
        }
    }

    // A driver draws pages.
    let mut body = right("tspl");
    body["printer"]["connection"] = json!({"kind": "windows_driver", "printer": "P"});
    let reason = "raw_needs_a_byte_connection";
    let part = "a label needs a connection that takes bytes";
    refused(&svc, &body, reason, part).await;
    assert_eq!(stub.connections(), 0);
}

#[tokio::test]
async fn a_letter_that_may_not_be_replaced_refuses_the_label() {
    let svc = Service::start("").await;
    let items = json!([
        {"kind": "text", "x_mm": 0, "y_mm": 0, "text": "ґ"},
        {"kind": "text", "x_mm": 0, "y_mm": 0, "text": "a☺"},
    ]);
    let profile = json!({"language": "tspl", "unencodable": "refuse"});
    let mut body = request("192.0.2.10:9100", &profile, &label(&items));
    let reason = "char_not_in_code_page";
    let a = refused(&svc, &body, reason, "cannot be printed in code page cp1251").await;
    assert_eq!(a["item_index"], 1);
    assert_eq!(a["character"], "☺");
    // A control character is refused whatever the profile says, in both languages.
    for profile in [json!({"language": "tspl"}), json!({"language": "zpl"})] {
        for sign in ["\n", "\u{1B}", "\u{85}"] {
            body["printer"]["label_profile"] = profile.clone();
            body["label"]["items"][1]["text"] = json!(format!("a{sign}b"));
            let a = refused(&svc, &body, reason, "(a control character)").await;
            assert_eq!(a["character"], sign);
        }
    }
}

// ── a batch ──────────────────────────────────────────────────────────────────

/// Two records of a template, one of them with a value nobody asks for.
fn batch() -> Value {
    let mut batch = label(&json!([
        {"kind": "text", "x_mm": 2, "y_mm": 2, "field": "name"},
        {"kind": "line", "x_mm": 0, "y_mm": 8, "width_mm": 58, "height_mm": 0.5},
        {"kind": "barcode", "x_mm": 2, "y_mm": 10, "symbology": "ean13", "field": "code"},
    ]));
    batch["records"] = json!([
        {"values": {"name": "Хліб", "code": "482000000001", "price": "32.50"}},
        {"copies": 3, "values": {"name": "Молоко", "code": "4006381333931"}},
    ]);
    batch
}

#[test]
fn a_batch_is_a_label_for_each_record() {
    let mut batch = batch();
    batch["direction"] = json!(1);
    let tspl = made(&batch, &json!({"language": "tspl", "density": 8}));
    let line = "BAR 0,64,464,4\r\n";
    let want = [
        "SIZE 58 mm,40 mm\r\nGAP 2 mm,0 mm\r\nDIRECTION 1\r\nCODEPAGE 1251\r\nDENSITY 8\r\n",
        "CLS\r\nTEXT 16,16,\"2\",0,1,1,\"Хліб\"\r\n",
        line,
        "BARCODE 16,80,\"EAN13\",80,1,0,2,2,\"482000000001\"\r\nPRINT 1,1\r\n",
        "CLS\r\nTEXT 16,16,\"2\",0,1,1,\"Молоко\"\r\n",
        line,
        "BARCODE 16,80,\"EAN13\",80,1,0,2,2,\"400638133393\"\r\nPRINT 1,3\r\n",
    ];
    assert_eq!(tspl.shown(), want.concat());
    let bytes = tspl.bytes();
    assert_eq!(bytes.len(), want.concat().chars().count());
    let bread = b"\"\xD5\xEB\xB3\xE1\"";
    assert!(bytes.windows(bread.len()).any(|w| w == bread));

    let zpl = made(&batch, &json!({"language": "zpl", "speed": 4}));
    let head = "^XA\n^CI28\n^PW464\n^LL320\n^MNY\n^POI\n^PR4\n";
    let line = "^FO0,64^GB464,4,4^FS\n";
    let want = [
        head,
        "^FO16,16^A0N,20,20^FDХліб^FS\n",
        line,
        "^FO16,80^BY2,3^BEN,80,Y,N^FD482000000001^FS\n^PQ1\n^XZ\n",
        head,
        "^FO16,16^A0N,20,20^FDМолоко^FS\n",
        line,
        "^FO16,80^BY2,3^BEN,80,Y,N^FD400638133393^FS\n^PQ3\n^XZ\n",
    ];
    assert_eq!(zpl.shown(), want.concat());
    assert_eq!(zpl.bytes(), want.concat().as_bytes());
}

/// Every kind that has something in it takes it from a record, and prints what a single label does.
#[test]
fn every_item_with_a_content_may_have_a_field() {
    for language in ["tspl", "zpl"] {
        let profile = json!({"language": language});
        for item in right_items().as_array().unwrap() {
            let own = ["text", "data"];
            let own = own.into_iter().find(|key| item[*key].is_string());
            let mut of_a_field = item.clone();
            let of_the_item = of_a_field.as_object_mut().unwrap();
            let Some(content) = own.and_then(|own| of_the_item.remove(own)) else {
                assert!(["line", "box"].contains(&item["kind"].as_str().unwrap()));
                continue;
            };
            of_the_item.insert("field".into(), json!("f"));
            let mut batch = label(&json!([of_a_field]));
            batch["records"] = json!([{"values": {"f": content}}]);
            let batch = made(&batch, &profile).shown();
            let (command, _) = command(language, item);
            assert!(batch.contains(&command), "{batch}, not {command}");
        }
    }
}

/// A letter of the template is one letter, however many labels it is on.
#[test]
fn what_is_replaced_in_a_batch_is_counted_by_the_text() {
    let mut batch = batch();
    let own = json!({"kind": "text", "x_mm": 2, "y_mm": 30, "text": "☺"});
    batch["items"].as_array_mut().unwrap().push(own);
    batch["records"][1]["values"]["name"] = json!("☺ 漢");
    let made = made(&batch, &json!({"language": "tspl"}));
    let names: String = made.substituted.characters.iter().collect();
    assert_eq!((made.substituted.count, names.as_str()), (3, "☺漢"));
}

#[tokio::test]
async fn a_wrong_batch_is_refused_by_its_record_and_its_item() {
    let stub = StubPrinter::recording().await;
    let svc = Service::start("").await;
    let of = |language: &str| {
        let mut body = request(&stub.address(), &json!({"language": language}), &batch());
        let code = json!({"kind": "qr", "x_mm": 40, "y_mm": 20, "field": "qr"});
        let image = json!({"kind": "image", "x_mm": 1, "y_mm": 30, "field": "logo"});
        let items = body["label"]["items"].as_array_mut().unwrap();
        items.extend([code, image]);
        for record in body["label"]["records"].as_array_mut().unwrap() {
            record["values"]["qr"] = json!("a");
            record["values"]["logo"] = json!(picture(&["#"]));
        }
        body
    };
    let tall = json!(png(1, &[0; 200]));
    #[rustfmt::skip]
    let wrong = [
        ("name", json!(null), 0, "bad_request", "values: invalid type: null, expected a string"),
        ("price", json!(32.5), 0, "bad_request", "values: invalid type: floating point"),
        ("name", json!("a\nb"), 0, "char_not_in_code_page", "item 0: U+000A (a control"),
        ("code", json!("12345"), 2, "bad_request", "item 2: barcode.data of ean13 must be 12"),
        ("code", json!("4006381333932"), 2, "bad_request", "check digit 2, and it must be 1"),
        ("qr", json!(""), 3, "bad_request", "item 3: qr.data must be 1 to 2331"),
        ("logo", json!("?"), 4, "bad_request", "item 4: image.data is not base64"),
        ("logo", tall, 4, "bad_request", "item 4: image: it ends at dot 9 across"),
    ];
    for language in ["tspl", "zpl"] {
        for (field, value, item, reason, part) in &wrong {
            let mut body = of(language);
            body["label"]["records"][1]["values"][field] = value.clone();
            let a = refused(&svc, &body, reason, part).await;
            let text = a["reason_text"].as_str().unwrap();
            assert!(text.starts_with("record 1: "), "{text}");
            assert_eq!(a["record_index"], 1, "{a}");
            // Of a record that cannot be read no item is known.
            let of_an_item = !part.starts_with("values");
            assert_eq!(a["item_index"] == *item, of_an_item, "{a}");
        }
        for (field, item) in [("name", 0), ("code", 2), ("qr", 3), ("logo", 4)] {
            let mut body = of(language);
            let values = &mut body["label"]["records"][1]["values"];
            values.as_object_mut().unwrap().remove(field);
            let kind = body["label"]["items"][item]["kind"].clone();
            let kind = kind.as_str().unwrap();
            let part = format!("{kind}.field \"{field}\" is not in its values");
            let part = format!("record 1: item {item}: {part}");
            let a = refused(&svc, &body, "bad_request", &part).await;
            assert_eq!(a["record_index"], 1, "{a}");
            assert_eq!(a["item_index"], item, "{a}");
        }
    }

    // What only one language does not take, and a letter that may not be replaced.
    let mut body = of("tspl");
    body["label"]["records"][0]["values"]["name"] = json!("a\\[R]");
    let part = "record 0: item 0: text.text has \"\\\\[\" in it";
    refused(&svc, &body, "bad_request", part).await;
    body["label"]["records"][0]["values"]["name"] = json!("漢");
    body["printer"]["label_profile"]["unencodable"] = json!("refuse");
    let a = refused(&svc, &body, "char_not_in_code_page", "record 0: item 0").await;
    assert_eq!(a["character"], "漢", "{a}");
    assert_eq!(a["record_index"], 0, "{a}");
    assert_eq!(stub.connections(), 0);
}

#[tokio::test]
async fn a_batch_that_is_put_together_wrong_is_refused() {
    let svc = Service::start("").await;
    type Change<'a> = &'a dyn Fn(&mut Value);
    let of = |change: Change| {
        let profile = json!({"language": "tspl"});
        let mut body = request("192.0.2.10:9100", &profile, &batch());
        change(&mut body["label"]);
        body
    };
    let one = json!({"values": {"name": "a", "code": "482000000001"}});
    #[rustfmt::skip]
    let wrong: [(Change, &str); 13] = [
        (&|l| l["records"] = Value::Null, "item 0: text.field is for a label with records"),
        (&|l| l["records"] = json!([]), "label.records: their number 0 is outside 1..=1000"),
        (&|l| l["records"] = json!(vec![one.clone(); 1001]), "their number 1001 is outside"),
        (&|l| l["records"] = json!({}), "label.records: invalid type: map, expected a sequence"),
        (&|l| l["records"][1] = json!("a"), "record 1: it must be a JSON object"),
        (&|l| l["records"][1] = json!({"copies": 2}), "record 1: missing field `values`"),
        (&|l| l["records"][1]["copy"] = json!(2), "record 1: unknown field `copy`"),
        (&|l| l["records"][1]["copies"] = json!(0), "record 1: copies 0 is outside 1..=999"),
        (&|l| l["records"][0]["copies"] = json!(1000), "record 0: copies 1000 is outside"),
        (&|l| l["copies"] = json!(1), "label.copies is not for a label with records"),
        (&|l| l["items"] = json!([{"kind": "text", "x_mm": 0, "y_mm": 0, "text": "a"}]),
            "label.records: no item has a field"),
        (&|l| l["items"][0]["text"] = json!("a"), "item 0: text.text or field: give one or"),
        (&|l| l["items"][2]["field"] = Value::Null, "item 2: barcode.data is missing (or field"),
    ];
    for (change, part) in wrong {
        refused(&svc, &of(change), "bad_request", part).await;
    }
    let none = of(&|l| l["items"][1]["field"] = json!("name"));
    refused(&svc, &none, "bad_request", "unknown field `field`").await;
}

/// All of it together has a limit, whatever a record is.
#[test]
fn a_batch_is_no_longer_than_it_may_be() {
    // 1 mebibyte is the most of a single label; here each has a half.
    let white = png(2048, &vec![255; 2048 * 2048]);
    let mut label = json!({"width_mm": 300, "height_mm": 300, "items": [
        {"kind": "text", "x_mm": 0, "y_mm": 0, "field": "n"},
        {"kind": "image", "x_mm": 0, "y_mm": 0, "data": white}]});
    let profile = json!({"language": "tspl", "dpi": 600});
    let profile: LabelProfile = serde_json::from_value(profile).unwrap();
    let mut of = |records: usize| {
        label["records"] = json!(vec![json!({"values": {"n": "a"}}); records]);
        let label: Label = serde_json::from_value(label.clone()).unwrap();
        ready(&label, &profile, &Fonts::default()).map(|ready| ready.bytes().len())
    };
    assert!((3_600_000..4_194_304).contains(&of(7).unwrap()));
    let refused = of(8).unwrap_err();
    assert_eq!((refused.code, refused.record_index), ("bad_request", None));
    let text = refused.text;
    let part = "bytes at least, more than 4194304: send it in parts";
    assert!(text.starts_with("the batch comes to 4"), "{text}");
    assert!(text.ends_with(part), "{text}");
}

/// A batch is one job, by one id, and its preview has the first two records.
#[tokio::test]
async fn a_batch_goes_the_way_of_a_label() {
    let stub = StubPrinter::recording().await;
    let svc = Service::start("").await;
    for language in ["tspl", "zpl"] {
        let profile = json!({"language": language});
        let mut body = request(&stub.address(), &profile, &batch());
        let two = made(&body["label"], &profile);
        let (_, shown) = post(&svc, "/v2/label/preview", &body).await;
        assert_eq!(shown["commands"], json!(two.shown()));
        for (more, line) in [(1, "… 1 more record\n"), (198, "… 198 more records\n")] {
            let records = body["label"]["records"].as_array_mut().unwrap();
            records.truncate(2);
            records.extend(vec![records[0].clone(); more]);
            let (code, shown) = post(&svc, "/v2/label/preview", &body).await;
            assert_eq!(code, 200, "{shown}");
            assert_eq!(shown["commands"], json!(two.shown() + line));
            assert_eq!(shown["bytes"], made(&body["label"], &profile).bytes().len());
        }
        let before = stub.connections();
        body["job_id"] = json!(language);
        let (code, a) = post(&svc, "/v2/label", &body).await;
        let want = json!({"schema_version": 2, "outcome": "printed", "job_id": language});
        assert_eq!((code, a), (200, want));
        let jobs = stub.wait_jobs(before + 1, SOON).await;
        assert_eq!(jobs[before], made(&body["label"], &profile).bytes());
        let prints = match language {
            "tspl" => "PRINT 1,",
            _ => "^PQ",
        };
        assert_eq!(count(&jobs[before], prints), 200);
        // Again, and then with one copy more of one label.
        let (_, a) = post(&svc, "/v2/label", &body).await;
        assert_eq!(a["duplicate"], true, "{a}");
        body["label"]["records"][199]["copies"] = json!(2);
        let (_, a) = post(&svc, "/v2/label", &body).await;
        assert_eq!(a["job_id_reused"], true, "{a}");
        stub.wait_jobs(before + 2, SOON).await;
        assert_eq!(stub.connections(), before + 2);
    }
}

/// How many times `what` is in `bytes`.
fn count(bytes: &[u8], what: &str) -> usize {
    let at = bytes.windows(what.len());
    at.filter(|w| *w == what.as_bytes()).count()
}

/// A printer takes a batch as fast as it prints it, so its time grows with the labels; a single label
/// has the ordinary one, whatever its copies are.
#[tokio::test]
async fn a_slow_printer_has_time_for_every_label_of_a_batch() {
    let long = json!({"kind": "text", "x_mm": 0, "y_mm": 0, "text": "a".repeat(3000)});
    let mut single = label(&json!(vec![long; 100]));
    single["copies"] = json!(3);
    let mut batch = single.clone();
    batch.as_object_mut().unwrap().remove("copies");
    batch["items"][0] = json!({"kind": "text", "x_mm": 0, "y_mm": 0, "field": "n"});
    batch["records"] = json!([{"values": {"n": "a"}}, {"copies": 2, "values": {"n": "b"}}]);
    let profile = json!({"language": "tspl"});
    let settings = "write_timeout_ms = 300\nlabel_time_ms = 700";
    let svc = Service::start(settings).await;

    let stub = StubPrinter::paused().await;
    // What did not go out by then is said to have had this long: three labels, and what every job has.
    for (label, within) in [(&single, "within 300 ms"), (&batch, "within 2400 ms")] {
        let body = request(&stub.address(), &profile, label);
        let (code, a) = post(&svc, "/v2/label", &body).await;
        let said = (code, a["reason_code"].as_str());
        assert_eq!(said, (502, Some("device_timeout")), "{a}");
        let text = a["reason_text"].as_str().unwrap();
        assert!(text.contains(within), "{text}, not {within}");
    }

    let stub = StubPrinter::paused().await;
    let body = request(&stub.address(), &profile, &batch);
    let later = async {
        tokio::time::sleep(Duration::from_millis(900)).await;
        stub.release();
    };
    let ((code, a), ()) = tokio::join!(post(&svc, "/v2/label", &body), later);
    assert_eq!((code, &a["outcome"]), (200, &json!("printed")), "{a}");
    let jobs = stub.wait_jobs(1, SOON).await;
    assert_eq!(jobs[0], made(&batch, &profile).bytes());
}

#[test]
fn the_time_of_a_batch_has_an_end() {
    let records = |copies: &[u16]| -> Vec<Record> {
        let of = |n: &u16| Record {
            copies: Some(*n),
            ..Record::default()
        };
        copies.iter().map(of).collect()
    };
    let (five, each) = (Duration::from_secs(5), Duration::from_millis(1500));
    let time = |records: &[Record], each| time_of_a_batch(records, five, each).as_millis();
    assert_eq!(time(&records(&[1, 4]), each), 12_500);
    assert_eq!(time(&records(&[999]), Duration::ZERO), 5_000);
    let many = records(&[999; 1000]);
    assert_eq!(time(&many, Duration::from_secs(60)), 3_600_000);
}

// ── the way through the service ──────────────────────────────────────────────

#[tokio::test]
async fn a_label_goes_the_way_of_a_raw_job() {
    let stub = StubPrinter::recording().await;
    let svc = Service::start("").await;
    let (_, about) = svc.get("/v2/about").await;
    let features = about["features"].as_array().unwrap();
    assert!(features.contains(&json!("label")), "{about}");

    let profile = json!({"language": "tspl"});
    let items = json!([{"kind": "text", "x_mm": 1, "y_mm": 1, "text": "Їжа ☺"}]);
    let mut body = request(&stub.address(), &profile, &label(&items));
    let bytes = made(&body["label"], &profile).bytes();
    let (code, shown) = post(&svc, "/v2/label/preview", &body).await;
    assert_eq!((code, &shown["bytes"]), (200, &json!(bytes.len())));
    let commands = shown["commands"].as_str().unwrap();
    let end = "1,1,\"Їжа ?\"\r\nPRINT 1,1\r\n";
    assert!(commands.ends_with(end), "{shown}");
    let replaced = json!({"count": 1, "characters": "☺"});
    assert_eq!(shown["substituted"], replaced);
    // A preview needs no printer.
    assert_eq!(stub.connections(), 0);

    body["job_id"] = json!("one");
    let (code, a) = post(&svc, "/v2/label", &body).await;
    let want = json!({"schema_version": 2, "outcome": "printed", "job_id": "one",
                      "substituted": replaced});
    assert_eq!((code, &a), (200, &want));
    let jobs = stub.wait_jobs(1, SOON).await;
    assert_eq!(jobs, std::slice::from_ref(&bytes));

    // The same label again; then the same id with another one.
    let (_, a) = post(&svc, "/v2/label", &body).await;
    assert_eq!(a["duplicate"], true, "{a}");
    assert_eq!(a["substituted"], replaced, "{a}");
    let raw = json!({"schema_version": 2, "connection": body["printer"]["connection"],
        "mode": "wait", "job_id": "one", "data": BASE64_STANDARD.encode(&bytes)});
    let (_, a) = post(&svc, "/v2/raw", &raw).await;
    assert_eq!(a["duplicate"], true, "{a}");
    assert_eq!(stub.connections(), 1);
    body["label"]["copies"] = json!(2);
    body["mode"] = json!("queue");
    let (code, a) = post(&svc, "/v2/label", &body).await;
    assert_eq!((code, &a["outcome"]), (200, &json!("queued")), "{a}");
    assert_eq!(a["job_id_reused"], true, "{a}");
    let jobs = stub.wait_jobs(2, SOON).await;
    assert!(jobs[1].ends_with(b"PRINT 1,2\r\n"));

    let nobody = refusing_address();
    body["printer"]["connection"]["address"] = json!(nobody.to_string());
    body["mode"] = json!("wait");
    let (code, a) = post(&svc, "/v2/label", &body).await;
    let said = (code, a["outcome"].as_str(), a["reason_code"].as_str());
    assert_eq!(said, (502, Some("failed"), Some("device_connect")), "{a}");
}

/// The settings that leave out raw jobs leave labels: the service makes their bytes.
#[tokio::test]
async fn a_service_without_raw_jobs_prints_labels() {
    let stub = StubPrinter::recording().await;
    let profile = json!({"language": "zpl"});
    let body = request(&stub.address(), &profile, &label(&right_items()));
    let svc = Service::start_with(Settings::from_toml("allow_raw = false").unwrap()).await;
    let (code, a) = post(&svc, "/v2/label", &body).await;
    assert_eq!((code, &a["outcome"]), (200, &json!("printed")), "{a}");
    assert!(stub.wait_jobs(1, SOON).await[0].starts_with(b"^XA\n"));

    let none = Settings::from_toml("allow_described_printer = false").unwrap();
    let svc = Service::start_with(none).await;
    let (code, a) = post(&svc, "/v2/label", &body).await;
    let said = (code, a["reason_code"].as_str());
    assert_eq!(said, (403, Some("described_printer_off")), "{a}");
    assert_eq!(stub.connections(), 1);
}
