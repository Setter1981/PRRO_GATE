//! A label's text that the service draws (`"render": "service"`): its letters, its lines, its place on
//! the label, the fonts, and what the answer says of it. By properties: how a letter comes out dot by dot
//! is the rasterizer's matter, but for one word at the end.

mod support;

use std::path::Path;
use std::time::Duration;

use print_contract::v2::label::{Label, LabelProfile};
use print_contract::Align;
use print_service::drawn::{lay_out, Area, Face, Fonts};
use print_service::label::ready;
use print_service::picture::Picture;
use serde_json::{json, Value};
use support::{Service, StubPrinter};

const SOON: Duration = Duration::from_secs(10);

/// The files the built-in fonts are made of.
const OF_THE_SERVICE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/fonts");
const LONG: &str = "Сир «Їжак» єдиний, витриманий, ваговий, з ґанком";

fn built_in(name: &str) -> Face {
    Fonts::default().face(name).unwrap()
}

fn area(width: u32, lines: u32, align: Align) -> Option<Area> {
    Some(Area {
        width,
        lines,
        align,
    })
}

/// How many black dots.
fn black(picture: &Picture) -> usize {
    every(picture).filter(|(x, y)| picture.dark(*x, *y)).count()
}

fn every(picture: &Picture) -> impl Iterator<Item = (u32, u32)> {
    let (width, height) = (picture.width(), picture.height());
    (0..height).flat_map(move |y| (0..width).map(move |x| (x, y)))
}

fn line(font: &str, text: &str) -> Picture {
    let face = built_in(font);
    lay_out(&face, text, 28, None).unwrap().picture()
}

// ── the letters ──────────────────────────────────────────────────────────────

#[test]
fn the_ukrainian_letters_are_in_both_built_in_fonts() {
    for font in ["sans", "sans-bold"] {
        let face = built_in(font);
        let letters = "іїєґІЇЄҐʼ’'«»№₴абвгдежзийклмнопрстуфхцчшщьюя";
        for c in letters.chars() {
            assert!(face.has(c), "{font}: {c}");
            assert!(black(&line(font, &c.to_string())) > 0, "{font}: {c}");
        }
        // The dots of the letter are its own.
        assert_ne!(line(font, "ї").packed(), line(font, "і").packed());
        assert!(!face.has('漢') && !face.has('\t') && !face.has('\n'));
    }
}

#[test]
fn a_text_has_black_dots_and_mostly_white_ones() {
    let word = line("sans", "Їжак");
    let dots = every(&word).count();
    let ink = black(&word);
    assert!(ink > dots / 20 && ink < dots / 2, "{ink} of {dots}");
    assert_eq!(black(&line("sans", "   ")), 0);
    assert!(line("sans", "   ").width() > 10);
    // Nothing at all is a picture too.
    let nothing = line("sans", "");
    assert_eq!((nothing.width(), black(&nothing)), (1, 0));
    assert!(nothing.height() > 28);
}

#[test]
fn bold_is_blacker_and_a_longer_text_wider() {
    let regular = line("sans", "Їжак");
    let bold = line("sans-bold", "Їжак");
    assert!(black(&bold) * 4 > black(&regular) * 5);
    assert_eq!(bold.height(), regular.height());
    let longer = line("sans", "Їжаки");
    assert!(longer.width() > regular.width());
    assert_eq!(longer.height(), regular.height());
    // Every size is of its own height.
    let face = built_in("sans");
    let of = |em| lay_out(&face, "Їжак", em, None).unwrap();
    assert!(of(56).height > 2 * of(28).height - 3);
    assert!(of(56).width > 2 * of(28).width - 3);
}

/// A letter is not cut where it goes beyond its own place.
#[test]
fn a_line_is_as_wide_as_its_ink() {
    let face = built_in("sans");
    for text in ["f", "j", "Їжак f", "ʼї", "WAWA", "ґ"] {
        for em in [9, 17, 28, 111] {
            let picture = lay_out(&face, text, em, None).unwrap().picture();
            let wide = area(picture.width() + 40, 1, Align::Center);
            let free = lay_out(&face, text, em, wide).unwrap().picture();
            assert_eq!(black(&free), black(&picture), "{text} {em}");
        }
    }
}

