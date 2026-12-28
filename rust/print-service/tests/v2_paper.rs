//! What two printers on paper asked for: a printer is told the width of its paper, and the test sheet
//! shows which code page the printer has.

mod support;

use std::time::Duration;

use base64::prelude::{Engine, BASE64_STANDARD};
use serde_json::{json, Value};
use support::{Service, StubPrinter};

const SOON: Duration = Duration::from_secs(10);

const INIT: [u8; 2] = [0x1B, 0x40];
const CP866: [u8; 3] = [0x1B, 0x74, 17];

fn at(stub: &StubPrinter) -> Value {
    json!({"kind": "tcp", "address": stub.address()})
}

/// Post it and take what the printer got for it.
async fn sent(svc: &Service, stub: &StubPrinter, path: &str, body: &Value) -> Vec<u8> {
    let before = stub.jobs().len();
    let (code, a) = svc.post_raw(path, &body.to_string()).await;
    assert_eq!((code, a["outcome"].as_str()), (200, Some("printed")), "{a}");
    let jobs = stub.wait_jobs(before + 1, SOON).await;
    jobs.last().unwrap().clone()
}

// ── the width of the paper ───────────────────────────────────────────────────

/// A line in the middle, which the printer puts there by the width it takes the paper to have.
#[tokio::test]
async fn a_printer_is_told_the_width_of_its_paper_first_of_all() {
    let stub = StubPrinter::recording().await;
    let svc = Service::start("").await;
    let items = json!([{"kind": "text", "text": "x", "align": "center"}]);
    let line = [0x1B, 0x61, 1, 0x1B, 0x21, 0, b'x', 0x0A];
    for (profile, area, dots) in [
        (json!({"base": "58mm"}), &[0x1D, 0x57, 0x80, 0x01][..], 384),
        (json!({"base": "80mm"}), &[], 0),
        (
            json!({"base": "80mm", "print_area_dots": 576}),
            &[0x1D, 0x57, 0x40, 0x02],
            576,
        ),
        (
            json!({"base": "58mm", "print_area_dots": 200}),
            &[0x1D, 0x57, 200, 0],
            200,
        ),
        (
            json!({"base": "80mm", "print_area_dots": 1200}),
            &[0x1D, 0x57, 0xB0, 0x04],
            1200,
        ),
        (json!({"base": "58mm", "print_area_dots": 0}), &[], 0),
        (json!({"base": "80mm", "print_area_dots": 0}), &[], 0),
        // As wide as the service draws, unless the profile says otherwise.
        (
            json!({"base": "58mm", "dots_per_line": 420}),
            &[0x1D, 0x57, 0xA4, 0x01],
            420,
        ),
        (
            json!({"base": "58mm", "dots_per_line": 420, "print_area_dots": 400}),
            &[0x1D, 0x57, 0x90, 0x01],
            400,
        ),
        (
            json!({"base": "58mm", "dots_per_line": 420, "print_area_dots": 0}),
            &[],
            0,
        ),
        (json!({"base": "80mm", "dots_per_line": 420}), &[], 0),
    ] {
        let printer = json!({"connection": at(&stub), "profile": profile});
        let body = json!({"schema_version": 2, "printer": printer, "mode": "wait", "items": items});
        let got = sent(&svc, &stub, "/v2/print", &body).await;
        let want = [&INIT[..], area, &CP866, &line].concat();
        assert_eq!(got, want, "{profile}");

        // A look says what will be sent.
        let look = json!({"schema_version": 2, "printer": printer});
        let (code, a) = svc.post_raw("/v2/look", &look.to_string()).await;
        assert_eq!(code, 200, "{a}");
        assert_eq!(a["capabilities"]["print_area_dots"], dots, "{profile}: {a}");
    }

    // The density, too, comes after it.
    let profile = json!({"base": "58mm", "density_command": "dc2_hash", "density": 9});
    let printer = json!({"connection": at(&stub), "profile": profile});
    let body = json!({"schema_version": 2, "printer": printer, "mode": "wait", "items": items});
    let got = sent(&svc, &stub, "/v2/print", &body).await;
    let area = [0x1D, 0x57, 0x80, 0x01];
    let want = [&INIT[..], &area, &[0x12, 0x23, 9], &CP866, &line].concat();
    assert_eq!(got, want);
}

/// The same printer had a job for a 58 mm paper just before.
#[tokio::test]
async fn a_raw_job_is_told_nothing_of_the_paper() {
    let stub = StubPrinter::recording().await;
    let svc = Service::start("").await;
    let printer = json!({"connection": at(&stub), "profile": {"base": "58mm"}});
    let items = json!([{"kind": "text", "text": "x"}]);
    let body = json!({"schema_version": 2, "printer": printer, "mode": "wait", "items": items});
    sent(&svc, &stub, "/v2/print", &body).await;
    for bytes in [&b"\x1B@RAW\n"[..], b"^XA^XZ"] {
        let body = json!({"schema_version": 2, "connection": at(&stub), "mode": "wait",
            "data": BASE64_STANDARD.encode(bytes)});
        assert_eq!(sent(&svc, &stub, "/v2/raw", &body).await, bytes);
    }
}

