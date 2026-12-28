//! What version 2 prints besides version 1's items: codes the service draws itself, bar codes, the
//! small font, the beep, the density; and the preview. By examples, byte for byte; every job there
//! may be is lane R's matter (`tests/fuzz/receipt.rs`).

mod support;

use std::time::Duration;

use print_contract::v2::feature;
use serde_json::{json, Value};
use support::{refusing_address, Service, StubPrinter};

const SOON: Duration = Duration::from_secs(10);

/// A version 2 job that is waited for.
fn job(address: &str, profile: &Value, items: &Value) -> Value {
    json!({
        "schema_version": 2,
        "printer": {"connection": {"kind": "tcp", "address": address}, "profile": profile},
        "mode": "wait",
        "items": items,
    })
}

async fn post(svc: &Service, path: &str, body: &Value) -> (u16, Value) {
    svc.post_raw(path, &body.to_string()).await
}

/// Print and wait: the answer, and the bytes the printer got after `ESC @` and the code page.
async fn printed(stub: &StubPrinter, body: &Value) -> (Value, Vec<u8>) {
    let svc = Service::start("").await;
    let before = stub.jobs().len();
    let (code, a) = post(&svc, "/v2/print", body).await;
    assert_eq!((code, a["outcome"].as_str()), (200, Some("printed")), "{a}");
    let jobs = stub.wait_jobs(before + 1, SOON).await;
    let bytes = jobs.last().unwrap();
    assert_eq!(bytes[..2], [0x1B, 0x40]);
    let page = bytes.windows(2).position(|w| w == [0x1B, 0x74]).unwrap();
    let head = bytes[2..page].to_vec();
    (a, [head, bytes[page + 3..].to_vec()].concat())
}

fn is_there(bytes: &[u8], what: &[u8]) -> bool {
    bytes.windows(what.len()).any(|w| w == what)
}

const LEFT: [u8; 3] = [0x1B, b'a', 0];
const CENTRE: [u8; 3] = [0x1B, b'a', 1];
const NORMAL: [u8; 3] = [0x1B, b'!', 0];

// ── a QR code the service draws ──────────────────────────────────────────────

/// 21 modules: 29 with the quiet zone, 145 dots at size 5, 119 blank dots before it on 384.
#[tokio::test]
async fn a_qr_code_goes_as_a_picture_the_way_the_profile_names() {
    let stub = StubPrinter::recording().await;
    let items = json!([{"kind": "qr", "data": "A"}]);
    let body = job(
        &stub.address(),
        &json!({"base": "58mm", "qr": "raster"}),
        &items,
    );
    let (a, bytes) = printed(&stub, &body).await;
    assert!(
        a["qr_size_used"].is_null() && a["qr_as_text"].is_null(),
        "{a}"
    );
    // Bands of 48, 48, 48 and 1 rows, each of (119 + 145) / 8 = 33 bytes across.
    let band = |rows: u8| [0x1D, b'v', b'0', 0, 33, 0, rows, 0];
    assert_eq!(bytes[..3], LEFT);
    let mut at = 3;
    for rows in [48, 48, 48, 1] {
        assert_eq!(bytes[at..at + 8], band(rows), "at {at}");
        at += 8 + 33 * usize::from(rows);
    }
    assert_eq!(at, bytes.len());
    // The code's first dark row is the 21st: 20 blank ones above it, and 119 + 20 blank dots.
    let first = &bytes[11..11 + 33 * 21];
    assert!(first[..33 * 20].iter().all(|b| *b == 0));
    let row = &first[33 * 20..];
    assert_eq!((&row[..17], row[17]), (&[0; 17][..], 0b0001_1111));

    let body = job(
        &stub.address(),
        &json!({"base": "58mm", "qr": "bit_image"}),
        &items,
    );
    let (_, bytes) = printed(&stub, &body).await;
    // 24 dots a line for the picture, 7 lines of 264 columns, the usual spacing after it.
    assert_eq!(bytes[..6], [0x1B, b'a', 0, 0x1B, b'3', 24]);
    let mut at = 6;
    for _ in 0..7 {
        assert_eq!(bytes[at..at + 5], [0x1B, b'*', 33, 8, 1], "at {at}");
        at += 5 + 3 * 264;
        assert_eq!(bytes[at], 0x0A);
        at += 1;
    }
    assert_eq!(bytes[at..], [0x1B, b'2']);
}