#[test]
fn the_same_text_is_the_same_dots() {
    assert_eq!(line("sans", LONG).packed(), line("sans", LONG).packed());
    // A letter's dots are the same wherever it is in a line.
    let one = line("sans", "н");
    let two = line("sans", "нн");
    let first = |x: u32, y: u32| two.dark(x, y);
    assert!(every(&one).all(|(x, y)| !one.dark(x, y) || first(x, y)));
    assert_eq!(black(&two), 2 * black(&one));
}

// ── the lines ────────────────────────────────────────────────────────────────

#[test]
fn a_text_is_wrapped_at_the_spaces_of_the_box() {
    let face = built_in("sans");
    let whole = lay_out(&face, LONG, 28, None).unwrap();
    let height = |n: usize| {
        let breaks = "\n".repeat(n - 1);
        let made = lay_out(&face, &breaks, 28, None);
        made.map(|made| made.height).unwrap()
    };
    for width in [200, 250, 300, 463, whole.width - 1, whole.width] {
        let made = lay_out(&face, LONG, 28, area(width, 50, Align::Left)).unwrap();
        assert_eq!(made.width, width);
        assert!(!made.cut);
        // Every line is a line of the text, and as many words are on it as go there.
        let mut lines = 1;
        let mut on_it = String::new();
        for word in LONG.split(' ') {
            let more = format!("{on_it} {word}");
            let more = more.trim_start();
            if lay_out(&face, more, 28, None).unwrap().width > width {
                lines += 1;
                on_it = word.to_string();
            } else {
                on_it = more.to_string();
            }
        }
        assert_eq!(made.height, height(lines), "{width}");
        assert_eq!(lines == 1, width == whole.width);
        // Not a letter of it is lost beyond the box.
        let ink = LONG.split(' ').map(|word| black(&line("sans", word)));
        assert_eq!(black(&made.picture()), ink.sum::<usize>(), "{width}");
    }
}

#[test]
fn a_word_wider_than_the_box_is_broken() {
    let face = built_in("sans");
    let word = "Н".repeat(12);
    let one = lay_out(&face, "Н", 28, None).unwrap();
    let width = one.width * 5 + 2;
    let made = lay_out(&face, &word, 28, area(width, 50, Align::Left)).unwrap();
    let three = lay_out(&face, "НННН\nНННН\nНННН", 28, None).unwrap();
    assert_eq!(made.height, three.height);
    assert_eq!(black(&made.picture()), black(&three.picture()));
    // And a letter that is wider than it cannot be put anywhere.
    let narrow = lay_out(&face, &word, 28, area(one.width - 1, 50, Align::Left));
    let e = narrow.err().unwrap();
    assert!(e.starts_with("width_mm: the letter 'Н' alone is"), "{e}");
}

#[test]
fn a_line_break_begins_a_line() {
    let face = built_in("sans");
    let of = |text: &str, area| {
        let made = lay_out(&face, text, 28, area).unwrap();
        (made.width, made.height, black(&made.picture()))
    };
    let one = of("Їжак", None);
    let two = of("Їжак\nЇжак", None);
    assert_eq!((two.0, two.2), (one.0, 2 * one.2));
    assert!(two.1 >= 2 * one.1);
    // An empty line is one too.
    assert!(of("Їжак\n\nЇжак", None).1 > two.1);
    // A break where the box ends is one, not two.
    let of_the_box = area(one.0, 50, Align::Left);
    for text in ["Їжак\nЇжак", "Їжак \nЇжак", "Їжак Їжак"] {
        assert_eq!(of(text, of_the_box), two, "{text:?}");
    }
}

#[test]
fn a_text_stands_where_align_says() {
    let face = built_in("sans");
    let columns = |align| {
        let made = lay_out(&face, "Н", 28, area(200, 1, align)).unwrap();
        let made = made.picture();
        let dark = |x: &u32| (0..made.height()).any(|y| made.dark(*x, y));
        let first = (0..200).find(dark).unwrap();
        (first, 199 - (0..200).rev().find(dark).unwrap())
    };
    let (left, right) = columns(Align::Center);
    assert!(left.abs_diff(right) <= 2 && left > 80, "{left} {right}");
    assert!(columns(Align::Left).0 < 5);
    assert!(columns(Align::Right).1 < 5);
}

