//! The test label: what of it is on a label of each size, its bytes, and the route.

mod support;

use std::time::Duration;

use print_contract::v2::label::{LabelCodePage, LabelItem, LabelLanguage};
use print_service::codepage::CodePage;
use print_service::drawn::{lay_out, sans};
use print_service::test_label::items;
use serde_json::{json, Value};
use support::{Service, StubPrinter};

const SOON: Duration = Duration::from_secs(5);

/// What is on it, in few words.
fn on_it(
    size: (f64, f64),
    dpi: u16,
    language: LabelLanguage,
    fonts: &[&str],
) -> Option<Vec<String>> {
    let fonts: Vec<String> = fonts.iter().map(|f| f.to_string()).collect();
    let shown = items(size, dpi, language, &fonts)?;
    let named = shown.iter().map(|(page, item)| match item {
        LabelItem::Text { text, size_pt, .. } => {
            let words = text.as_deref().unwrap();
            let page = page.map_or(String::new(), |p| format!("{p:?}: "));
            let size = size_pt.map_or(String::new(), |pt| format!(", {pt} pt"));
            format!("{page}{words}{size}")
        }
        other => other.kind().to_string(),
    });
    Some(named.collect())
}

const SAMPLE: &str = "Їжак, ґава, єдність, зʼїзд";

#[test]
fn a_label_has_as_much_of_it_as_there_is_place_for() {
    use LabelLanguage::{Tspl, Zpl};
    let whole = [
        "box",
        "100 x 60 mm, 203 dpi, tspl",
        SAMPLE,
        "Cp866: 866 Їжак, ґава, єдність, зʼїзд",
        "Cp1251: 1251 Їжак, ґава, єдність, зʼїзд",
        "Utf8: UTF-8 Їжак, ґава, єдність, зʼїзд",
        "служба: Їжак, ґава, єдність, зʼїзд, 10 pt",
        "Їжак, ґава, єдність, зʼїзд, 10 pt",
        "Їжак, ґава, єдність, зʼїзд, 10 pt",
        "barcode",
        "datamatrix",
        "qr",
    ];
    let got = on_it((100.0, 60.0), 203, Tspl, &["A.TTF", "B.TTF"]);
    assert_eq!(got.unwrap(), whole);
    // ZPL has one page.
    let got = on_it((100.0, 60.0), 203, Zpl, &["E:A.TTF"]);
    let mut of_zpl = whole.to_vec();
    of_zpl[1] = "100 x 60 mm, 203 dpi, zpl";
    of_zpl.drain(3..6);
    of_zpl.remove(4);
    assert_eq!(got.unwrap(), of_zpl);

    // On a narrow one the codes are one under another, and a line of large letters has fewer words.
    let got = on_it((40.0, 80.0), 203, Tspl, &["A.TTF"]).unwrap();
    let rest = [
        "служба: Їжак, ґава, 10 pt",
        "Їжак, ґава, 10 pt",
        "barcode",
        "datamatrix",
        "qr",
    ];
    assert_eq!(got[6..], rest);

    // A small one: three words after the names of the pages, and no place for a code.
    let got = on_it((30.0, 20.0), 203, Tspl, &[]).unwrap();
    let small = [
        "box",
        "30 x 20 mm, 203 dpi, tspl",
        SAMPLE,
        "Cp866: 866 Їжак, ґава, єдність",
        "Cp1251: 1251 Їжак, ґава, єдність",
        "Utf8: UTF-8 Їжак, ґава, єдність",
        "служба: Їжак, 10 pt",
    ];
    assert_eq!(got, small);

    // What does not fit ends it: the bar code by its width, though a DataMatrix would; a line by its
    // height.
    let got = on_it((30.0, 80.0), 203, Tspl, &["A.TTF"]).unwrap();
    assert_eq!(got[2..7], small[2..]);
    assert_eq!(got[7..], ["Їжак, ґава, 10 pt"]);
    // The line the service draws ends nothing: where it is too high, the next one may still be there.
    let without_it = (120..200).any(|height| {
        let size = (30.0, f64::from(height) / 10.0);
        let got = on_it(size, 203, Tspl, &["A.TTF"]).unwrap();
        got[6.min(got.len())..] == ["Їжак, ґава, 10 pt"]
    });
    assert!(without_it);
    let got = on_it((30.0, 12.0), 203, Tspl, &["A.TTF"]).unwrap();
    assert_eq!(got[2..], small[2..5]);

    // A tiny one has no place for the first line.
    for (language, dpi) in [(Tspl, 203), (Zpl, 300), (Tspl, 600)] {
        assert_eq!(on_it((10.0, 10.0), dpi, language, &[]), None);
    }
}