#[tokio::test]
async fn a_qr_code_too_wide_is_made_smaller_and_then_text() {
    let stub = StubPrinter::recording().await;
    let profile = json!({"base": "58mm", "qr": "raster", "dots_per_line": 200});
    // 29 modules across: 6 dots each on 200, not the 16 asked.
    let items = json!([
        {"kind": "qr", "data": "A", "size": 16},
        {"kind": "qr", "data": "A", "size": 3},
    ]);
    let body = job(&stub.address(), &profile, &items);
    let (a, _) = printed(&stub, &body).await;
    assert_eq!(a["qr_size_used"], 6, "{a}");
    assert!(a["qr_as_text"].is_null(), "{a}");

    // 1,000 letters take more than 92 modules: they are printed, and what cannot be is replaced
    // though the profile says "refuse".
    let data = format!("i\u{456}\t{}", "a".repeat(1000));
    let profile = json!({"base": "58mm", "qr": "raster", "dots_per_line": 200,
                         "unencodable": "refuse"});
    let items = json!([{"kind": "qr", "data": data}]);
    let (a, bytes) = printed(&stub, &job(&stub.address(), &profile, &items)).await;
    assert_eq!(a["qr_as_text"], true, "{a}");
    assert!(a["qr_size_used"].is_null(), "{a}");
    assert_eq!(a["substituted"]["count"], 2, "{a}");
    let text: Vec<u8> = bytes[6..].iter().copied().filter(|b| *b != 0x0A).collect();
    let want = format!("ii?{}", "a".repeat(1000));
    assert_eq!(String::from_utf8(text).unwrap(), want);
}

// ── a bar code ───────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_bar_code_is_the_printers_the_services_or_text() {
    let stub = StubPrinter::recording().await;
    let with = |barcode: &str, items: &Value| {
        let profile = json!({"base": "58mm", "barcode": barcode});
        job(&stub.address(), &profile, items)
    };
    let short = json!([{"kind": "barcode", "data": "A{12"}]);
    let (a, bytes) = printed(&stub, &with("native", &short)).await;
    assert!(a["barcode_as_text"].is_null(), "{a}");
    let native = [
        &CENTRE[..],
        &[0x1D, b'H', 2, 0x1D, b'h', 80, 0x1D, b'w', 2],
        &[0x1D, b'k', 73, 7],
        b"{BA{{12",
        &LEFT,
    ];
    assert_eq!(bytes, native.concat());

    let low = json!([{"kind": "barcode", "data": "A{12", "height": 16, "text": "none"}]);
    let (_, bytes) = printed(&stub, &with("native", &low)).await;
    assert_eq!(
        bytes[3..12],
        [0x1D, b'H', 0, 0x1D, b'h', 16, 0x1D, b'w', 2]
    );

    // Start B, `A`, `{`, to C, `12`, the check and the stop: 79 modules, 99 with the quiet zones, at
    // 2 dots 198 of 384, 93 blank before it.
    let (_, bytes) = printed(&stub, &with("raster", &low)).await;
    let across = (93 + 198usize).div_ceil(8) as u8;
    assert_eq!(bytes[..3], LEFT);
    assert_eq!(bytes[3..11], [0x1D, b'v', b'0', 0, across, 0, 16, 0]);
    assert_eq!(bytes.len(), 11 + 16 * usize::from(across));
    let (_, bytes) = printed(&stub, &with("raster", &short)).await;
    let below = [&CENTRE[..], &NORMAL, b"A{12\n"].concat();
    assert!(bytes.ends_with(&below), "{bytes:02X?}");

    let (a, bytes) = printed(&stub, &with("none", &short)).await;
    assert_eq!(a["barcode_as_text"], true, "{a}");
    assert_eq!(bytes, [&LEFT[..], &NORMAL, b"A{12\n"].concat());

    // 48 characters are 563 modules in one set: not on this paper at 1 dot either.
    let long = json!([{"kind": "barcode", "data": "x".repeat(48)}]);
    for way in ["native", "raster"] {
        let (a, bytes) = printed(&stub, &with(way, &long)).await;
        assert_eq!(a["barcode_as_text"], true, "{way}: {a}");
        assert!(is_there(&bytes, &[b'x'; 32]), "{way}");
    }
}