// ── on a label ───────────────────────────────────────────────────────────────

fn drawn(more: &Value) -> Value {
    let mut item = json!({"kind": "text", "x_mm": 2, "y_mm": 3, "text": "Їжак",
                          "render": "service", "size_pt": 10});
    for (key, value) in more.as_object().unwrap() {
        item[key] = value.clone();
    }
    item
}

fn made(profile: &Value, item: &Value, fonts: &Fonts) -> Result<(String, Vec<u8>, usize), String> {
    let label = json!({"width_mm": 58, "height_mm": 40, "items": [item]});
    let label: Label = serde_json::from_value(label).unwrap();
    let profile: LabelProfile = serde_json::from_value(profile.clone()).unwrap();
    let made = ready(&label, &profile, fonts);
    let made = made.map_err(|r| format!("{}: {}", r.code, r.text))?;
    Ok((made.shown(), made.bytes(), made.texts_cut))
}

/// The corner, the bytes of a row and the rows of the only picture on a TSPL label.
fn on_the_label(profile: &Value, item: &Value) -> [u32; 4] {
    let (shown, ..) = made(profile, item, &Fonts::default()).unwrap();
    let (_, picture) = shown.split_once("BITMAP ").unwrap();
    assert!(!shown.contains("TEXT"), "{shown}");
    let numbers = picture.split(',').take(4).map(|n| n.parse().unwrap());
    numbers.collect::<Vec<u32>>().try_into().unwrap()
}

#[test]
fn it_goes_as_a_picture_in_both_languages() {
    let word = line("sans", "Їжак");
    let (across, rows, dots) = (word.width().div_ceil(8), word.height(), word.packed());
    let tspl = json!({"language": "tspl"});
    let (_, bytes, _) = made(&tspl, &drawn(&json!({})), &Fonts::default()).unwrap();
    let mut wanted = format!("BITMAP 16,24,{across},{rows},0,").into_bytes();
    // In TSPL a black dot is 0.
    wanted.extend(dots.iter().map(|byte| !byte));
    let has = |bytes: &[u8], part: &[u8]| bytes.windows(part.len()).any(|w| w == part);
    assert!(has(&bytes, &wanted));

    let zpl = json!({"language": "zpl"});
    let (_, bytes, _) = made(&zpl, &drawn(&json!({})), &Fonts::default()).unwrap();
    let hex: String = dots.iter().map(|byte| format!("{byte:02X}")).collect();
    let count = dots.len();
    let wanted = format!("^FO16,24^GFA,{count},{count},{across},{hex}^FS\n");
    assert!(has(&bytes, wanted.as_bytes()));
}

/// 10 points are 28 dots of 203 to the inch, 42 of 300.
#[test]
fn the_points_are_of_the_printers_dots() {
    let face = built_in("sans");
    for (dpi, em) in [(203, 28), (300, 42), (600, 83)] {
        let [_, _, across, rows] = on_the_label(
            &json!({"language": "tspl", "dpi": dpi}),
            &drawn(&json!({"size_pt": 10})),
        );
        let wanted = lay_out(&face, "Їжак", em, None).unwrap();
        assert_eq!((across, rows), (wanted.width.div_ceil(8), wanted.height));
    }
}

#[test]
fn a_turned_text_has_its_corner_where_it_says() {
    let tspl = json!({"language": "tspl"});
    let word = line("sans", "Їжак");
    let (width, height) = (word.width(), word.height());
    let mut pictures = Vec::new();
    for rotate in [0, 90, 180, 270] {
        let item = drawn(&json!({"rotate": rotate}));
        let (wide, high) = match rotate {
            0 | 180 => (width, height),
            _ => (height, width),
        };
        let wanted = [16, 24, wide.div_ceil(8), high];
        assert_eq!(on_the_label(&tspl, &item), wanted, "{rotate}");
        let (_, bytes, _) = made(&tspl, &item, &Fonts::default()).unwrap();
        pictures.push(bytes);
    }
    // No two of them are alike.
    let count = pictures.len();
    pictures.sort();
    pictures.dedup();
    assert_eq!(pictures.len(), count);
}

