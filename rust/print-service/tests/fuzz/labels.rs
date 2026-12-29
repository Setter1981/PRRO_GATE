//! Lane L: labels. A right label is printed, and what the printer gets, read back by a reader of our
//! own of the two languages, has one command for each item and no other: a text or the data of a code
//! cannot become a command. A damaged one is refused by name or printed, and never more than that.

use base64::prelude::{Engine, BASE64_STANDARD};
use print_contract::v2::label::{LabelItem, LabelLanguage};
use print_service::drawn::{lay_out, sans};
use print_service::label::points;
use print_service::printers::Registry;
use print_service::test_label::Shown;
use print_service::{api, test_label, Settings};
use proptest::collection::vec;
use proptest::option::of;
use proptest::prelude::*;
use proptest::sample::select;
use serde_json::{json, Value};

use crate::common::{check, check_met, ok, post_json, seeds, virtually, word, Tally, Verdict};
use crate::fake::World;
use crate::images::image;

/// What a language could take for its own, and letters of one, two and three bytes.
const SIGNS: &[char] = &[
    '"', '\\', ']', '^', '~', '_', '>', '!', '&', ',', 'A', 'z', '0', '5', ' ', 'ї', 'Ґ', '€',
];

fn text() -> impl Strategy<Value = String> {
    vec(select(SIGNS), 1..24).prop_map(String::from_iter)
}

fn ascii(most: usize) -> impl Strategy<Value = String> {
    let data = vec(prop::char::range(' ', '~'), 1..most);
    data.prop_map(|data| String::from_iter(data).replace('[', "("))
}

/// Digits, as many as one of `counts`.
fn digits(counts: &'static [usize]) -> impl Strategy<Value = String> {
    let digit = || prop::char::range('0', '9');
    select(counts).prop_flat_map(move |n| vec(digit(), n).prop_map(String::from_iter))
}

fn tenths(range: std::ops::RangeInclusive<u32>) -> impl Strategy<Value = f64> {
    range.prop_map(|n| f64::from(n) / 10.0)
}

fn bar_code() -> impl Strategy<Value = Value> {
    let gs1 = vec((digits(&[2, 3, 4]), "[A-Za-z0-9\"^~>_]{1,6}"), 1..4);
    let gs1 = gs1.prop_map(|values| {
        let values: Vec<String> = values.iter().map(|(ai, v)| format!("{ai}{v}")).collect();
        values.join("\u{1D}")
    });
    let own = "[A-Z0-9 .$/+%-]{1,20}";
    let data = prop_oneof![
        (Just("code128"), ascii(48).boxed()),
        (Just("code39"), own.boxed()),
        (Just("code93"), own.boxed()),
        (Just("ean13"), digits(&[12]).boxed()),
        (Just("ean8"), digits(&[7]).boxed()),
        (Just("upca"), digits(&[11]).boxed()),
        (Just("itf"), digits(&[2, 8, 48]).boxed()),
        (Just("itf14"), digits(&[13]).boxed()),
        (Just("gs1_128"), gs1.boxed()),
    ];
    (data, 1..=8u8, select(&["below", "none"][..])).prop_map(|((symbology, data), module, text)| {
        json!({"kind": "barcode", "symbology": symbology, "data": data, "module": module,
               "text": text})
    })
}