#[tokio::test]
async fn a_bar_code_with_anything_wrong_is_a_bad_request_naming_the_field() {
    let stub = StubPrinter::recording().await;
    let svc = Service::start("").await;
    let long = "1".repeat(49);
    for (item, field) in [
        (json!({"kind": "barcode"}), "data"),
        (json!({"kind": "barcode", "data": ""}), "data"),
        (json!({"kind": "barcode", "data": long}), "data"),
        (json!({"kind": "barcode", "data": "1\n2"}), "data"),
        (json!({"kind": "barcode", "data": "№1"}), "data"),
        (json!({"kind": "barcode", "data": "\u{7F}"}), "data"),
        (
            json!({"kind": "barcode", "data": "1", "height": 15}),
            "height",
        ),
        (
            json!({"kind": "barcode", "data": "1", "height": 256}),
            "256",
        ),
        (
            json!({"kind": "barcode", "data": "1", "text": "above"}),
            "above",
        ),
        (json!({"kind": "barcode", "data": "1", "size": 2}), "size"),
    ] {
        let body = job(&stub.address(), &json!({"base": "58mm"}), &json!([item]));
        for path in ["/v2/print", "/v2/preview"] {
            let (code, a) = post(&svc, path, &body).await;
            let reason = a["reason_code"].as_str();
            assert_eq!((code, reason), (400, Some("bad_request")), "{item}: {a}");
            let text = a["reason_text"].as_str().unwrap();
            assert!(text.contains(field), "{item}: {text}");
        }
    }
    assert!(stub.jobs().is_empty());
}

// ── the small font ───────────────────────────────────────────────────────────

#[tokio::test]
async fn a_condensed_item_is_in_font_b_and_as_wide_as_that_has_characters() {
    let stub = StubPrinter::recording().await;
    let line = "x".repeat(42);
    let items = json!([
        {"kind": "text", "text": line, "condensed": true},
        {"kind": "pair", "left": "a", "right": "9.00", "condensed": true},
        {"kind": "text", "text": "y"},
    ]);
    let (_, bytes) = printed(
        &stub,
        &job(&stub.address(), &json!({"base": "58mm"}), &items),
    )
    .await;
    let small = |line: &str| {
        let font = |n: u8| [0x1B, b'M', n];
        [&LEFT[..], &NORMAL, &font(1), line.as_bytes(), b"\n", &font(0)].concat()
    };
    let pair = format!("a{}9.00", " ".repeat(37));
    let normal = [&LEFT[..], &NORMAL, b"y\n"].concat();
    assert_eq!(bytes, [small(&line), small(&pair), normal].concat());

    // The profile's own number.
    let profile = json!({"base": "58mm", "chars_per_line_condensed": 40});
    let (_, bytes) = printed(&stub, &job(&stub.address(), &profile, &items)).await;
    assert!(is_there(&bytes, format!("{}\nxx\n", "x".repeat(40)).as_bytes()));
}

// ── the beep and the density ─────────────────────────────────────────────────

#[tokio::test]
async fn the_printer_beeps_after_the_last_line_and_before_the_cut() {
    let stub = StubPrinter::recording().await;
    let items = json!([{"kind": "text", "text": "x"}, {"kind": "feed", "lines": 1}, {"kind": "cut"}]);
    let text = [&LEFT[..], &NORMAL, b"x\n"].concat();
    let end = [0x1B, b'd', 1, 0x1D, b'V', 0x42, 0];
    for (beep, sound) in [
        (json!("bel"), &[0x07][..]),
        (json!("esc_b"), &[0x1B, b'B', 2, 2]),
        (json!("none"), &[]),
        (json!(null), &[]),
    ] {
        let mut profile = json!({"base": "80mm"});
        if beep.is_string() {
            profile["beep"] = beep.clone();
        }
        let mut body = job(&stub.address(), &profile, &items);
        body["beep"] = json!(true);
        let (a, bytes) = printed(&stub, &body).await;
        assert_eq!(bytes, [&text[..], sound, &end].concat(), "{beep}");
        let unsupported = a["beep_unsupported"] == json!(true);
        assert_eq!(unsupported, sound.is_empty(), "{beep}: {a}");
        // Not asked: no beep, and not a word of it.
        body["beep"] = json!(false);
        let (a, bytes) = printed(&stub, &body).await;
        assert_eq!(bytes, [&text[..], &end].concat(), "{beep}");
        assert!(a["beep_unsupported"].is_null(), "{a}");
    }
}