#[test]
fn the_letters_are_about_as_high_whatever_the_dots() {
    for (dpi, font, times) in [(203, "2", 1), (300, "1", 2), (600, "2", 3)] {
        let shown = items((100.0, 60.0), dpi, LabelLanguage::Tspl, &[]).unwrap();
        let LabelItem::Text {
            font: got, scale_y, ..
        } = &shown[1].1
        else {
            panic!("{shown:?}")
        };
        assert_eq!((got.as_deref(), *scale_y), (Some(font), Some(times)));
    }
    let shown = items((100.0, 60.0), 203, LabelLanguage::Tspl, &[]).unwrap();
    let pages: Vec<LabelCodePage> = shown.iter().filter_map(|(page, _)| *page).collect();
    let all = [
        LabelCodePage::Cp866,
        LabelCodePage::Cp1251,
        LabelCodePage::Utf8,
    ];
    assert_eq!(pages, all);
}

// ── the bytes and the route ──────────────────────────────────────────────────

/// `<dots>`: the line the service draws.
const TSPL: &str = "SIZE 58 mm,50 mm\r\n\
    GAP 2 mm,0 mm\r\n\
    CLS\r\n\
    CODEPAGE 1251\r\n\
    BOX 8,8,455,391,2\r\n\
    TEXT 16,16,\"2\",0,1,1,\"58 x 50 mm, 203 dpi, tspl\"\r\n\
    TEXT 16,40,\"2\",0,1,1,\"Їжак, ґава, єдність, з'їзд\"\r\n\
    CODEPAGE 866\r\n\
    TEXT 16,64,\"2\",0,1,1,\"866 Їжак, гава, єднiсть, з'їзд\"\r\n\
    CODEPAGE 1251\r\n\
    TEXT 16,88,\"2\",0,1,1,\"1251 Їжак, ґава, єдність, з'їзд\"\r\n\
    CODEPAGE UTF-8\r\n\
    TEXT 16,112,\"2\",0,1,1,\"UTF-8 Їжак, ґава, єдність, зʼїзд\"\r\n\
    CODEPAGE 1251\r\n\
    BITMAP 16,136,<dots>\r\n\
    TEXT 16,173,\"SANS.TTF\",0,10,10,\"Їжак, ґава, єдність\"\r\n\
    BARCODE 24,220,\"128\",64,0,0,2,2,\"TEST-128\"\r\n\
    DMATRIX 286,220,178,180,c126,x4,\"TEST\"\r\n\
    QRCODE 350,220,M,4,A,0,M2,\"TEST\"\r\n\
    PRINT 1,1\r\n";

const ZPL: &str = "^XA\n^CI28\n^PW464\n^LL400\n^MNY\n\
    ^FO8,8^GB448,384,2^FS\n\
    ^FO16,16^A0N,20,20^FD58 x 50 mm, 203 dpi, zpl^FS\n\
    ^FO16,40^A0N,20,20^FDЇжак, ґава, єдність, зʼїзд^FS\n\
    ^FO16,64^GFA,<dots>^FS\n\
    ^FO24,109^BY2,3^BCN,64,N,N,N^FDTEST-128^FS\n\
    ^FO286,109^BXN,4,200,,,,_^FDTEST^FS\n\
    ^FO350,109^BQN,2,4^FDMA,TEST^FS\n\
    ^PQ1\n^XZ";

/// [`TSPL`] or [`ZPL`] as a person sees it, and its bytes.
fn with_the_dots(label: &str) -> (String, Vec<u8>) {
    let line = lay_out(&sans(), "служба: Їжак, ґава, єдність", 28, None);
    let line = line.unwrap().picture();
    let (across, rows, dots) = (line.width().div_ceil(8), line.height(), line.packed());
    let count = dots.len();
    let (before, after) = label.split_once("<dots>").unwrap();
    if label == ZPL {
        let head = format!("{before}{count},{count},{across},");
        let hex: String = dots.iter().map(|byte| format!("{byte:02X}")).collect();
        let shown = format!("{head}<{} bytes>{after}", 2 * count);
        (shown, format!("{head}{hex}{after}").into_bytes())
    } else {
        let head = format!("{before}{across},{rows},0,");
        let mut bytes = Vec::new();
        let mut page = "1251";
        for line in head.split_inclusive("\r\n") {
            page = line
                .strip_prefix("CODEPAGE ")
                .map_or(page, |named| named.trim_end());
            bytes.extend(on_page(page, line));
        }
        bytes.extend(dots.iter().map(|byte| !byte));
        bytes.extend(on_page(page, after));
        (format!("{head}<{count} bytes>{after}"), bytes)
    }
}

async fn post(svc: &Service, path: &str, body: &Value) -> (u16, Value) {
    svc.post_raw(path, &body.to_string()).await
}

fn request(address: &str, language: &str, fonts: &Value) -> Value {
    json!({"schema_version": 2, "mode": "wait", "job_id": "test-1", "fonts": fonts,
        "label": {"width_mm": 58, "height_mm": 50},
        "printer": {"connection": {"kind": "tcp", "address": address},
                    "label_profile": {"language": language}}})
}

/// The bytes of a letter on the page of a TSPL label.
fn on_page(page: &str, text: &str) -> Vec<u8> {
    let single = |table: CodePage| {
        let byte = |c: char| match c.is_ascii() {
            true => c as u8,
            false => table.encode(c).unwrap(),
        };
        text.chars().map(byte).collect()
    };
    match page {
        "UTF-8" => text.as_bytes().to_vec(),
        "866" => single(CodePage::Cp866),
        _ => single(CodePage::Cp1251),
    }
}