/// An item that is right in both languages, at a place of a label of 40 mm or more.
fn item() -> impl Strategy<Value = Value> {
    let block = of((tenths(10..=200), 1..=50u16));
    // Of a font that was loaded, or in one of the printer's own at so many times.
    let size = prop_oneof![
        ("[A-Z0-9_]{1,8}\\.TTF", 4..=200u8)
            .prop_map(|(font, pt)| json!({"font": font, "size_pt": pt})),
        (1..=10u8, 1..=10u8).prop_map(|(x, y)| json!({"scale_x": x, "scale_y": y})),
    ];
    let lettering = (text(), size, block);
    let lettering = lettering.prop_map(|(text, size, block)| {
        let mut item = size;
        item["kind"] = json!("text");
        item["text"] = json!(text);
        if let Some((width, lines)) = block {
            item["width_mm"] = json!(width);
            item["lines"] = json!(lines);
            item["align"] = json!("center");
        }
        item
    });
    // Drawn by the service: in a box that is on the label wherever the item is, whatever its text.
    let more = (of(1..=3u16), select(&["left", "center", "right"][..]));
    let drawn = (text(), text(), select(&["sans", "sans-bold"][..]), 4..=14u8);
    let drawn = (drawn, tenths(100..=200), more);
    let drawn = drawn.prop_map(|((text, second, font, pt), width, (lines, align))| {
        let mut item = json!({"kind": "text", "render": "service", "font": font, "size_pt": pt,
                              "width_mm": width, "align": align});
        item["text"] = json!(format!("{text}\n{second}"));
        if let Some(lines) = lines {
            item["lines"] = json!(lines);
        }
        item
    });
    let marked = ("\u{1D}?", ascii(60), "(\u{1D}[a-z~_]{1,5})?");
    let sizes = || (tenths(1..=200), tenths(1..=200));
    let what = prop_oneof![
        3 => lettering.boxed(),
        1 => drawn.boxed(),
        3 => bar_code().boxed(),
        1 => (text(), 1..=10u8).prop_map(|(data, cell)| {
            json!({"kind": "qr", "data": data, "cell": cell})
        }).boxed(),
        1 => marked.prop_map(|(start, data, more)| {
            json!({"kind": "datamatrix", "data": format!("{start}{data}{more}")})
        }).boxed(),
        1 => ascii(60).prop_map(|data| json!({"kind": "pdf417", "data": data})).boxed(),
        1 => image().prop_map(|data| {
            // Dots enough for a picture 40 dots wide and 60 high; a wide one is made smaller.
            json!({"kind": "image", "data": data, "width_mm": 5})
        }).boxed(),
        1 => sizes().prop_map(|(w, h)| {
            json!({"kind": "line", "width_mm": w, "height_mm": h})
        }).boxed(),
        1 => (sizes(), tenths(1..=300)).prop_map(|((w, h), thickness)| {
            json!({"kind": "box", "width_mm": w, "height_mm": h, "thickness_mm": thickness})
        }).boxed(),
    ];
    let turn = select(&[0, 90, 180, 270][..]);
    (what, tenths(0..=190), tenths(0..=190), turn).prop_map(|(mut item, x, y, turn)| {
        item["x_mm"] = json!(x);
        item["y_mm"] = json!(y);
        if !["qr", "line", "box"].contains(&word(&item, "kind")) {
            item["rotate"] = json!(turn);
        }
        item
    })
}

/// Whether it is a text that the service draws.
fn is_drawn(item: &Value) -> bool {
    item.get("render").is_some()
}

fn request() -> impl Strategy<Value = Value> {
    let side = || tenths(400..=3000);
    let media = select(&["gap", "black_mark", "continuous"][..]);
    let whole = (
        of(tenths(0..=100)),
        of(0..=1u8),
        of(select(&["tear", "peel", "cut"][..])),
        of(select(&["direct_thermal", "thermal_transfer"][..])),
    );
    let label = (side(), side(), media, 1..=999u16, whole, vec(item(), 1..6));
    let profile = (
        select(&["tspl", "zpl"][..]),
        select(&[203, 300, 600][..]),
        of(0..=14u8),
        any::<bool>(),
    );
    (label, profile).prop_map(|(label, (language, dpi, n, utf8))| {
        let (width, height, media, copies, (offset, direction, after, mode), mut items) = label;
        // In ZPL a font is named with its memory.
        let printed = items.iter_mut().filter(|item| !is_drawn(item));
        for font in printed.filter_map(|item| item.get_mut("font")) {
            if language == "zpl" {
                *font = json!(format!("E:{}", font.as_str().unwrap()));
            }
        }
        let mut label = json!({"width_mm": width, "height_mm": height, "media": media,
                               "copies": copies, "items": items});
        for (key, value) in [
            ("offset_x_mm", json!(offset)),
            ("offset_y_mm", json!(offset.map(|mm| -mm))),
            ("direction", json!(direction)),
            ("after_print", json!(after)),
            ("print_mode", json!(mode)),
        ] {
            if !value.is_null() {
                label[key] = value;
            }
        }
        let mut profile = json!({"language": language, "dpi": dpi});
        if let Some(n) = n {
            profile["density"] = json!(n);
            profile["speed"] = json!(n.max(1));
        }
        if utf8 {
            profile["code_page"] = json!("utf8");
        }
        json!({"schema_version": 2, "mode": "wait", "job_id": "a", "label": label,
               "printer": {"connection": {"kind": "tcp", "address": "192.0.2.10:9100"},
                           "label_profile": profile}})
    })
}

/// What a record of a batch has: its copies, and what its texts are.
type Row = (Option<u16>, String);

fn rows() -> impl Strategy<Value = Vec<Row>> {
    vec((of(1..=999u16), text()), 1..5)
}

/// Where an item has its content.
fn content(item: &Value) -> Option<&'static str> {
    match word(item, "kind") {
        "text" => Some("text"),
        "line" | "box" => None,
        _ => Some("data"),
    }
}