#[tokio::test]
async fn the_density_is_sent_once_and_only_in_its_commands_range() {
    let stub = StubPrinter::recording().await;
    let items = json!([{"kind": "text", "text": "x"}, {"kind": "text", "text": "y"}]);
    let with = |command: Value, n: Value| {
        let mut profile = json!({"base": "80mm"});
        for (key, value) in [("density_command", command), ("density", n)] {
            if !value.is_null() {
                profile[key] = value;
            }
        }
        job(&stub.address(), &profile, &items)
    };
    let (_, plain) = printed(&stub, &with(json!(null), json!(null))).await;
    for (command, n, bytes) in [
        ("gs_paren_k", -6, &[0x1D, b'(', b'K', 2, 0, 49, 250][..]),
        ("gs_paren_k", 0, &[0x1D, b'(', b'K', 2, 0, 49, 0]),
        ("gs_paren_k", 8, &[0x1D, b'(', b'K', 2, 0, 49, 8]),
        ("dc2_hash", 0, &[0x12, b'#', 0]),
        ("dc2_hash", 255, &[0x12, b'#', 255]),
    ] {
        let (_, got) = printed(&stub, &with(json!(command), json!(n))).await;
        assert_eq!(got, [bytes, &plain].concat(), "{command} {n}");
    }
    let before = stub.jobs().len();
    let svc = Service::start("").await;
    for (command, n, field) in [
        (json!("gs_paren_k"), json!(-7), "density"),
        (json!("gs_paren_k"), json!(9), "density"),
        (json!("dc2_hash"), json!(-1), "density"),
        (json!("dc2_hash"), json!(256), "density"),
        (json!("gs_paren_k"), json!(null), "density"),
        (json!(null), json!(3), "density"),
        (json!("none"), json!(3), "density"),
    ] {
        let (code, a) = post(&svc, "/v2/print", &with(command.clone(), n.clone())).await;
        let reason = a["reason_code"].as_str();
        assert_eq!((code, reason), (400, Some("bad_printer")), "{command} {n}: {a}");
        let text = a["reason_text"].as_str().unwrap();
        assert!(text.contains(field), "{command} {n}: {text}");
    }
    assert_eq!(stub.jobs().len(), before);
}

// ── what a profile may not say ───────────────────────────────────────────────

#[tokio::test]
async fn a_width_out_of_its_bounds_is_refused_naming_the_field() {
    let svc = Service::start("").await;
    let nobody = refusing_address();
    for (key, wrong) in [
        ("dots_per_line", [199, 1201]),
        ("chars_per_line_condensed", [15, 129]),
    ] {
        for n in wrong {
            let mut profile = json!({"base": "58mm"});
            profile[key] = json!(n);
            let items = json!([{"kind": "feed", "lines": 1}]);
            let (code, a) = post(&svc, "/v2/print", &job(&nobody, &profile, &items)).await;
            let reason = a["reason_code"].as_str();
            assert_eq!((code, reason), (400, Some("bad_printer")), "{key} {n}: {a}");
            assert!(a["reason_text"].as_str().unwrap().contains(key), "{a}");
        }
    }
}

// ── the preview ──────────────────────────────────────────────────────────────

