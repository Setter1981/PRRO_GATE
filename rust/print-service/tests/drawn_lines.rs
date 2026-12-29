//! A receipt whose letters the service draws (`"text": "service"`, `"unencodable": "draw"`): each line of
//! it is a picture with the letters where the printer's own would be, and what is not to be drawn is as
//! it always was.

mod support;

use std::path::Path;
use std::time::Duration;

use print_contract::Align;
use print_service::codepage::CodePage;
use print_service::drawn::{Fonts, GridLine, Mono};
use print_service::picture::Picture;
use serde_json::{json, Value};
use support::{described_job, printed, Service, StubPrinter};

const SOON: Duration = Duration::from_secs(10);

/// The files the built-in fonts are made of.
const OF_THE_SERVICE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/fonts");

/// What a printer got: a band of a raster image, or what is between two of them.
#[derive(Debug, Clone, PartialEq)]
enum Part {
    Band(Vec<Vec<bool>>),
    Bytes(Vec<u8>),
}

fn parts(bytes: &[u8]) -> Vec<Part> {
    let mut all = Vec::new();
    let mut between = Vec::new();
    let mut rest = bytes;
    while let Some(first) = rest.first() {
        if !rest.starts_with(&[0x1D, b'v', b'0', 0]) {
            between.push(*first);
            rest = &rest[1..];
            continue;
        }
        if !between.is_empty() {
            all.push(Part::Bytes(std::mem::take(&mut between)));
        }
        let both = |at: usize| usize::from(rest[at]) + 256 * usize::from(rest[at + 1]);
        let (across, rows) = (both(4), both(6));
        let data = &rest[8..8 + across * rows];
        let bit = |byte: &u8, n: usize| byte & (0x80 >> n) != 0;
        let row = |row: &[u8]| (0..8 * across).map(|x| bit(&row[x / 8], x % 8)).collect();
        all.push(Part::Band(data.chunks(across).map(row).collect()));
        rest = &rest[8 + across * rows..];
    }
    if !between.is_empty() {
        all.push(Part::Bytes(between));
    }
    all
}

fn bands(bytes: &[u8]) -> Vec<Vec<Vec<bool>>> {
    let band = |part| match part {
        Part::Band(band) => Some(band),
        Part::Bytes(_) => None,
    };
    parts(bytes).into_iter().filter_map(band).collect()
}

fn ink(band: &[Vec<bool>]) -> usize {
    band.iter().flatten().filter(|dot| **dot).count()
}

/// What `items` are on paper by a profile: the answer, and the bytes after the head of the job.
async fn on_paper(profile: &Value, items: &Value) -> (Value, Vec<u8>) {
    let stub = StubPrinter::recording().await;
    printed(&stub, &described_job(&stub.address(), profile, items)).await
}

async fn shown(profile: &Value, items: &Value) -> Vec<Value> {
    let svc = Service::start("").await;
    let body = described_job("192.0.2.10:9100", profile, items);
    let (code, preview) = svc.post_raw("/v2/preview", &body.to_string()).await;
    assert_eq!(code, 200, "{preview}");
    preview["lines"].as_array().unwrap().clone()
}

/// `profile` with more in it.
fn and(profile: &Value, more: &Value) -> Value {
    let mut whole = profile.clone();
    for (key, value) in more.as_object().unwrap() {
        whole[key] = value.clone();
    }
    whole
}

/// A receipt with every kind of a line, its letters all in the page.
fn receipt() -> Value {
    json!([
        {"kind": "text", "text": "МАГАЗИН", "align": "center", "bold": true, "size": "double"},
        {"kind": "text", "text": "вул. Довга 17, перший поверх, вхід з двору", "align": "right"},
        {"kind": "rule", "ch": "="},
        {"kind": "pair", "left": "Хліб", "right": "25.00"},
        {"kind": "pair", "left": "Сир твердий", "right": "1 234.50", "condensed": true},
        {"kind": "table",
         "columns": [{"share": 3}, {"share": 1, "align": "right"}, {"share": 2, "align": "right"}],
         "rows": [[{"text": "Кава мелена"}, {"text": "2"}, {"text": "310.00", "bold": true}],
                  [{"text": "Чай"}, {"text": "1"}, {"text": "95.40"}]]},
        {"kind": "text", "text": "дрібно\n\nі ще", "condensed": true, "underline": true},
        {"kind": "text", "text": "широко", "width": 3, "inverse": true},
        {"kind": "text", "text": "високо", "height": 2},
    ])
}