/// The label of `body`, once for each of `rows`: every second item that has something in it, the last
/// of them for certain, takes it from the record. Then the same labels one by one.
fn batch_of(body: &Value, rows: &[Row]) -> (Value, Vec<Value>) {
    let mut batch = body.clone();
    let label = batch["label"].as_object_mut().unwrap();
    label.remove("copies");
    let items = label["items"].as_array_mut().unwrap();
    items.push(json!({"kind": "text", "x_mm": 0, "y_mm": 0, "text": "a"}));
    let last = items.len() - 1;
    let mut own = serde_json::Map::new();
    for (n, item) in items.iter_mut().enumerate() {
        let Some(key) = content(item).filter(|_| (last - n).is_multiple_of(2)) else {
            continue;
        };
        let name = format!("item {n}");
        let content = item.as_object_mut().unwrap().remove(key).unwrap();
        own.insert(name.clone(), content);
        item["field"] = json!(name);
    }
    let mut records = Vec::new();
    let mut singles = Vec::new();
    for (copies, text) in rows {
        let mut single = batch.clone();
        let mut values = own.clone();
        let items = single["label"]["items"].as_array_mut().unwrap();
        for (n, item) in items.iter_mut().enumerate() {
            let Some(field) = item.as_object_mut().unwrap().remove("field") else {
                continue;
            };
            let field = field.as_str().unwrap();
            if item["kind"] == "text" {
                values[field] = json!(format!("{text}{n}"));
            }
            let own = content(item).unwrap();
            item[own] = values[field].clone();
        }
        let mut record = json!({"values": values});
        if let Some(copies) = copies {
            single["label"]["copies"] = json!(copies);
            record["copies"] = json!(copies);
        }
        records.push(record);
        singles.push(single);
    }
    batch["label"]["records"] = json!(records);
    (batch, singles)
}

// ── the reader ───────────────────────────────────────────────────────────────

/// A command: its name, and what it was given; of a field, the data as it is meant.
type Command = (String, String);

/// The commands of a TSPL label: a line each, but for what is in quotes and the dots of a picture.
fn read_tspl(bytes: &[u8]) -> Result<Vec<Command>, String> {
    let mut commands = Vec::new();
    let mut rest = bytes;
    while !rest.is_empty() {
        let (mut line, mut quoted) = (Vec::new(), false);
        loop {
            if quoted && rest.starts_with(b"\\[\"]") {
                line.push(b'"');
                rest = &rest[4..];
                continue;
            }
            if !quoted && rest.starts_with(b"\r\n") {
                rest = &rest[2..];
                break;
            }
            let (first, others) = rest.split_first().ok_or("a line without an end")?;
            quoted ^= *first == b'"';
            line.push(*first);
            rest = others;
            let commas = line.iter().filter(|b| **b == b',').count();
            if line.starts_with(b"BITMAP ") && commas == 5 {
                let said = String::from_utf8_lossy(&line[7..]).into_owned();
                let numbers: Vec<usize> = said.split(',').flat_map(str::parse).collect();
                let dots = numbers[2] * numbers[3];
                rest = rest.get(dots..).ok_or("a picture shorter than it says")?;
            }
        }
        let line = String::from_utf8_lossy(&line).into_owned();
        let (name, given) = line.split_once(' ').unwrap_or((&line, ""));
        commands.push((name.to_string(), given.to_string()));
    }
    Ok(commands)
}

/// The commands of a ZPL label: from a `^` or a `~` to the next one.
fn read_zpl(bytes: &[u8]) -> Result<Vec<Command>, String> {
    let all = std::str::from_utf8(bytes).map_err(|e| e.to_string())?;
    let mut commands: Vec<Command> = Vec::new();
    let starts: Vec<usize> = all.match_indices(['^', '~']).map(|(at, _)| at).collect();
    ok(starts.first() == Some(&0), || {
        "it begins with no command".into()
    })?;
    let ends = starts.iter().skip(1).copied().chain([all.len()]);
    for (from, to) in starts.iter().copied().zip(ends) {
        let name = all.get(from..from + 3).ok_or("a command of no name")?;
        // The name of a font is a part of its command's.
        let name = if name.starts_with("^A") { "^A" } else { name };
        let mut given = all[from + name.len()..to].to_string();
        if name == "^FD" && commands.last().is_some_and(|(name, _)| name == "^FH") {
            let mut parts = given.split('_');
            let mut data = parts.next().unwrap_or_default().to_string();
            for part in parts {
                let code = part
                    .get(..2)
                    .and_then(|hex| u8::from_str_radix(hex, 16).ok());
                data.push(code.ok_or("a number that is none")?.into());
                data += &part[2..];
            }
            given = data;
        }
        commands.push((name.to_string(), given));
    }
    Ok(commands)
}