/// As many lines as there is place for, whichever way they go.
#[test]
fn without_lines_there_are_as_many_as_fit() {
    let tspl = json!({"language": "tspl"});
    let long = [LONG; 9].join(" ");
    for rotate in [0, 90, 180, 270] {
        let item = json!({"text": long, "width_mm": 30, "rotate": rotate});
        let (.., cut) = made(&tspl, &drawn(&item), &Fonts::default()).unwrap();
        assert_eq!(cut, 1, "{rotate}");
        let [x, y, across, rows] = on_the_label(&tspl, &drawn(&item));
        let (left, one) = match rotate {
            0 | 180 => (320 - y - rows, 33),
            _ => (464 - x - 8 * across, 33 + 7),
        };
        assert!(left < one, "{rotate}: {left}");
    }
}

#[test]
fn what_is_too_long_is_cut_or_refused() {
    let tspl = json!({"language": "tspl"});
    let of = |more: Value| made(&tspl, &drawn(&more), &Fonts::default());
    let boxed = |lines: u8, overflow: Value| {
        let mut item = json!({"text": LONG, "width_mm": 25, "lines": lines});
        if !overflow.is_null() {
            item["overflow"] = overflow;
        }
        of(item).map(|(shown, _, cut)| (shown, cut))
    };
    // It is of five lines.
    assert_eq!(boxed(5, json!(null)).unwrap().1, 0);
    assert_eq!(boxed(5, json!("refuse")).unwrap().1, 0);
    let cut = boxed(2, json!(null)).unwrap();
    assert_eq!(cut.1, 1);
    assert_eq!(boxed(2, json!("cut")).unwrap(), cut);
    let e = boxed(4, json!("refuse")).unwrap_err();
    let wanted = "item 0: text.text has more lines than 4 (\"overflow\": \"refuse\")";
    assert_eq!(e, format!("bad_request: {wanted}"));
    // A blank rest is no loss.
    let item = json!({"text": "Їжак \n \n", "width_mm": 25, "lines": 1, "overflow": "refuse"});
    assert_eq!(of(item).unwrap().2, 0);
}

#[test]
fn a_letter_the_font_lacks_is_replaced_or_refused() {
    let item = drawn(&json!({"text": "漢Їжак"}));
    let label = json!({"width_mm": 58, "height_mm": 40, "items": [item]});
    let label: Label = serde_json::from_value(label).unwrap();
    let of = |unencodable: &str| {
        let profile = json!({"language": "tspl", "unencodable": unencodable});
        let profile = serde_json::from_value(profile).unwrap();
        ready(&label, &profile, &Fonts::default())
    };
    let replaced = of("substitute").unwrap().substituted;
    assert_eq!((replaced.count, replaced.characters), (1, vec!['漢']));
    let e = of("refuse").unwrap_err();
    assert_eq!(e.code, "char_not_in_code_page");
    assert_eq!((e.item_index, e.character), (Some(0), Some('漢')));
    let why = e.text;
    assert!(why.ends_with("cannot be printed in font sans"), "{why}");

    // The page of the profile has nothing to do with it.
    let page = json!({"language": "tspl", "code_page": "cp866", "unencodable": "refuse"});
    let with = |profile: &Value, text: &str| {
        let item = drawn(&json!({"text": text}));
        made(profile, &item, &Fonts::default())
    };
    with(&page, "Їжак, ґава, зʼїзд").unwrap();
    // A control character is refused in any way, and a line break is not one.
    let tspl = json!({"language": "tspl"});
    let breaks = with(&tspl, "а\r\nб\nв").unwrap();
    assert_eq!(breaks, with(&tspl, "а\nб\nв").unwrap());
    for text in ["а\tб", "а\u{0}б", "а\rб"] {
        let e = with(&tspl, text).unwrap_err();
        assert!(e.contains("(a control character) cannot be printed"), "{e}");
    }
}