// ── "text": "service" ────────────────────────────────────────────────────────

#[tokio::test]
async fn there_is_a_picture_of_the_papers_width_for_each_printed_line() {
    let items = receipt();
    for (base, dots) in [("58mm", 384), ("80mm", 576)] {
        let usual = json!({"base": base, "code_page": "cp1251"});
        let (answer, bytes) = on_paper(&usual, &items).await;
        assert_eq!(answer.get("substituted"), None, "{answer}");
        assert_eq!(bands(&bytes), Vec::<Vec<Vec<bool>>>::new());
        let lines = bytes.iter().filter(|b| **b == b'\n').count();

        let drawn = and(&usual, &json!({"text": "service"}));
        let (answer, bytes) = on_paper(&drawn, &items).await;
        assert_eq!(answer.get("substituted"), None, "{answer}");
        let bands = bands(&bytes);
        assert_eq!(bands.len(), lines, "{base}");
        // Each has the width of the paper and the height of its letters, and begins at the left edge.
        let shown = shown(&drawn, &items).await;
        assert_eq!(shown.len(), lines);
        for (band, line) in bands.iter().zip(&shown) {
            let high = line["scale"][1].as_u64().unwrap_or(1);
            let high = if line["double"].is_null() { high } else { 2 };
            assert_eq!(band.len() as u64, 24 * high, "{line}");
            assert!(band.iter().all(|row| row.len() == dots), "{line}");
        }
        let between = |part: &Part| match part {
            Part::Bytes(bytes) => Some(bytes.clone()),
            Part::Band(_) => None,
        };
        let between: Vec<Vec<u8>> = parts(&bytes).iter().filter_map(between).collect();
        assert_eq!(between, vec![b"\x1Ba\x00".to_vec(); lines]);
    }
}

/// The dots of a band from one letter's place to the next.
fn has_ink(band: &[Vec<bool>], from: usize, wide: usize) -> bool {
    band.iter().any(|row| row[from..from + wide].contains(&true))
}

/// Letters are where the printer's own font has them: a place of a letter has dots, that of a space has
/// none, in the lines as they are laid out for both.
#[tokio::test]
async fn the_columns_are_at_the_places_of_the_printers_own_letters() {
    let table = |condensed: bool| {
        json!({"kind": "table", "condensed": condensed,
            "columns": [{"share": 3}, {"share": 1, "align": "right"}, {"share": 2, "align": "right"}],
            "rows": [[{"text": "Moka"}, {"text": "2"}, {"text": "310 00", "bold": true}],
                     [{"text": "Tea"}, {"text": "10"}, {"text": "95 40"}]]})
    };
    let items = json!([
        {"kind": "pair", "left": "Bread", "right": "25 00"},
        table(false),
        {"kind": "pair", "left": "Bread", "right": "25 00", "condensed": true},
        table(true),
        {"kind": "text", "text": "M M", "align": "center"},
        {"kind": "text", "text": "M M", "align": "right", "condensed": true},
        {"kind": "text", "text": "M M", "align": "right", "width": 4, "height": 2},
    ]);
    for (more, dots, usual, small) in [
        (json!({"base": "58mm"}), 384, 32, 42),
        (json!({"base": "80mm"}), 576, 48, 64),
        (json!({"base": "80mm", "chars_per_line": 42}), 576, 42, 64),
    ] {
        let drawn = and(&more, &json!({"text": "service"}));
        let lines = shown(&drawn, &items).await;
        assert_eq!(lines, shown(&more, &items).await);
        let (_, bytes) = on_paper(&drawn, &items).await;
        let bands = bands(&bytes);
        assert_eq!(bands.len(), lines.len());
        for (band, line) in bands.iter().zip(&lines) {
            let text: Vec<char> = line["text"].as_str().unwrap().chars().collect();
            let chars = if line["condensed"] == true {
                small
            } else {
                usual
            };
            let times = line["scale"][0].as_u64().unwrap_or(1) as usize;
            let wide = dots / chars * times;
            let free = dots - wide * text.len();
            let begin = match line["align"].as_str().unwrap_or("left") {
                "left" => 0,
                "center" => free / 2,
                _ => free,
            };
            assert!(!has_ink(band, 0, begin), "{line}");
            for (n, c) in text.iter().enumerate() {
                let there = has_ink(band, begin + n * wide, wide);
                assert_eq!(there, *c != ' ', "the letter {n} of {line}, {more}");
            }
        }
    }
}