const TSPL: &[&str] = &[
    "TEXT", "BLOCK", "BARCODE", "QRCODE", "DMATRIX", "PDF417", "BITMAP", "BAR", "BOX",
];

const TSPL_SETTINGS: &[&str] = &[
    "SIZE",
    "GAP",
    "BLINE",
    "SET",
    "DIRECTION",
    "REFERENCE",
    "SHIFT",
    "CLS",
    "CODEPAGE",
    "DENSITY",
    "SPEED",
    "PRINT",
];

const ZPL: &[&str] = &[
    "^XA", "^CI", "^PW", "^LL", "^MN", "^MT", "^MM", "^PO", "^LH", "^LS", "^LT", "~SD", "^PR",
    "^FO", "^A", "^FB", "^FH", "^FD", "^FS", "^BY", "^BC", "^B3", "^BA", "^BE", "^B8", "^BU",
    "^B2", "^BQ", "^BX", "^B7", "^GF", "^GB", "^PQ", "^XZ",
];

/// Each picture of a label: its corner in dots, the bytes of a row and the rows.
fn pictures(commands: &[Command]) -> Vec<[usize; 4]> {
    let numbers = |given: &str| -> Vec<usize> { given.split(',').flat_map(str::parse).collect() };
    let mut found = Vec::new();
    for (at, (name, given)) in commands.iter().enumerate() {
        let n = numbers(given);
        match name.as_str() {
            "BITMAP" => found.push([n[0], n[1], n[2], n[3]]),
            "^GF" => {
                let place = numbers(&commands[at - 1].1);
                found.push([place[0], place[1], n[2], n[1] / n[2]]);
            }
            _ => {}
        }
    }
    found
}

/// The label on paper: its items, each once and in their order, and its texts as they were sent.
fn paper(body: &Value, bytes: &[u8]) -> Verdict {
    let (label, profile) = (&body["label"], &body["printer"]["label_profile"]);
    let items = label["items"].as_array().unwrap();
    let copies = label["copies"].to_string();
    let texts = items.iter().filter(|item| item["kind"] == "text");
    let texts = texts.filter(|item| !is_drawn(item));
    let texts: Vec<&str> = texts.map(|item| word(item, "text")).collect();
    let is_tspl = profile["language"] == "tspl";
    let commands = if is_tspl {
        read_tspl(bytes)?
    } else {
        read_zpl(bytes)?
    };
    let named = |names: &[&str]| -> Vec<&Command> {
        let of = commands.iter().filter(|(name, _)| names.contains(&&**name));
        of.collect()
    };
    let known = if is_tspl {
        named(TSPL).len() + named(TSPL_SETTINGS).len()
    } else {
        named(ZPL).len()
    };
    ok(known == commands.len(), || {
        format!("not ours: {commands:?}")
    })?;
    let (first, last) = (&commands[0], &commands[commands.len() - 1]);
    let printed: Vec<String> = if is_tspl {
        ok(first.0 == "SIZE" && named(&["PRINT"]).len() == 1, || {
            format!("{commands:?}")
        })?;
        ok(*last == ("PRINT".into(), format!("1,{copies}")), || {
            format!("{last:?}")
        })?;
        ok(named(TSPL).len() == items.len(), || format!("{commands:?}"))?;
        // From the third quote, after the font's two; the text's own are read already.
        let texts = named(&["TEXT", "BLOCK"]).into_iter().map(|(_, given)| {
            let from = given.match_indices('"').nth(2).unwrap().0;
            given[from + 1..given.len() - 1].to_string()
        });
        texts.collect()
    } else {
        let ends = first.0 == "^XA" && *last == ("^XZ".into(), String::new());
        ok(ends && named(&["^XA", "^XZ"]).len() == 2, || {
            format!("{commands:?}")
        })?;
        let quantity = named(&["^PQ"]);
        let once = quantity.len() == 1 && quantity[0].1.trim_end() == copies;
        ok(once, || format!("{quantity:?}"))?;
        for one in ["^FO", "^FS"] {
            let n = named(&[one]).len();
            ok(n == items.len(), || format!("{n} of {one}: {commands:?}"))?;
        }
        let places = commands.iter().enumerate();
        let texts = places.filter(|(_, (name, _))| name == "^A");
        let texts = texts.map(|(at, _)| {
            let wrapped = commands[at + 1].0 == "^FB";
            let field = commands[at..].iter().find(|(name, _)| name == "^FD");
            let field = &field.unwrap().1;
            if wrapped {
                field.replace("\\\\", "\\")
            } else {
                field.clone()
            }
        });
        texts.collect()
    };
    let dpi = profile["dpi"].as_f64().unwrap();
    let side = |key: &str| (label[key].as_f64().unwrap() * dpi / 25.4).round() as usize;
    let (width, height) = (side("width_mm"), side("height_mm"));
    let pictures = pictures(&commands);
    let wanted = items.iter().filter(|i| is_drawn(i) || i["kind"] == "image");
    let wanted = wanted.count();
    ok(pictures.len() == wanted, || {
        format!("{} pictures of {wanted}", pictures.len())
    })?;
    for [x, y, across, rows] in pictures {
        // The last byte of a row may have up to seven dots more, and a millimetre is rounded.
        let inside = x + 8 * across <= width + 1 + 7 && y + rows <= height + 1;
        ok(inside && across > 0 && rows > 0, || {
            format!("{across} bytes by {rows} at {x},{y} on {width}x{height}")
        })?;
    }
    // On a page of a byte a letter some are replaced, and none is UTF-8.
    let other_letters = is_tspl && profile["code_page"] != "utf8";
    ok(other_letters || printed == texts, || {
        format!("the texts {texts:?} came to be {printed:?}")
    })
}