#[test]
fn what_is_wrong_is_refused_by_its_name() {
    #[rustfmt::skip]
    let wrong = [
        (json!({"scale_x": 2}), "text.scale_x is not for a text the service draws"),
        (json!({"scale_y": 2}), "text.scale_y is not for a text the service draws"),
        (json!({"height_mm": 3}), "text.height_mm is not for a text the service draws"),
        (json!({"size_pt": 3}), "text.size_pt 3 is outside 4..=200"),
        (json!({"size_pt": 201}), "text.size_pt 201 is outside 4..=200"),
        (json!({"lines": 2}), "text.lines, align and overflow are for a text with width_mm"),
        (json!({"align": "right"}), "text.lines, align and overflow are for a text"),
        (json!({"overflow": "cut"}), "text.lines, align and overflow are for a text"),
        (json!({"width_mm": 20, "lines": 51}), "text.lines 51 is outside 1..=50"),
        (json!({"width_mm": 1}), "text.width_mm"),
        (json!({"rotate": 45}), "text.rotate 45 is not one of"),
        (json!({"x_mm": 58}), "text.x_mm 58 is not on the label"),
        (json!({"font": "serif"}), "text.font \"serif\" is neither \"sans\", \"sans-bold\", \"mono\""),
        (json!({"font": "../fonts/A.ttf"}), "text.font \"../fonts/A.ttf\" is neither"),
        (json!({"font": "A.ttf"}), "text.font \"A.ttf\": the service's settings name no folder"),
        (json!({"text": LONG, "size_pt": 40}), "text: it ends at dot"),
        (json!({"size_pt": 200}), "text: it ends at dot"),
        (json!({"y_mm": 37}), "text: it ends at dot"),
        (json!({"rotate": 90, "y_mm": 37}), "text: it ends at dot"),
    ];
    for language in ["tspl", "zpl"] {
        for (more, why) in &wrong {
            let item = drawn(more);
            let made = made(&json!({"language": language}), &item, &Fonts::default());
            let e = made.unwrap_err();
            assert!(e.starts_with("bad_request: "), "{e}");
            assert!(e.contains(why), "{e}, not {why}");
        }
        let mut item = drawn(&json!({}));
        item.as_object_mut().unwrap().remove("size_pt");
        let e = made(&json!({"language": language}), &item, &Fonts::default()).unwrap_err();
        let wanted = "text.size_pt must be given for a text the service draws";
        assert!(e.contains(wanted), "{e}");
    }
}

// ── the fonts of a folder ────────────────────────────────────────────────────

fn copy(from: &str, dir: &Path, name: &str) {
    std::fs::copy(format!("{OF_THE_SERVICE}/{from}"), dir.join(name)).unwrap();
}

#[test]
fn a_font_of_the_folder_is_used() {
    let dir = tempfile::tempdir().unwrap();
    copy("DejaVuSans-Bold.ttf", dir.path(), "Shop_1.ttf");
    let fonts = Fonts::of(Some(dir.path().to_path_buf()));
    let tspl = json!({"language": "tspl"});
    let of = |font: &str| made(&tspl, &drawn(&json!({"font": font})), &fonts);
    let own = of("Shop_1.ttf").unwrap();
    assert_eq!(own, of("sans-bold").unwrap());
    assert_ne!(own, of("sans").unwrap());
    // Once read, it is kept.
    std::fs::remove_file(dir.path().join("Shop_1.ttf")).unwrap();
    assert_eq!(of("Shop_1.ttf").unwrap(), own);
    let e = of("shop_1.ttf").unwrap_err();
    let wanted = "font \"shop_1.ttf\": it is not in the folder";
    assert!(e.contains(wanted), "{e}");
}