/// What is printed beside the letters is not touched by it.
#[tokio::test]
async fn only_the_letters_are_drawn() {
    let items = json!([
        {"kind": "qr", "data": "1"},
        {"kind": "barcode", "data": "A17"},
        {"kind": "feed", "lines": 2},
        {"kind": "drawer"},
        {"kind": "cut"},
    ]);
    let usual = json!({"base": "80mm", "drawer": true, "feed_before": 1, "cut_after": true});
    let drawn = and(&usual, &json!({"text": "service"}));
    let before = on_paper(&usual, &items).await.1;
    assert_eq!(on_paper(&drawn, &items).await.1, before);

    // The letters under a bar code the service draws are lines too.
    let items = json!([{"kind": "barcode", "data": "A17"}]);
    let raster = |more: Value| and(&json!({"base": "80mm", "barcode": "raster"}), &more);
    let of_the_printer = on_paper(&raster(json!({})), &items).await.1;
    assert!(of_the_printer.ends_with(b"\x1Ba\x01\x1B!\x00A17\n"));
    let drawn = on_paper(&raster(json!({"text": "service"})), &items).await.1;
    let (own, drawn) = (bands(&of_the_printer), bands(&drawn));
    assert_eq!(drawn.len(), own.len() + 1);
    assert_eq!(drawn[..own.len()], own);
    let letters = &drawn[own.len()];
    // In the middle: three letters of 12 dots.
    assert!(!has_ink(letters, 0, 270) && !has_ink(letters, 306, 270));
    assert!(has_ink(letters, 270, 36));
}

#[tokio::test]
async fn the_lines_go_the_way_the_printer_takes_pictures() {
    let items = json!([{"kind": "text", "text": "один\nдва"}, {"kind": "text", "text": "три"}]);
    let profile = json!({"base": "58mm", "text": "service", "qr": "bit_image"});
    let (_, bytes) = on_paper(&profile, &items).await;
    let begins = b"\x1Ba\x00\x1B3\x18\x1B*\x21\x80\x01";
    let ends = b"\n\x1B2";
    let one = begins.len() + 3 * 384 + ends.len();
    assert_eq!(bytes.len(), 3 * one);
    for line in bytes.chunks(one) {
        assert!(line.starts_with(begins) && line.ends_with(ends));
    }
}

// ── "unencodable": "draw" ────────────────────────────────────────────────────

/// Letters of the DOS page and others; which lines have the others is counted from the page itself.
#[tokio::test]
async fn only_the_lines_with_a_letter_the_page_lacks_are_drawn() {
    let items = json!([
        {"kind": "text", "text": "Чек\nвід каси\nСума\nДякуємо\nСпасибо", "align": "center",
         "bold": true},
        {"kind": "pair", "left": "Сир", "right": "25.00"},
        {"kind": "pair", "left": "Хліб", "right": "12.50"},
        {"kind": "table", "columns": [{"share": 1}, {"share": 1}],
         "rows": [[{"text": "Кава"}, {"text": "1"}], [{"text": "Чай «Їжак»"}, {"text": "2"}]]},
        {"kind": "rule", "ch": "-"},
        {"kind": "rule", "ch": "—"},
        {"kind": "rule", "ch": "═"},
    ]);
    let profile = json!({"base": "58mm", "unencodable": "draw"});
    let lines = shown(&profile, &items).await;
    let lacks = |line: &Value| {
        let text = line["text"].as_str().unwrap();
        text.chars().any(|c| CodePage::Cp866.encode(c).is_none())
    };
    let wanted: Vec<bool> = lines.iter().map(lacks).collect();
    let drawn = [1, 6, 8, 10].map(|n: usize| wanted[n]);
    assert_eq!((drawn, lines.len()), ([true; 4], 12));
    assert_eq!(wanted.iter().filter(|drawn| **drawn).count(), 4);

    let (answer, bytes) = on_paper(&profile, &items).await;
    assert_eq!(answer.get("substituted"), None, "{answer}");
    // A band is a drawn line, and each line feed ends a printed one.
    let mut came = Vec::new();
    for part in parts(&bytes) {
        match part {
            Part::Band(band) => {
                assert_eq!((band.len(), band[0].len()), (24, 384));
                came.push(true);
            }
            Part::Bytes(bytes) => {
                came.extend(bytes.iter().filter(|b| **b == b'\n').map(|_| false));
            }
        }
    }
    assert_eq!(came, wanted);
}