/// Nobody is there to print: a preview asks nobody.
#[tokio::test]
async fn a_preview_shows_the_paper_and_touches_nothing() {
    let nobody = refusing_address();
    let svc = Service::start("").await;
    let items = json!([
        {"kind": "text", "text": "Крамниця", "align": "center", "bold": true, "size": "double"},
        {"kind": "text", "text": "small", "condensed": true},
        {"kind": "pair", "left": "Чай", "right": "9 ₴"},
        {"kind": "qr", "data": "A", "size": 16},
        {"kind": "barcode", "data": "A-1", "height": 40},
        {"kind": "feed", "lines": 1},
        {"kind": "cut"},
        {"kind": "drawer"},
    ]);
    let profile = json!({"base": "58mm", "qr": "raster", "feed_after": 1});
    let mut body = job(&nobody, &profile, &items);
    body["beep"] = json!(true);
    body["job_id"] = json!("seen");
    let want = json!({
        "schema_version": 2,
        "chars_per_line": 32,
        "lines": [
            {"kind": "text", "text": "Крамниця", "align": "center", "bold": true, "double": "both"},
            {"kind": "text", "text": "small", "align": "left", "condensed": true},
            {"kind": "text", "text": format!("Чай{}9 грн", " ".repeat(24)), "align": "left"},
            {"kind": "qr", "text": "A", "align": "center", "size": 13},
            {"kind": "barcode", "text": "A-1", "align": "center", "size": 2, "height": 40},
            {"kind": "text", "text": "A-1", "align": "center"},
            {"kind": "text", "text": "", "align": "left"},
            {"kind": "text", "text": "", "align": "left"},
        ],
        "skipped": [{"index": 6, "kind": "cut"}, {"index": 7, "kind": "drawer"}],
        "substituted": {"count": 1, "characters": "₴"},
        "qr_size_used": 13,
        "beep_unsupported": true,
    });
    for _ in 0..2 {
        let (code, a) = post(&svc, "/v2/preview", &body).await;
        assert_eq!(code, 200, "{a}");
        // What is false is left out, or said.
        for (key, value) in want.as_object().unwrap() {
            if key != "lines" {
                assert_eq!(a[key], *value, "{key}");
            }
        }
        let lines = a["lines"].as_array().unwrap();
        assert_eq!(lines.len(), 8, "{a}");
        for (line, want) in lines.iter().zip(want["lines"].as_array().unwrap()) {
            for key in ["kind", "text", "align", "double", "size", "height"] {
                assert_eq!(line[key], want[key], "{key} of {line}");
            }
            for key in ["bold", "condensed"] {
                let marked = |v: &Value| v[key] == json!(true);
                assert_eq!(marked(line), marked(want), "{key} of {line}");
            }
        }
    }
    // The id was not remembered.
    let (_, a) = post(&svc, "/v2/print", &body).await;
    assert_eq!(a["reason_code"], "device_connect", "{a}");
    assert_ne!(a["duplicate"], true, "{a}");

    // Refused by the reason a print would have, and never for its connection.
    body["items"] = json!([{"kind": "rule", "ch": "--"}]);
    let (code, a) = post(&svc, "/v2/preview", &body).await;
    assert_eq!((code, a["reason_code"].as_str()), (400, Some("bad_item")), "{a}");
    body["items"] = json!([{"kind": "rule"}]);
    body["printer"]["connection"] = json!({"kind": "usb", "vendor_id": 1, "product_id": 2});
    let (code, a) = post(&svc, "/v2/preview", &body).await;
    assert_eq!(code, 200, "{a}");
    assert_eq!(a["lines"][0]["text"], "-".repeat(32), "{a}");
}

#[tokio::test]
async fn the_service_says_what_it_can_do() {
    let svc = Service::start("").await;
    let (_, about) = svc.get("/v2/about").await;
    let features = about["features"].as_array().unwrap();
    for one in [
        feature::QR_PICTURE,
        feature::BARCODE,
        feature::CONDENSED,
        feature::BEEP,
        feature::DENSITY,
        feature::PREVIEW,
    ] {
        assert!(features.contains(&json!(one)), "{one}: {about}");
    }
}

/// The sheet draws its QR code the profile's way, so that a person sees whether it scans.
#[tokio::test]
async fn the_test_sheet_has_the_qr_code_the_profiles_way() {
    let stub = StubPrinter::recording().await;
    let svc = Service::start("").await;
    for (n, (qr, command)) in [
        ("raster", &[0x1D, b'v', b'0'][..]),
        ("bit_image", &[0x1B, b'*', 33]),
        ("native", &[0x1D, b'(', b'k']),
    ]
    .into_iter()
    .enumerate()
    {
        let mut body = job(&stub.address(), &json!({"base": "80mm", "qr": qr}), &json!([]));
        let body = body.as_object_mut().unwrap();
        body.remove("items");
        body.remove("mode");
        let (code, a) = post(&svc, "/v2/test", &json!(body)).await;
        assert_eq!(code, 200, "{a}");
        let jobs = stub.wait_jobs(n + 1, SOON).await;
        assert!(is_there(jobs.last().unwrap(), command), "{qr}");
    }
}