/// The answer, and what the printer got.
fn sent(body: &Value) -> (u16, Value, Vec<Vec<u8>>) {
    sent_to("/v2/label", body)
}

fn sent_to(route: &str, body: &Value) -> (u16, Value, Vec<Vec<u8>>) {
    virtually(async {
        let world = World::new();
        let settings = Settings::from_toml("").unwrap();
        let app = api::router(Registry::start_on(&settings, world.systems()));
        let (code, answer) = post_json(&app, route, body).await;
        let jobs = world.attempts().into_iter().map(|job| job.bytes);
        (code, answer, jobs.collect())
    })
}

#[test]
fn a_text_of_a_label_is_no_command() {
    let signs = Tally::of("a label with a quote or a caret in a text", 8);
    let marked = Tally::of("a label with a GS1 code", 32);
    let loaded = Tally::of("a label with a text of a loaded font", 8);
    let drawn = Tally::of("a label with a text the service draws", 8);
    let met = [&signs, &marked, &loaded, &drawn];
    check_met(seeds!("labels"), request(), &met, |body| {
        let items = body["label"]["items"].as_array().unwrap();
        let sized = |i: &Value| i.get("size_pt").is_some();
        loaded.when(items.iter().any(|i| sized(i) && !is_drawn(i)));
        drawn.when(items.iter().any(is_drawn));
        let has = |signs: &[char]| {
            let in_one = |field, i| word(i, field).contains(signs);
            items.iter().any(|i| in_one("text", i) || in_one("data", i))
        };
        signs.when(has(&['"', '^']));
        marked.when(has(&['\u{1D}']));
        let (code, answer, jobs) = sent(body);
        ok(code == 200 && answer["outcome"] == "printed", || {
            format!("{code}: {answer}")
        })?;
        ok(jobs.len() == 1, || format!("{} jobs", jobs.len()))?;
        paper(body, &jobs[0])
    });
}

/// What a TSPL label says once in a batch, and what of it is each label's.
fn once_and_each(bytes: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let clear = b"CLS\r\n";
    let at = bytes.windows(clear.len()).position(|w| w == clear).unwrap();
    let (mut once, mut each) = (bytes[..at].to_vec(), &bytes[at + clear.len()..]);
    for setting in ["CODEPAGE ", "DENSITY ", "SPEED "] {
        if each.starts_with(setting.as_bytes()) {
            let end = each.windows(2).position(|w| w == b"\r\n").unwrap() + 2;
            once.extend(&each[..end]);
            each = &each[end..];
        }
    }
    (once, [clear, each].concat())
}

/// A batch is one job, and in it is each label as it is by itself: nothing left out, nothing twice.
#[test]
fn a_batch_is_its_labels_one_after_another() {
    let several = Tally::of("a batch of several records", 4);
    let case = (request(), rows());
    check_met(seeds!("batches"), case, &[&several], |(body, rows)| {
        several.when(rows.len() > 1);
        let (batch, singles) = batch_of(body, rows);
        let (code, answer, jobs) = sent(&batch);
        ok(code == 200 && answer["outcome"] == "printed", || {
            format!("{code}: {answer}")
        })?;
        ok(jobs.len() == 1, || format!("{} jobs", jobs.len()))?;
        let is_tspl = body["printer"]["label_profile"]["language"] == "tspl";
        let mut want = Vec::new();
        for (n, single) in singles.iter().enumerate() {
            let (code, answer, mut jobs) = sent(single);
            ok(code == 200, || format!("label {n}: {code}: {answer}"))?;
            let job = jobs.remove(0);
            if is_tspl {
                let (once, each) = once_and_each(&job);
                want.extend(if n == 0 { once } else { Vec::new() });
                want.extend(each);
            } else {
                want.extend(job);
                want.push(b'\n');
            }
        }
        ok(jobs[0] == want, || {
            let (got, want) = (&jobs[0], &want);
            let (got, want) = (String::from_utf8_lossy(got), String::from_utf8_lossy(want));
            format!("{got}\nand not\n{want}")
        })
    });
}