/// The printer's own text goes on after a drawn line as it was before it.
#[tokio::test]
async fn the_lines_around_a_drawn_one_keep_their_look() {
    let items = json!([
        {"kind": "text", "text": "abc\nі\ndef", "align": "center", "bold": true, "width": 2,
         "underline": true, "condensed": true},
    ]);
    let profile = json!({"base": "58mm", "unencodable": "draw"});
    let (_, bytes) = on_paper(&profile, &items).await;
    let look = |line: &[u8]| {
        let (on, off) = (
            b"\x1Ba\x01\x1B!\x08\x1BM\x01\x1D!\x10\x1B-\x01",
            b"\x1B-\x00\x1D!\x00\x1BM\x00",
        );
        [&on[..], line, off].concat()
    };
    let parts = parts(&bytes);
    let [Part::Bytes(before), Part::Band(_), Part::Bytes(after)] = &parts[..] else {
        panic!("{} parts", parts.len());
    };
    assert_eq!(before, &[look(b"abc\n"), b"\x1Ba\x00".to_vec()].concat());
    assert_eq!(after, &look(b"def\n"));
}

/// With nothing to draw, the bytes are those of a profile without the key.
#[tokio::test]
async fn a_receipt_the_page_has_whole_is_the_printers_own() {
    let items = receipt();
    for page in ["cp1251", "cp1125"] {
        let usual = json!({"base": "80mm", "code_page": page});
        let draw = and(&usual, &json!({"unencodable": "draw"}));
        let before = on_paper(&usual, &items).await.1;
        assert_eq!(on_paper(&draw, &items).await.1, before, "{page}");
        let said = and(&usual, &json!({"text": "printer"}));
        assert_eq!(on_paper(&said, &items).await.1, before, "{page}");
    }
}

#[tokio::test]
async fn a_letter_the_font_lacks_is_replaced_and_told() {
    let items = json!([{"kind": "text", "text": "漢 Їжак і ґава"}]);
    for more in [
        json!({"text": "service"}),
        // It has nothing to do then.
        json!({"text": "service", "unencodable": "refuse"}),
        json!({"unencodable": "draw"}),
    ] {
        let profile = and(&json!({"base": "58mm"}), &more);
        let (answer, bytes) = on_paper(&profile, &items).await;
        let told = json!({"count": 1, "characters": "漢"});
        assert_eq!(answer["substituted"], told, "{answer}");
        assert_eq!(bands(&bytes).len(), 1);
        assert_eq!(shown(&profile, &items).await[0]["text"], "? Їжак і ґава");
    }
    // Where nothing else is lacking, the stand-in is the printer's own.
    let items = json!([{"kind": "text", "text": "漢"}]);
    let profile = json!({"base": "58mm", "unencodable": "draw"});
    let (_, bytes) = on_paper(&profile, &items).await;
    assert_eq!(bytes, b"\x1Ba\x00\x1B!\x00?\n");
}

#[tokio::test]
async fn a_control_character_is_refused_in_a_drawn_line_too() {
    let svc = Service::start("").await;
    for more in [
        json!({"text": "service"}),
        json!({"unencodable": "draw"}),
        json!({}),
    ] {
        let profile = and(&json!({"base": "58mm"}), &more);
        for item in [
            json!({"kind": "text", "text": "і\u{1B}@"}),
            json!({"kind": "pair", "left": "і\u{7}", "right": "1"}),
            json!({"kind": "table", "columns": [{"share": 1}], "rows": [[{"text": "і\u{0}"}]]}),
            json!({"kind": "rule", "ch": "\u{1D}"}),
        ] {
            let items = json!([{"kind": "text", "text": "x"}, item]);
            let body = described_job("192.0.2.10:9100", &profile, &items);
            let (code, a) = svc.post_raw("/v2/print", &body.to_string()).await;
            let said = (a["reason_code"].as_str(), a["item_index"].as_u64());
            let wanted = (Some("char_not_in_code_page"), Some(1));
            assert_eq!((code, said), (400, wanted), "{a}");
        }
    }
}

