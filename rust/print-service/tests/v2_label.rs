//! `POST /v2/label`: a label in the language of a label printer. The bytes of every item and every
//! media in both languages, what is refused, and the way of a label through the service.

mod support;

use std::time::Duration;

use base64::prelude::{Engine, BASE64_STANDARD};
use print_contract::v2::label::{Label, LabelProfile};
use print_service::label::{check_profile, ready, Ready};
use print_service::Settings;
use serde_json::{json, Value};
use support::{refusing_address, Service, StubPrinter};

const SOON: Duration = Duration::from_secs(10);

// ── the bytes ────────────────────────────────────────────────────────────────

fn made(label: &Value, profile: &Value) -> Ready {
    let label: Label = serde_json::from_value(label.clone()).unwrap();
    let profile: LabelProfile = serde_json::from_value(profile.clone()).unwrap();
    check_profile(&profile).unwrap();
    ready(&label, &profile).unwrap_or_else(|r| panic!("{r:?}"))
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

const TSPL_HEAD: &str =
    "SIZE 58 mm,40 mm\r\nGAP 2 mm,0 mm\r\nDIRECTION 1\r\nCLS\r\nCODEPAGE 1251\r\n";
const TSPL_TAIL: &str = "PRINT 1,1\r\n";
const ZPL_HEAD: &str = "^XA\n^CI28\n^PW464\n^LL320\n^MNY\n";
const ZPL_TAIL: &str = "^PQ1\n^XZ";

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
    assert_eq!(command("zpl", &text("a_5E")).0, "^FO0,0^A0N,20,20^FDa_5E^FS\n");

    // The data of codes.
    let code = |data: &str| {
        json!({"kind": "barcode", "x_mm": 0, "y_mm": 0, "symbology": "code128", "data": data})
    };
    let (shown, _) = command("zpl", &code("a>b^c~d"));
    assert_eq!(shown, "^FO0,0^BY2,3^BCN,80,Y,N,N^FDa>0b><c>=d^FS\n");
    let (shown, _) = command("tspl", &code("5\"~"));
    assert_eq!(shown, "BARCODE 0,0,\"128\",80,1,0,2,2,\"5\\[\"]~\"\r\n");
    let qr = |data: &str| {
        json!({"kind": "qr", "x_mm": 0, "y_mm": 0, "data": data, "cell": 5, "ecc": "H"})
    };
    let (shown, _) = command("zpl", &qr("a^\nb"));
    assert_eq!(shown, "^FO0,0^BQN,2,5^FH^FDHA,a_5E_0Ab^FS\n");
    // Not of ASCII alone: as so many bytes of UTF-8, on every code page.
    let (shown, _) = command("zpl", &qr("Чай_"));
    assert_eq!(shown, "^FO0,0^BQN,2,5^FDHM,B0007Чай_^FS\n");
    let (_, bytes) = command("tspl", &qr("Чай\""));
    let want = "QRCODE 0,0,H,5,M,0,M2,\"B0007Чай\\[\"]\"\r\n";
    assert_eq!(bytes, want.as_bytes());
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
    let image = json!({"kind": "image", "x_mm": 0, "y_mm": 0, "data": png(2100, &vec![255; 2100 * 2100])});
    let refused = |language: &str, items: Value| {
        let label = json!({"width_mm": 300, "height_mm": 300, "items": items});
        let label: Label = serde_json::from_value(label).unwrap();
        let profile = json!({"language": language, "dpi": 600});
        ready(&label, &serde_json::from_value(profile).unwrap()).map_err(|r| (r.code, r.text))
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
        (json!({"media": "gap", "gap_mm": 3.5}), "GAP 3.5 mm,0 mm", "^MNY"),
        (json!({"media": "black_mark"}), "BLINE 2 mm,0 mm", "^MNM"),
        (json!({"media": "black_mark", "gap_mm": 5}), "BLINE 5 mm,0 mm", "^MNM"),
        (json!({"media": "continuous"}), "GAP 0,0", "^MNN"),
    ] {
        let mut label = json!({"width_mm": 30.5, "height_mm": 20, "copies": 12, "items": dot});
        let more = more.as_object().unwrap().clone();
        label.as_object_mut().unwrap().extend(more);
        let profile = json!({"language": "tspl", "code_page": "cp866", "density": 0, "speed": 18});
        let want = [
            "SIZE 30.5 mm,20 mm",
            tspl,
            "DIRECTION 1",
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
        let head = bytes.split(|b| *b == b'\r').nth(4).unwrap();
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
        for (n, field, value, part) in [
            (0, "x_mm", json!(58), "text.x_mm 58 is not on the label"),
            (0, "x_mm", json!(-0.1), "text.x_mm -0.1 is not on the label"),
            (0, "y_mm", json!(40), "text.y_mm 40 is not on the label"),
            (0, "y_mm", json!("1"), "text.y_mm: invalid type"),
            (0, "rotate", json!(45), "text.rotate 45 is not one of 0, 90"),
            (0, "font", json!("a\"b"), "text.font \"a\\\"b\" is not a font's"),
            (0, "font", json!(""), "text.font \"\" is not a font's name"),
            (0, "scale_x", json!(11), "text.scale_x 11 is outside 1..=10"),
            (0, "scale_y", json!(0), "text.scale_y 0 is outside 1..=10"),
            (0, "size", json!(2), "unknown field `size`"),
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
        ] {
            let mut body = body(language);
            body["label"]["items"][n][field] = value;
            let a = refused(&svc, &body, "bad_request", part).await;
            assert_eq!(a["item_index"], n, "{a}");
        }
        let mut wrong = body(language);
        wrong["label"]["items"][2] = json!({"kind": "rule"});
        let a = refused(&svc, &wrong, "unknown_item", "known: text, barcode, qr, image").await;
        assert_eq!(a["item_index"], 2);
    }
    // A picture that is higher than what is left of the label: nothing of it is lost in silence.
    let mut high = body("tspl");
    high["label"]["items"][3]["data"] = json!(png(1, &[0; 200]));
    refused(&svc, &high, "bad_request", "image: it ends at dot 241 across and 360 down").await;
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
    for (n, field, value, with, part) in [
        (0, "text", json!("a\\[R]"), "tspl", part),
        (2, "data", json!("\\["), "tspl", part),
        (0, "height_mm", json!(3), "tspl", "text.height_mm is not for tspl"),
        (1, "module", json!(9), "tspl", "barcode.module 9 is outside 1..=8"),
        (0, "font", json!("TSS24.BF2"), "zpl", "one character, A to Z or 0"),
        (0, "font", json!("a"), "zpl", "one character, A to Z or 0 to 9"),
        (2, "rotate", json!(90), "zpl", "qr.rotate 90 is not for zpl"),
    ] {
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
    assert_eq!(command("zpl", &tall(json!({}))).0, "^FO0,0^A0N,24,24^FDa^FS\n");
    let profile = json!({"language": "zpl"});
    let both = label(&json!([tall(json!({"scale_y": 2}))]));
    let both = request(&stub.address(), &profile, &both);
    refused(&svc, &both, "bad_request", "height_mm or the scales").await;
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
    for (at, field, value, reason, part) in [
        ("/label", "width_mm", json!(9.9), "bad_request", "label.width_mm 9.9 is outside 10..=300"),
        ("/label", "height_mm", json!(300.1), "bad_request", "label.height_mm 300.1 is outside"),
        ("/label", "width_mm", json!(58.25), "bad_request", "58.25 has more than one decimal"),
        ("/label", "width_mm", json!("58"), "bad_request", "label.width_mm: invalid type"),
        ("/label", "media", json!("roll"), "bad_request", "label.media: unknown variant"),
        ("/label", "gap_mm", json!(20.5), "bad_request", "label.gap_mm 20.5 is outside 0..=20"),
        ("/label", "copies", json!(0), "bad_request", "label.copies 0 is outside 1..=999"),
        ("/label", "copies", json!(1000), "bad_request", "label.copies 1000 is outside"),
        ("/label", "items", json!([]), "bad_request", "items is empty"),
        ("/label", "items", json!(many), "bad_request", "201 is outside 1..=200"),
        ("/label", "depth_mm", json!(1), "bad_request", "unknown field `depth_mm`"),
        ("", "label", json!([]), "bad_request", "label must be a label"),
        ("", "items", json!([]), "bad_request", "unknown field `items`"),
        ("", "schema_version", json!(1), "bad_schema_version", "must be 2"),
        ("", "job_id", json!(""), "bad_request", "job_id"),
        ("", "printer", json!("front"), "bad_request", "label printer's description"),
        ("/printer", "profile", json!({"base": "58mm"}), "bad_request", "unknown field `profile`"),
        ("/printer", "label_profile", json!({}), "bad_printer", "missing field `language`"),
        ("/printer/label_profile", "language", json!("epl"), "bad_printer", "label_profile.language: "),
        ("/printer/label_profile", "dpi", json!(204), "bad_printer", "label_profile: dpi 204 is not one of 203, 300, 600"),
        ("/printer/label_profile", "code_page", json!("cp1125"), "bad_printer", "label_profile.code_page: "),
        ("/printer/label_profile", "speed", json!(0), "bad_printer", "speed 0 is outside 1..="),
        ("/printer/label_profile", "tear", json!(1), "bad_request", "unknown field `tear`"),
        ("/printer/connection", "address", json!("x"), "bad_printer", "printer.connection: address"),
    ] {
        for language in ["tspl", "zpl"] {
            let mut body = right(language);
            body.pointer_mut(at).unwrap()[field] = value.clone();
            let a = refused(&svc, &body, reason, part).await;
            assert_eq!(a["item_index"], Value::Null, "{a}");
        }
    }
    for (language, field, value, part) in [
        ("tspl", "density", json!(16), "density 16 is outside 0..=15"),
        ("zpl", "density", json!(31), "density 31 is outside 0..=30"),
        ("tspl", "speed", json!(19), "speed 19 is outside 1..=18"),
        ("zpl", "speed", json!(15), "speed 15 is outside 1..=14"),
        ("zpl", "code_page", json!("cp1251"), "code_page \"cp1251\" is not for zpl"),
    ] {
        let mut body = right(language);
        body["printer"]["label_profile"][field] = value;
        refused(&svc, &body, "bad_printer", part).await;
    }
    let mut body = right("tspl");
    body["label"]["media"] = json!("continuous");
    body["label"]["gap_mm"] = json!(0);
    refused(&svc, &body, "bad_request", "gap_mm is not for continuous").await;

    // A driver draws pages.
    let mut body = right("tspl");
    body["printer"]["connection"] = json!({"kind": "windows_driver", "printer": "P"});
    let reason = "raw_needs_a_byte_connection";
    refused(&svc, &body, reason, "a label needs a connection that takes bytes").await;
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
    assert_eq!((&a["item_index"], &a["character"]), (&json!(1), &json!("☺")));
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
    assert!(commands.ends_with("1,1,\"Їжа ?\"\r\nPRINT 1,1\r\n"), "{shown}");
    let replaced = json!({"count": 1, "characters": "☺"});
    assert_eq!(shown["substituted"], replaced);
    // A preview needs no printer.
    assert_eq!(stub.connections(), 0);

    body["job_id"] = json!("one");
    let (code, a) = post(&svc, "/v2/label", &body).await;
    let want = json!({"schema_version": 2, "outcome": "printed", "job_id": "one",
                      "substituted": replaced});
    assert_eq!((code, &a), (200, &want));
    assert_eq!(stub.wait_jobs(1, SOON).await, [bytes.clone()]);

    // The same label again; then the same id with another one.
    let (_, a) = post(&svc, "/v2/label", &body).await;
    assert_eq!((&a["duplicate"], &a["substituted"]), (&json!(true), &replaced), "{a}");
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