/// Of an item of a test label: its corner and its size, in dots. How wide a letter is TSPL's manual says;
/// of the other fonts, a half of its height.
fn extent(item: &LabelItem, dpi: u16) -> [f64; 4] {
    let dots = |mm: f64| (mm * f64::from(dpi) / 25.4).round();
    let at = |x: f64, y: f64, width: f64, height: f64| [dots(x), dots(y), width, height];
    match item {
        LabelItem::Text {
            x_mm,
            y_mm,
            text,
            render: Some(_),
            size_pt,
            ..
        } => {
            let em = points(size_pt.unwrap(), dpi);
            let line = lay_out(&sans(), text.as_deref().unwrap(), em, None).unwrap();
            at(*x_mm, *y_mm, line.width.into(), line.height.into())
        }
        LabelItem::Text {
            x_mm,
            y_mm,
            text,
            font,
            scale_x,
            height_mm,
            size_pt,
            ..
        } => {
            let letters = text.as_deref().unwrap().chars().count() as f64;
            let (across, down) = match (font.as_deref(), size_pt, height_mm) {
                (_, Some(pt), _) => {
                    let high = f64::from(*pt) * f64::from(dpi) / 72.0;
                    (high / 2.0, high)
                }
                (_, _, Some(mm)) => (dots(*mm) / 2.0, dots(*mm)),
                (font, ..) => {
                    let times = f64::from(scale_x.unwrap());
                    let two = font == Some("2");
                    let (across, down) = if two { (12.0, 20.0) } else { (8.0, 12.0) };
                    (across * times, down * times)
                }
            };
            at(*x_mm, *y_mm, letters * across, down)
        }
        LabelItem::Barcode {
            x_mm,
            y_mm,
            height_mm,
            module,
            ..
        } => {
            let width = 123.0 * f64::from(module.unwrap());
            at(*x_mm, *y_mm, width, dots(height_mm.unwrap()))
        }
        LabelItem::Datamatrix {
            x_mm, y_mm, module, ..
        } => {
            let side = 12.0 * f64::from(module.unwrap());
            at(*x_mm, *y_mm, side, side)
        }
        LabelItem::Qr {
            x_mm, y_mm, cell, ..
        } => {
            let side = 21.0 * f64::from(cell.unwrap());
            at(*x_mm, *y_mm, side, side)
        }
        LabelItem::Box {
            x_mm,
            y_mm,
            width_mm,
            height_mm,
            ..
        } => at(*x_mm, *y_mm, dots(*width_mm), dots(*height_mm)),
        other => panic!("{other:?}"),
    }
}

/// A test label of any size: the frame a millimetre inside the edges, everything else inside the frame and
/// nothing upon another thing; and the printer gets just that.
#[test]
fn a_test_label_keeps_inside_its_frame() {
    let sides = (tenths(100..=1200), tenths(100..=1200));
    let sides = prop_oneof![3 => sides, 1 => (tenths(100..=3000), tenths(100..=3000))];
    let fonts = vec("[A-Z0-9_]{1,8}\\.TTF", 0..=4usize);
    let (dpis, pages) = (&[203, 300, 600][..], &["cp1251", "cp866", "utf8"][..]);
    let case = (sides, select(dpis), select(pages), any::<bool>(), fonts);
    let whole = Tally::of("a test label with everything on it", 8);
    let part = Tally::of("a test label with a part of it", 8);
    let none = Tally::of("a label too small for a test", 64);
    let met = [&whole, &part, &none];
    check_met(seeds!("test_labels"), case, &met, |case| {
        let ((width, height), dpi, page, is_tspl, fonts) = case;
        let (language, name, drive) = match is_tspl {
            true => (LabelLanguage::Tspl, "tspl", ""),
            false => (LabelLanguage::Zpl, "zpl", "E:"),
        };
        let page = if *is_tspl { *page } else { "utf8" };
        let fonts: Vec<String> = fonts.iter().map(|f| format!("{drive}{f}")).collect();
        let shown = test_label::items((*width, *height), *dpi, language, &fonts);
        let body = json!({"schema_version": 2, "mode": "wait", "job_id": "a", "fonts": fonts,
            "label": {"width_mm": width, "height_mm": height},
            "printer": {"connection": {"kind": "tcp", "address": "192.0.2.10:9100"},
                "label_profile": {"language": name, "dpi": dpi, "code_page": page}}});
        let (code, answer, jobs) = sent_to("/v2/label/test", &body);
        let everything = 4 + if *is_tspl { 3 } else { 0 } + fonts.len() + 3;
        let items = shown.as_ref().map_or(0, Vec::len);
        none.when(shown.is_none());
        whole.when(items == everything);
        part.when((1..everything).contains(&items));
        match shown {
            // The longest first line there is, in the smallest letters, has place on 43 mm.
            None => ok(code == 400 && *width < 43.0 && jobs.is_empty(), || {
                format!("{code}: {answer}")
            }),
            Some(shown) => {
                ok(code == 200 && jobs.len() == 1, || {
                    format!("{code}: {answer}")
                })?;
                in_the_frame((*width, *height), *dpi, &shown)?;
                sent_each_once(*is_tspl, page, shown.len(), &jobs[0])
            }
        }
    });
}