// ── the letters ──────────────────────────────────────────────────────────────

fn line<'t>(text: &'t str, bold: bool) -> GridLine<'t> {
    GridLine {
        spans: vec![(text, bold)],
        align: Align::Left,
        chars: 32,
        times: (1, 1),
        underline: false,
        inverse: false,
    }
}

fn drawn(line: &GridLine) -> Picture {
    Mono::default().line(line, 384)
}

fn black(picture: &Picture) -> u32 {
    let row = |y| (0..picture.width()).filter(move |x| picture.dark(*x, y)).count();
    (0..picture.height()).map(row).sum::<usize>() as u32
}

/// All that a code page has can be drawn: a line is drawn for one letter of it, the others are then
/// drawn with it.
#[test]
fn both_fonts_have_the_letters_of_every_page() {
    let fonts = Fonts::default();
    for font in ["mono", "mono-bold"] {
        let face = fonts.face(font).unwrap();
        for c in "іїєґІЇЄҐʼ’«»№₴€…–—".chars() {
            assert!(face.has(c), "{font}: {c}");
            assert!(black(&drawn(&line(&c.to_string(), font != "mono"))) > 0, "{c}");
        }
        for page in CodePage::ALL {
            let high = page.high_half().iter().filter(|c| page.encode(**c).is_some());
            for c in (' '..='~').chain(high.copied()) {
                assert!(face.has(c), "{font}: {c:?} of {page:?}");
            }
        }
    }
    assert_ne!(
        drawn(&line("ї", false)).packed(),
        drawn(&line("і", false)).packed()
    );
}

#[test]
fn the_letters_have_the_look_that_is_asked() {
    let text = "Сума 25.00";
    let usual = drawn(&line(text, false));
    let ink = black(&usual);
    let place = 10 * 12 * 24;
    assert!(ink > place / 20 && ink < place / 3, "{ink} of {place}");
    assert!(black(&drawn(&line(text, true))) * 5 > ink * 6);

    let inverse = drawn(&GridLine {
        inverse: true,
        ..line(text, false)
    });
    // The place of the letters is black, the letters are white in it.
    assert_eq!(black(&inverse), place - ink);
    assert!(inverse.dark(0, 0) && inverse.dark(119, 23) && !inverse.dark(120, 0));

    let under = drawn(&GridLine {
        underline: true,
        ..line(text, false)
    });
    assert!((0..384).all(|x| under.dark(x, 23) == (x < 120 || usual.dark(x, 23))));
    assert!((0..384).all(|x| (0..23).all(|y| under.dark(x, y) == usual.dark(x, y))));

    // Twice as wide and three times as high: the letters take the place of so many.
    let large = drawn(&GridLine {
        times: (2, 3),
        ..line(text, false)
    });
    assert_eq!((large.width(), large.height()), (384, 72));
    let times = black(&large) / ink;
    assert!((5..=6).contains(&times), "{times}");
    let smaller = |x, y| (0..2).any(|i| (0..3).any(|j| large.dark(2 * x + i, 3 * y + j)));
    let near = |x: u32, y: u32| {
        let (left, up) = (x.saturating_sub(1), y.saturating_sub(1));
        (left..=x + 1).any(|x| (up..=(y + 1).min(23)).any(|y| usual.dark(x, y)))
    };
    assert!((0..191).all(|x| (0..24).all(|y| !smaller(x, y) || near(x, y))));
}