#[test]
fn a_file_that_is_no_font_is_refused_by_its_name() {
    let dir = tempfile::tempdir().unwrap();
    let put = |name: &str, file: &[u8]| std::fs::write(dir.path().join(name), file).unwrap();
    put("text.ttf", b"a text");
    put("other.ttf", b"OTTO");
    put("empty.ttf", b"");
    put("cut.ttf", b"\0\x01\0\0\0\x01");
    let mut large = vec![0; 4_194_305];
    large[1] = 1;
    put("large.ttf", &large);
    put("notes.txt", b"no font");
    put("a b.ttf", b"\0\x01\0\0");
    std::fs::create_dir(dir.path().join("inside.ttf")).unwrap();
    let fonts = Fonts::of(Some(dir.path().to_path_buf()));
    for (name, why) in [
        ("text.ttf", "its file is not a TrueType font"),
        ("other.ttf", "its file is a font with outlines of the other"),
        ("empty.ttf", "its file is not a TrueType font"),
        ("cut.ttf", "its file cannot be read as a font"),
        ("large.ttf", "its file has more than 4194304 bytes"),
        ("inside.ttf", "its file cannot be read: "),
        ("none.ttf", "it is not in the folder of fonts (fonts_dir)"),
    ] {
        let e = fonts.face(name).err().unwrap();
        assert!(e.starts_with(&format!("font {name:?}: {why}")), "{e}");
    }
    // The list is of the names a request may have.
    let names = "cut.ttf empty.ttf inside.ttf large.ttf other.ttf text.ttf";
    let own = "sans sans-bold mono mono-bold";
    assert_eq!(fonts.names().join(" "), format!("{own} {names}"));

    let gone = Fonts::of(Some(dir.path().join("gone")));
    assert_eq!(gone.names(), ["sans", "sans-bold", "mono", "mono-bold"]);
    let e = gone.face("A.ttf").err().unwrap();
    assert!(e.contains("the folder of fonts cannot be read"), "{e}");
}

// ── through the service ──────────────────────────────────────────────────────

#[tokio::test]
async fn the_answer_says_how_many_texts_were_cut() {
    let dir = tempfile::tempdir().unwrap();
    copy("DejaVuSans.ttf", dir.path(), "Shop.ttf");
    let folder = dir.path().display();
    let service = Service::start(&format!("fonts_dir = '{folder}'")).await;
    let (_, list) = service.get("/v2/printers").await;
    let names = json!(["sans", "sans-bold", "mono", "mono-bold", "Shop.ttf"]);
    assert_eq!(list["fonts"], names);

    let printer = StubPrinter::recording().await;
    let item = json!({"font": "Shop.ttf", "field": "name", "width_mm": 25, "lines": 1});
    let mut item = drawn(&item);
    item.as_object_mut().unwrap().remove("text");
    let record = |name: &str| json!({"values": {"name": name}});
    let mut body = json!({
        "schema_version": 2,
        "printer": {"connection": {"kind": "tcp", "address": printer.address()},
                    "label_profile": {"language": "tspl"}},
        "mode": "wait",
        "label": {"width_mm": 58, "height_mm": 40, "items": [item],
                  "records": [record("Їжак"), record(LONG), record(LONG)]},
    });
    let of = |body: &Value| body.to_string();
    let (code, shown) = service.post_raw("/v2/label/preview", &of(&body)).await;
    assert_eq!((code, &shown["texts_cut"]), (200, &json!(2)), "{shown}");
    let (code, answer) = service.post_raw("/v2/label", &of(&body)).await;
    assert_eq!((code, &answer["texts_cut"]), (200, &json!(2)), "{answer}");
    let label = &printer.wait_jobs(1, SOON).await[0];
    // Each record has a picture of its own.
    let count = label.windows(7).filter(|w| w == b"BITMAP ").count();
    assert_eq!(count, 3);

    // With nothing cut there is nothing said.
    body["label"]["records"] = json!([record("Їжак")]);
    let (code, answer) = service.post_raw("/v2/label", &of(&body)).await;
    assert_eq!((code, answer.get("texts_cut")), (200, None), "{answer}");
}

/// The dots of one word. If this is red and nothing above is, the letters of every label have changed a
/// little: by a new version of the rasterizer, of the font or by a rule of ours. That is a decision to be
/// made (a repeated job is told by its content, and labels are compared with those printed before), not a
/// number to be replaced.
#[test]
fn the_dots_of_a_word_are_a_decision() {
    let word = line("sans", "Їжак");
    // FNV-1a.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in word.packed() {
        hash = (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
    }
    let wanted = (68, 33, 7_541_106_855_229_277_263);
    assert_eq!((word.width(), word.height(), hash), wanted);
}