fn in_the_frame((width, height): (f64, f64), dpi: u16, shown: &[Shown]) -> Verdict {
    let mm = f64::from(dpi) / 25.4;
    let at: Vec<[f64; 4]> = shown.iter().map(|(_, item)| extent(item, dpi)).collect();
    let [x, y, w, h] = at[0];
    let edges = [x, y, width * mm - x - w, height * mm - y - h];
    ok(edges.iter().all(|edge| (edge - mm).abs() <= 1.5), || {
        format!("the frame is at {edges:?} from the edges")
    })?;
    for (n, one) in at.iter().enumerate().skip(1) {
        let [left, top, wide, high] = *one;
        let inside = left > x && top > y && left + wide < x + w && top + high < y + h;
        ok(inside, || format!("{:?} is not in the frame", shown[n]))?;
        ok(at[1..n].iter().all(|other| are_apart(one, other)), || {
            format!("{:?} is upon another", shown[n])
        })?;
    }
    Ok(())
}

fn are_apart([x, y, w, h]: &[f64; 4], [x2, y2, w2, h2]: &[f64; 4]) -> bool {
    x + w <= *x2 || x2 + w2 <= *x || y + h <= *y2 || y2 + h2 <= *y
}

/// The bytes have a command for each of so many items, and TSPL is left with the page it began with.
fn sent_each_once(is_tspl: bool, page: &str, items: usize, bytes: &[u8]) -> Verdict {
    let commands = if is_tspl {
        read_tspl(bytes)?
    } else {
        read_zpl(bytes)?
    };
    let count = |names: &[&str]| {
        let of = commands.iter().filter(|(name, _)| names.contains(&&**name));
        of.count()
    };
    let (known, each) = match is_tspl {
        true => (count(TSPL) + count(TSPL_SETTINGS), count(TSPL)),
        false => (count(ZPL), count(&["^FO"])),
    };
    ok(known == commands.len() && each == items, || {
        format!("{items} items: {commands:?}")
    })?;
    let pages = commands.iter().filter(|(name, _)| name == "CODEPAGE");
    let pages: Vec<&str> = pages.map(|(_, page)| page.as_str()).collect();
    let its_own = page.trim_start_matches("cp").replace("utf8", "UTF-8");
    let ends = [pages.first(), pages.last()];
    ok(ends.iter().flatten().all(|page| **page == its_own), || {
        format!("{pages:?}")
    })
}

/// How a font's file may begin: the two that are taken, and others.
const STARTS: &[&[u8]] = &[b"\0\x01\0\0", b"true", b"OTTO", b"ttcf", b"\0\x01"];