/// Bold as a job asks for it, a whole line of it and a cell of a table.
#[tokio::test]
async fn the_bold_letters_of_a_job_are_blacker() {
    let items = |bold: bool| {
        json!([
            {"kind": "text", "text": "Сума", "bold": bold},
            {"kind": "pair", "left": "Сума", "right": "25.00", "bold": bold},
            {"kind": "table", "columns": [{"share": 1}], "rows": [[{"text": "Сума", "bold": bold}]]},
        ])
    };
    let profile = json!({"base": "58mm", "text": "service"});
    let usual = bands(&on_paper(&profile, &items(false)).await.1);
    let bold = bands(&on_paper(&profile, &items(true)).await.1);
    assert_eq!((usual.len(), bold.len()), (3, 3));
    for (usual, bold) in usual.iter().zip(&bold) {
        let (usual, bold) = (ink(usual), ink(bold));
        assert!(bold * 5 > usual * 6, "{usual} and {bold}");
    }
    assert_eq!(ink(&usual[0]), ink(&usual[2]));
}

// ── the fonts and the profile ────────────────────────────────────────────────

fn copy(from: &str, dir: &Path, name: &str) {
    std::fs::copy(format!("{OF_THE_SERVICE}/{from}"), dir.join(name)).unwrap();
}

#[tokio::test]
async fn a_monospaced_font_of_the_folder_is_used_and_no_other() {
    let dir = tempfile::tempdir().unwrap();
    copy("DejaVuSansMono-Bold.ttf", dir.path(), "Till.ttf");
    copy("DejaVuSans.ttf", dir.path(), "Shop.ttf");
    let svc = Service::start(&format!("fonts_dir = '{}'", dir.path().display())).await;
    let stub = StubPrinter::recording().await;
    let of = |more: Value, bold: bool| {
        let items = json!([{"kind": "text", "text": "Їжак", "bold": bold}]);
        let profile = and(&json!({"base": "58mm", "text": "service"}), &more);
        described_job(&stub.address(), &profile, &items).to_string()
    };
    for (more, bold) in [
        (json!({}), true),
        (json!({"text_font": "Till.ttf"}), false),
        (json!({"text_font": "mono-bold"}), false),
        (json!({"text_font_bold": "Till.ttf"}), true),
        (json!({}), false),
        (json!({"text_font_bold": "mono"}), true),
    ] {
        let (code, a) = svc.post_raw("/v2/print", &of(more, bold)).await;
        assert_eq!((code, a["outcome"].as_str()), (200, Some("printed")), "{a}");
    }
    let jobs = stub.wait_jobs(6, SOON).await;
    assert!(jobs[..4].iter().all(|job| *job == jobs[0]));
    assert!(jobs[4] != jobs[0] && jobs[5] == jobs[4]);

    let e = "is not monospaced: its letters are of different widths";
    for (more, why) in [
        (json!({"text_font": "Shop.ttf"}), format!("text_font: font \"Shop.ttf\" {e}")),
        (json!({"text_font": "sans"}), format!("text_font: font \"sans\" {e}")),
        (
            json!({"text_font_bold": "sans-bold"}),
            format!("text_font_bold: font \"sans-bold\" {e}"),
        ),
        (
            json!({"text_font": "None.ttf"}),
            "text_font: font \"None.ttf\": it is not in the folder".into(),
        ),
        (
            json!({"text_font": "serif"}),
            "text_font: font \"serif\" is neither \"sans\"".into(),
        ),
        // Whether anything is drawn with it or not.
        (
            json!({"text": "printer", "text_font": "sans"}),
            format!("text_font: font \"sans\" {e}"),
        ),
    ] {
        let (code, a) = svc.post_raw("/v2/print", &of(more, false)).await;
        assert_eq!((code, a["reason_code"].as_str()), (400, Some("bad_printer")), "{a}");
        let text = a["reason_text"].as_str().unwrap();
        assert!(text.starts_with(&format!("printer.profile: {why}")), "{text}, not {why}");
    }
    let (_, list) = svc.get("/v2/printers").await;
    let names = json!(["sans", "sans-bold", "mono", "mono-bold", "Shop.ttf", "Till.ttf"]);
    assert_eq!(list["fonts"], names);
}