#[tokio::test]
async fn it_is_printed_as_any_label() {
    let printer = StubPrinter::recording().await;
    let svc = Service::start("").await;
    for (n, (language, fonts, label)) in [
        ("tspl", json!(["SANS.TTF"]), TSPL),
        ("zpl", json!(null), ZPL),
    ]
    .into_iter()
    .enumerate()
    {
        let (shown, bytes) = with_the_dots(label);
        let mut body = request(&printer.address(), language, &fonts);
        // What a page lacks is shown, and is no refusal.
        body["printer"]["label_profile"]["unencodable"] = json!("refuse");
        let (code, preview) = post(&svc, "/v2/label/test/preview", &body).await;
        assert_eq!(code, 200, "{preview}");
        assert_eq!(preview["commands"], shown);
        assert_eq!(preview["bytes"], bytes.len());
        for repeat in [false, true] {
            let (code, a) = post(&svc, "/v2/label/test", &body).await;
            assert_eq!((code, &a["outcome"]), (200, &json!("printed")), "{a}");
            assert_eq!(a["duplicate"] == true, repeat, "{a}");
        }
        // Of the profile's page alone, and not of those that are shown beside it.
        let lacks = json!({"count": 1, "characters": "ʼ"});
        let want = (language == "tspl").then_some(&lacks);
        assert_eq!(preview.get("substituted"), want);
        let jobs = printer.wait_jobs(n + 1, SOON).await;
        assert_eq!(jobs.len(), n + 1);
        assert!(jobs[n] == bytes, "{}", String::from_utf8_lossy(&jobs[n]));
    }
}

#[tokio::test]
async fn a_printer_of_the_settings_gets_one_by_its_name_alone() {
    let printer = StubPrinter::recording().await;
    let address = printer.address();
    let entry = format!(
        "[[label_printer]]\nname = \"shelf\"\nwidth_mm = 58\nheight_mm = 50\n\
         connection = {{ kind = \"tcp\", address = \"{address}\" }}\n\
         label_profile = {{ language = \"zpl\" }}\n"
    );
    let svc = Service::start(&entry).await;
    let body = json!({"schema_version": 2, "mode": "wait", "printer": "shelf"});
    let (code, a) = post(&svc, "/v2/label/test", &body).await;
    assert_eq!((code, &a["outcome"]), (200, &json!("printed")), "{a}");
    let (_, bytes) = with_the_dots(ZPL);
    assert_eq!(printer.wait_jobs(1, SOON).await, [bytes]);

    let mut other = body.clone();
    other["label"] = json!({"height_mm": 30, "direction": 1});
    let (_, shown) = post(&svc, "/v2/label/test/preview", &other).await;
    let commands = shown["commands"].as_str().unwrap();
    assert!(commands.contains("^LL240\n^MNY\n^POI\n"), "{commands}");
    assert!(commands.contains("58 x 30 mm"), "{commands}");
}

#[tokio::test]
async fn what_is_wrong_in_the_request_is_named() {
    let printer = StubPrinter::recording().await;
    let svc = Service::start("").await;
    let right = request(&printer.address(), "tspl", &json!([]));
    let five = json!(["A.TTF", "B.TTF", "C.TTF", "D.TTF", "E.TTF"]);
    #[rustfmt::skip]
    let wrong = [
        ("fonts", five, "fonts: 5 of them, more than 4"),
        ("fonts", json!(["A.TTF", "3"]), "fonts[1]: \"3\" is no TrueType font (NAME.TTF)"),
        ("fonts", json!(["E:A.TTF"]), "fonts[0]: font \"E:A.TTF\" is not a font's name"),
        ("fonts", json!("A.TTF"), "fonts: invalid type"),
        ("label", json!({"width_mm": 20, "height_mm": 40}), "it is too small for a test label"),
        ("label", json!({"width_mm": 5, "height_mm": 40}), "label.width_mm 5 is outside"),
        ("label", json!({"width_mm": 58}), "label.height_mm is missing"),
        ("label", json!(null), "label.width_mm is missing"),
        ("label", json!({"width_mm": 58, "items": []}), "label: unknown field `items`"),
        ("label", json!([]), "label"),
        ("job_id", json!("a b\n"), "job_id"),
        ("printer", json!("shelf"), "no label printer named \"shelf\""),
    ];
    for (key, value, part) in wrong {
        let mut body = right.clone();
        body[key] = value;
        let (code, a) = post(&svc, "/v2/label/test", &body).await;
        let text = a["reason_text"].as_str().unwrap();
        assert!([400, 404].contains(&code) && text.contains(part), "{a}");
        let (_, shown) = post(&svc, "/v2/label/test/preview", &body).await;
        assert_eq!(shown["reason_text"], a["reason_text"]);
    }
    assert_eq!(printer.connections(), 0);
}