/// A font of any name and any file: the printer gets one command with that name, or nothing.
#[test]
fn a_font_is_one_command_or_is_refused() {
    let name = prop_oneof![
        "[A-Z0-9_]{1,8}\\.TTF",
        "[A-Za-z0-9_\"^~:,. ]{0,10}(\\.TTF)?",
    ];
    let file = (select(STARTS), vec(any::<u8>(), 0..40));
    let file = of(file.prop_map(|(start, rest)| [start, &rest].concat()));
    let language = select(&["tspl", "zpl"][..]);
    let memory = of(select(&["flash", "ram"][..]));
    let case = (name, file, language, memory);
    let taken = Tally::of("a font the printer got", 8);
    check_met(seeds!("fonts"), case, &[&taken], |case| {
        let (name, file, language, memory) = case;
        let action = if file.is_some() { "load" } else { "delete" };
        let data = file.as_ref().map(|file| BASE64_STANDARD.encode(file));
        let body = json!({"schema_version": 2, "mode": "wait", "job_id": "a",
            "font": {"action": action, "name": name, "memory": memory, "data": data},
            "printer": {"connection": {"kind": "tcp", "address": "192.0.2.10:9100"},
                        "label_profile": {"language": language}}});
        let (code, answer, jobs) = sent_to("/v2/label/font", &body);
        taken.when(code == 200);
        let refused = code == 400 && answer["reason_code"] == "bad_request";
        let kept = (refused && jobs.is_empty()) || (code == 200 && jobs.len() == 1);
        ok(kept, || format!("{code}: {answer}"))?;
        let in_ram = *memory == Some("ram");
        let file = file.clone().unwrap_or_default();
        let head = match (*language, action, in_ram) {
            ("tspl", "load", false) => format!("DOWNLOAD F,\"{name}\",{},", file.len()),
            ("tspl", "load", true) => format!("DOWNLOAD \"{name}\",{},", file.len()),
            ("tspl", _, false) => format!("KILL F,\"{name}\"\r\n"),
            ("tspl", _, true) => format!("KILL \"{name}\"\r\n"),
            (_, "load", false) => format!("~DYE:{name},B,T,{},,", file.len()),
            (_, "load", true) => format!("~DYR:{name},B,T,{},,", file.len()),
            (_, _, false) => format!("^XA^IDE:{name}^FS^XZ"),
            (_, _, true) => format!("^XA^IDR:{name}^FS^XZ"),
        };
        let want = [head.as_bytes(), &file].concat();
        ok(jobs.iter().all(|job| *job == want), || head.clone())?;
        let signs = name.contains(['"', '^', '~', ',', ':', ' ']);
        ok(refused || !signs, || format!("the name {name:?}"))
    });
}

/// Something else in one place of a label.
#[test]
fn a_damaged_label_is_refused_or_printed_and_nothing_else() {
    let odd = prop_oneof![
        any::<f64>().prop_map(|n| json!(n)),
        any::<i64>().prop_map(|n| json!(n)),
        (-3..=1100i32).prop_map(|n| json!(n)),
        (0..=3000u32).prop_map(|n| json!(f64::from(n) / 10.0)),
        "\\PC{0,8}".prop_map(|s| json!(s)),
        Just(json!("\u{0}\n")),
        Just(Value::Null),
        Just(json!([])),
        Just(json!({})),
    ];
    let case = (request(), of(rows()), any::<prop::sample::Index>(), odd);
    check(seeds!("labels_damaged"), case, |(body, rows, at, odd)| {
        let mut body = match rows {
            Some(rows) => batch_of(body, rows).0,
            None => body.clone(),
        };
        // Every place of the label and of what its printer understands.
        let mut places = Vec::new();
        for key in body["printer"]["label_profile"].as_object().unwrap().keys() {
            places.push(format!("/printer/label_profile/{key}"));
        }
        for key in body["label"].as_object().unwrap().keys() {
            places.push(format!("/label/{key}"));
        }
        let items = body["label"]["items"].as_array().unwrap();
        for (n, item) in items.iter().enumerate() {
            for key in item.as_object().unwrap().keys() {
                places.push(format!("/label/items/{n}/{key}"));
            }
        }
        let records = body["label"]["records"].as_array();
        for (n, record) in records.into_iter().flatten().enumerate() {
            places.push(format!("/label/records/{n}"));
            for key in record.as_object().unwrap().keys() {
                places.push(format!("/label/records/{n}/{key}"));
            }
            for name in record["values"].as_object().unwrap().keys() {
                places.push(format!("/label/records/{n}/values/{name}"));
            }
        }
        *body.pointer_mut(&places[at.index(places.len())]).unwrap() = odd.clone();
        let (code, answer, jobs) = sent(&body);
        if code == 200 {
            ok(jobs.len() == 1, || format!("{} jobs", jobs.len()))?;
            let begins = jobs[0].starts_with(b"SIZE ") || jobs[0].starts_with(b"^XA\n");
            let ends = [&b"^XZ"[..], b"^XZ\n", b"\r\n"];
            let ends = ends.iter().any(|end| jobs[0].ends_with(end));
            ok(begins && ends, || "not a label".into())
        } else {
            let said = !word(&answer, "reason_code").is_empty();
            let known = code == 400 && word(&answer, "outcome") == "refused" && said;
            ok(known && jobs.is_empty(), || format!("{code}: {answer}"))
        }
    });
}