#[tokio::test]
async fn what_cannot_be_drawn_is_refused_by_its_name() {
    let svc = Service::start("").await;
    let tcp = json!({"kind": "tcp", "address": "192.0.2.10:9100"});
    let driver = json!({"kind": "windows_driver", "printer": "P"});
    for (connection, more, why) in [
        (&tcp, json!({"text": "service", "image": "none"}), "text \"service\" needs a printer that"),
        (
            &tcp,
            json!({"unencodable": "draw", "image": "none"}),
            "unencodable \"draw\" needs a printer that",
        ),
        (&driver, json!({"text": "service"}), "text is not for a windows_driver"),
        (&driver, json!({"text": "printer"}), "text is not for a windows_driver"),
        (&driver, json!({"text_font": "mono"}), "text_font is not for a windows_driver"),
        (&driver, json!({"text_font_bold": "mono"}), "text_font_bold is not for a windows_driver"),
        (&driver, json!({"unencodable": "draw"}), "unencodable \"draw\" is not for a windows_driver"),
    ] {
        let profile = and(&json!({"base": "58mm"}), &more);
        let printer = json!({"connection": connection, "profile": profile});
        let items = json!([{"kind": "text", "text": "x"}]);
        let body = json!({"schema_version": 2, "printer": printer, "mode": "wait", "items": items});
        let (code, a) = svc.post_raw("/v2/print", &body.to_string()).await;
        assert_eq!((code, a["reason_code"].as_str()), (400, Some("bad_printer")), "{a}");
        let text = a["reason_text"].as_str().unwrap();
        assert!(text.starts_with(&format!("printer.profile: {why}")), "{text}, not {why}");
    }
    // A label's text says itself who draws it.
    let body = json!({"schema_version": 2, "mode": "wait",
        "printer": {"connection": tcp, "label_profile": {"language": "zpl", "unencodable": "draw"}},
        "label": {"width_mm": 58, "height_mm": 40,
                  "items": [{"kind": "text", "x_mm": 2, "y_mm": 3, "text": "x"}]}});
    let (code, a) = svc.post_raw("/v2/label", &body.to_string()).await;
    assert_eq!((code, a["reason_code"].as_str()), (400, Some("bad_printer")), "{a}");
    let text = a["reason_text"].as_str().unwrap();
    assert!(text.contains("unencodable \"draw\" is for the lines of a receipt"), "{text}");
}

// ── the test sheet ───────────────────────────────────────────────────────────

/// After the words in every code page there is a line the service draws, or two of them on a narrow
/// paper: whoever sets the printer up sees that this way works.
#[tokio::test]
async fn the_test_sheet_has_a_drawn_line() {
    let svc = Service::start("").await;
    for (profile, lines) in [
        (json!({"base": "80mm"}), 1),
        (json!({"base": "58mm"}), 2),
        (json!({"base": "80mm", "unencodable": "refuse"}), 1),
        (json!({"base": "80mm", "image": "none"}), 0),
    ] {
        let stub = StubPrinter::recording().await;
        let connection = json!({"kind": "tcp", "address": stub.address()});
        let printer = json!({"connection": connection, "profile": profile});
        let body = json!({"schema_version": 2, "printer": printer});
        let (code, a) = svc.post_raw("/v2/test", &body.to_string()).await;
        assert_eq!((code, a["outcome"].as_str()), (200, Some("printed")), "{a}");
        let sheet = stub.wait_jobs(1, SOON).await.remove(0);
        let parts = parts(&sheet);
        let drawn = bands(&sheet);
        assert_eq!(drawn.len(), lines, "{profile}");
        assert!(drawn.iter().all(|band| ink(band) > 200), "{profile}");
        if let Part::Bytes(before) = &parts[0] {
            let pages = before.windows(12).filter(|w| w.starts_with(b"cp1251/46 "));
            assert_eq!(pages.count(), 1, "{profile}");
        }
    }
    // A sheet of a printer that has all its lines drawn is drawn too, its own page never needed.
    let stub = StubPrinter::recording().await;
    let connection = json!({"kind": "tcp", "address": stub.address()});
    let printer = json!({"connection": connection, "profile": {"base": "58mm", "text": "service"}});
    let body = json!({"schema_version": 2, "printer": printer});
    let (code, a) = svc.post_raw("/v2/test", &body.to_string()).await;
    assert_eq!((code, a["outcome"].as_str()), (200, Some("printed")), "{a}");
    assert_eq!(a.get("substituted"), None, "{a}");
    let sheet = stub.wait_jobs(1, SOON).await.remove(0);
    assert!(bands(&sheet).len() > 30);
}