/// The width told is not on paper: the same receipt with another one is the same receipt. The bytes
/// of a raw job are its own, those of this command too.
#[tokio::test]
async fn a_repeat_is_one_whatever_width_the_printer_is_told() {
    let stub = StubPrinter::recording().await;
    let svc = Service::start("").await;
    let items = json!([{"kind": "text", "text": "x"}]);
    for (n, area) in [Value::Null, json!(0), json!(300)].iter().enumerate() {
        let mut profile = json!({"base": "58mm"});
        if !area.is_null() {
            profile["print_area_dots"] = area.clone();
        }
        let printer = json!({"connection": at(&stub), "profile": profile});
        let body = json!({"schema_version": 2, "printer": printer, "mode": "wait",
            "job_id": "receipt", "items": items});
        let (code, a) = svc.post_raw("/v2/print", &body.to_string()).await;
        assert_eq!((code, a["outcome"].as_str()), (200, Some("printed")), "{a}");
        assert_eq!(a["duplicate"] == true, n > 0, "{area}: {a}");
    }
    for (n, dots) in [100, 200].into_iter().enumerate() {
        let bytes = [&INIT[..], &[0x1D, 0x57, dots, 0], b"x\n"].concat();
        let body = json!({"schema_version": 2, "connection": at(&stub), "mode": "wait",
            "job_id": "label", "data": BASE64_STANDARD.encode(&bytes)});
        assert_eq!(sent(&svc, &stub, "/v2/raw", &body).await, bytes, "{n}");
    }
    assert_eq!(stub.jobs().len(), 3);
}

// ── the code pages on the test sheet ─────────────────────────────────────────

/// Where `what` begins in `bytes`; it is there once.
fn place(bytes: &[u8], what: &[u8]) -> usize {
    let mut found = (0..bytes.len()).filter(|i| bytes[*i..].starts_with(what));
    let first = found.next().expect("it is there");
    assert_eq!(found.next(), None, "it is there twice");
    first
}

/// The bytes of the words are written down here from the pages' own tables.
#[tokio::test]
async fn the_test_sheet_has_the_same_words_in_every_code_page_and_then_its_own_again() {
    let stub = StubPrinter::recording().await;
    let svc = Service::start("").await;
    // Її щастя: є їжа, Єва
    let cp866 = b"\xF4\xF5 \xE9\xA0\xE1\xE2\xEF: \xF3 \xF5\xA6\xA0, \xF2\xA2\xA0";
    let cp1125 = b"\xF8\xF9 \xE9\xA0\xE1\xE2\xEF: \xF5 \xF9\xA6\xA0, \xF4\xA2\xA0";
    let cp1251 = b"\xAF\xBF \xF9\xE0\xF1\xF2\xFF: \xBA \xBF\xE6\xE0, \xAA\xE2\xE0";
    let lines = [
        [&[0x1B, 0x74, 17][..], b"cp866/17 ", cp866].concat(),
        [&[0x1B, 0x74, 44][..], b"cp1125/44 ", cp1125].concat(),
        [&[0x1B, 0x74, 46][..], b"cp1251/46 ", cp1251].concat(),
    ];
    // With the longest line, its three bytes of a command aside.
    assert_eq!(lines.iter().map(|l| l.len() - 3).max(), Some(30));
    let mut block = b"\x1Ba\x00\x1B!\x00which code page can you read?\n".to_vec();
    for line in &lines {
        block.extend(line);
        block.push(0x0A);
    }
    for (keys, own) in [
        (json!({}), 17),
        (json!({"code_page": "cp1251"}), 46),
        // The number this printer knows its page by.
        (json!({"code_page": "cp1251", "code_page_number": 73}), 73),
        (json!({"code_page": "cp1125", "qr": "none"}), 44),
    ] {
        for base in ["58mm", "80mm"] {
            let mut profile = keys.clone();
            profile["base"] = json!(base);
            let printer = json!({"connection": at(&stub), "profile": profile});
            let body = json!({"schema_version": 2, "printer": printer});
            let sheet = sent(&svc, &stub, "/v2/test", &body).await;
            let end = place(&sheet, &block) + block.len();
            assert_eq!(sheet[end..end + 3], [0x1B, 0x74, own], "{profile}");
            // The text is all above it.
            let pair = place(&sheet, b"pair: left");
            assert!(pair < end - block.len(), "{profile}");
        }
    }
}

/// Version 1's sheet is as it was.
#[tokio::test]
async fn the_sheet_of_a_named_printer_has_its_own_code_page_only() {
    let stub = StubPrinter::recording().await;
    let svc = Service::start(&support::tcp("front", &stub.address(), "")).await;
    let (code, a) = svc.post("/v1/printers/front/test").await;
    assert_eq!((code, a["outcome"].as_str()), (200, Some("printed")), "{a}");
    let sheet = stub.wait_jobs(1, SOON).await.remove(0);
    assert_eq!(sheet[..5], [&INIT[..], &CP866].concat());
    let pages = sheet.windows(2).filter(|w| *w == [0x1B, 0x74]);
    assert_eq!(pages.count(), 1);
}
