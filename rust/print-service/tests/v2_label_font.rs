//! `POST /v2/label/font`: a TrueType font into the memory of a label printer, and out of it. The files
//! here are a few made-up bytes that begin as such a font does.

mod support;

use std::time::Duration;

use base64::prelude::{Engine, BASE64_STANDARD};
use print_contract::v2::label::{MAX_FONT_BODY_BYTES, MAX_FONT_BYTES};
use print_service::Settings;
use serde_json::{json, Value};
use support::{Service, StubPrinter};

const SOON: Duration = Duration::from_secs(30);

const TRUETYPE: &[u8] = b"\x00\x01\x00\x00\r\n\"^XA\xFF\x00";

fn request(address: &str, language: &str, font: Value) -> Value {
    json!({"schema_version": 2, "mode": "wait", "font": font, "printer":
        {"connection": {"kind": "tcp", "address": address},
         "label_profile": {"language": language}}})
}

fn load(data: &[u8]) -> Value {
    json!({"action": "load", "name": "SANS.TTF", "data": BASE64_STANDARD.encode(data)})
}

async fn post(svc: &Service, path: &str, body: &Value) -> (u16, Value) {
    svc.post_raw(path, &body.to_string()).await
}

/// `reason` and a part of the text; the preview says the same.
async fn refused(svc: &Service, body: &Value, code: u16, reason: &str, part: &str) {
    let (got, a) = post(svc, "/v2/label/font", body).await;
    let said = (got, a["outcome"].as_str(), a["reason_code"].as_str());
    let want = (code, Some("refused"), Some(reason));
    assert_eq!(said, want, "{a} for {part}");
    let text = a["reason_text"].as_str().unwrap();
    assert!(text.contains(part), "{text}, not {part}");
    let (got, shown) = post(svc, "/v2/label/font/preview", body).await;
    assert_eq!(got, code, "{shown}");
    assert_eq!(shown["reason_code"], a["reason_code"], "{shown}");
    assert_eq!(shown["reason_text"], a["reason_text"], "{shown}");
}

#[tokio::test]
async fn a_font_is_loaded_and_deleted_in_both_languages_and_both_memories() {
    let stub = StubPrinter::recording().await;
    let svc = Service::start("").await;
    let mut jobs = Vec::new();
    for (language, memory, loads, deletes) in [
        (
            "tspl",
            json!("flash"),
            "DOWNLOAD F,\"SANS.TTF\",12,",
            "KILL F,\"SANS.TTF\"\r\n",
        ),
        (
            "tspl",
            json!("ram"),
            "DOWNLOAD \"SANS.TTF\",12,",
            "KILL \"SANS.TTF\"\r\n",
        ),
        (
            "zpl",
            json!("flash"),
            "~DYE:SANS.TTF,B,T,12,,",
            "^XA^IDE:SANS.TTF^FS^XZ",
        ),
        (
            "zpl",
            json!("ram"),
            "~DYR:SANS.TTF,B,T,12,,",
            "^XA^IDR:SANS.TTF^FS^XZ",
        ),
        // With none said: the one that stays.
        (
            "tspl",
            Value::Null,
            "DOWNLOAD F,\"SANS.TTF\",12,",
            "KILL F,\"SANS.TTF\"\r\n",
        ),
        (
            "zpl",
            Value::Null,
            "~DYE:SANS.TTF,B,T,12,,",
            "^XA^IDE:SANS.TTF^FS^XZ",
        ),
    ] {
        let mut font = load(TRUETYPE);
        let mut delete = json!({"action": "delete", "name": "SANS.TTF"});
        if !memory.is_null() {
            font["memory"] = memory.clone();
            delete["memory"] = memory;
        }
        let loaded = [loads.as_bytes(), TRUETYPE].concat();
        for (font, bytes, commands) in [
            (font, loaded, format!("{loads}<12 bytes>")),
            (delete, deletes.into(), deletes.into()),
        ] {
            let body = request(&stub.address(), language, font);
            let (code, shown) = post(&svc, "/v2/label/font/preview", &body).await;
            let want = json!({"schema_version": 2, "commands": commands, "bytes": bytes.len()});
            assert_eq!((code, shown), (200, want));
            assert_eq!(stub.connections(), jobs.len());
            let (code, a) = post(&svc, "/v2/label/font", &body).await;
            assert_eq!((code, &a["outcome"]), (200, &json!("printed")), "{a}");
            jobs.push(bytes);
            assert_eq!(stub.wait_jobs(jobs.len(), SOON).await, jobs);
        }
    }
}

#[tokio::test]
async fn a_wrong_font_is_refused_by_its_field() {
    let stub = StubPrinter::recording().await;
    let svc = Service::start("").await;
    let name = "must be 1 to 8 of A to Z, 0 to 9 and \"_\", and .TTF";
    let base64 = |data: &[u8]| json!(BASE64_STANDARD.encode(data));
    #[rustfmt::skip]
    let wrong = [
        ("name", json!("sans.TTF"), name),
        ("name", json!("SANS.ttf"), name),
        ("name", json!("SANS"), name),
        ("name", json!(".TTF"), name),
        ("name", json!("SANS12345.TTF"), name),
        ("name", json!("E:SANS.TTF"), name),
        ("name", json!("A\"B.TTF"), name),
        ("name", json!("A.B.TTF"), name),
        ("name", json!("ЇЖА.TTF"), name),
        ("name", json!(1), "font.name: invalid type"),
        ("action", json!("list"), "font.action: unknown variant"),
        ("memory", json!("card"), "font.memory: unknown variant"),
        ("size", json!(1), "font: unknown field `size`"),
        ("action", json!("delete"), "font.data is for \"action\": \"load\" only"),
        ("data", Value::Null, "font.data is missing"),
        ("data", json!("?"), "font.data is not base64"),
        ("data", base64(b""), "font.data is not a TrueType font"),
        ("data", base64(b"\0\x01\0"), "font.data is not a TrueType font"),
        ("data", base64(b"\0\x01\0\x01 more"), "font.data is not a TrueType font"),
        ("data", base64(b"wOF2 more"), "font.data is not a TrueType font"),
        ("data", base64(b"OTTO more"), "outlines of the other kind (OTTO"),
        ("data", base64(b"ttcf more"), "a collection of fonts (ttcf"),
    ];
    for (field, value, part) in wrong {
        for language in ["tspl", "zpl"] {
            let mut font = load(TRUETYPE);
            font[field] = value.clone();
            let body = request(&stub.address(), language, font);
            refused(&svc, &body, 400, "bad_request", part).await;
        }
    }
    #[rustfmt::skip]
    let wrong = [
        ("", "font", json!("SANS.TTF"), "bad_request", "font must be a font: {"),
        ("", "label", json!({}), "bad_request", "unknown field `label`"),
        ("", "schema_version", json!(1), "bad_schema_version", "must be 2"),
        ("", "job_id", json!(""), "bad_request", "job_id"),
        ("", "mode", json!("later"), "bad_request", "mode: unknown variant"),
        ("/printer", "label_profile", json!({}), "bad_printer", "missing field `language`"),
        ("/printer/label_profile", "dpi", json!(204), "bad_printer", "dpi 204 is not one of"),
        ("/printer", "connection", json!({"kind": "windows_driver", "printer": "P"}),
         "raw_needs_a_byte_connection", "needs a connection that takes bytes"),
    ];
    for (at, field, value, reason, part) in wrong {
        let mut body = request(&stub.address(), "tspl", load(TRUETYPE));
        body.pointer_mut(at).unwrap()[field] = value;
        refused(&svc, &body, 400, reason, part).await;
    }
    // The other way a font of this kind may begin. A `_` is no letter of a name that ZPL loads.
    let mut font = load(b"true more");
    font["name"] = json!("A_1.TTF");
    let body = request(&stub.address(), "tspl", font.clone());
    let (code, a) = post(&svc, "/v2/label/font/preview", &body).await;
    assert_eq!(code, 200, "{a}");
    let part = "font.name \"A_1.TTF\": zpl loads no name with \"_\"";
    let body = request(&stub.address(), "zpl", font);
    refused(&svc, &body, 400, "bad_request", part).await;
    assert_eq!(stub.connections(), 0);
}

/// Loaded once, and not again by a request that is sent again: flash memory wears.
#[tokio::test]
async fn a_font_goes_the_way_of_a_raw_job() {
    let stub = StubPrinter::recording().await;
    let svc = Service::start("").await;
    let mut body = request(&stub.address(), "tspl", load(TRUETYPE));
    body["job_id"] = json!("font-1");
    let (code, a) = post(&svc, "/v2/label/font", &body).await;
    let want = json!({"schema_version": 2, "outcome": "printed", "job_id": "font-1"});
    assert_eq!((code, a), (200, want));
    let (_, a) = post(&svc, "/v2/label/font", &body).await;
    assert_eq!(a["duplicate"], true, "{a}");
    assert_eq!(stub.connections(), 1);
    // The same id, and another file.
    body["font"] = load(b"true more");
    let (_, a) = post(&svc, "/v2/label/font", &body).await;
    assert_eq!(a["job_id_reused"], true, "{a}");
    let jobs = stub.wait_jobs(2, SOON).await;
    assert_eq!(jobs[1], b"DOWNLOAD F,\"SANS.TTF\",9,true more");

    // The file is the caller's bytes, as those of a raw job.
    for (settings, reason) in [
        ("allow_raw = false", "raw_disabled"),
        ("allow_described_printer = false", "described_printer_off"),
    ] {
        let svc = Service::start_with(Settings::from_toml(settings).unwrap()).await;
        refused(&svc, &body, 403, reason, "settings").await;
    }
    assert_eq!(stub.connections(), 2);
}

/// A printer that takes nothing for a while: a label is cut off by the ordinary limit, and a font is
/// waited for by its own.
#[tokio::test]
async fn a_slow_printer_has_a_time_of_its_own_for_a_font() {
    let stub = StubPrinter::paused().await;
    let svc = Service::start("write_timeout_ms = 300").await;
    let text = json!({"kind": "text", "x_mm": 0, "y_mm": 0, "text": "a".repeat(3000)});
    let mut body = request(&stub.address(), "tspl", Value::Null);
    body.as_object_mut().unwrap().remove("font");
    body["label"] = json!({"width_mm": 58, "height_mm": 40, "items": vec![text; 100]});
    let (code, a) = post(&svc, "/v2/label", &body).await;
    let said = (code, a["reason_code"].as_str());
    assert_eq!(said, (502, Some("device_timeout")), "{a}");
    let text = a["reason_text"].as_str().unwrap();
    assert!(text.contains("within 300 ms"), "{text}");

    let mut file = vec![7; 300_000];
    file[..4].copy_from_slice(&TRUETYPE[..4]);
    let body = request(&stub.address(), "tspl", load(&file));
    let later = async {
        tokio::time::sleep(Duration::from_millis(900)).await;
        assert_eq!(stub.connections(), 2);
        stub.release();
    };
    let ((code, a), ()) = tokio::join!(post(&svc, "/v2/label/font", &body), later);
    assert_eq!((code, &a["outcome"]), (200, &json!("printed")), "{a}");
    stub.wait_jobs(2, SOON).await;
    let whole = [&b"DOWNLOAD F,\"SANS.TTF\",300000,"[..], &file].concat();
    assert!(stub.jobs_as_they_came()[1] == whole);
}

/// The caller's wait is bounded as for every job: the same request, sent again, tells the end.
#[tokio::test]
async fn a_font_is_not_waited_for_longer_than_any_job() {
    let stub = StubPrinter::paused().await;
    let svc = Service::start("max_wait_ms = 200").await;
    let mut file = vec![7; 300_000];
    file[..4].copy_from_slice(&TRUETYPE[..4]);
    let mut body = request(&stub.address(), "tspl", load(&file));
    body["wait_ms"] = json!(60_000);
    body["job_id"] = json!("font-1");
    let (code, a) = post(&svc, "/v2/label/font", &body).await;
    let said = (code, a["outcome"].as_str());
    assert_eq!(said, (202, Some("accepted_not_finished")), "{a}");
    stub.release();
    assert_eq!(stub.wait_jobs(1, SOON).await.len(), 1);
    let (code, a) = post(&svc, "/v2/label/font", &body).await;
    let said = (code, a["outcome"].as_str(), a["duplicate"].as_bool());
    assert_eq!(said, (200, Some("printed"), Some(true)), "{a}");
    assert_eq!(stub.connections(), 1);
}

/// These two routes take a file, and the others what they took before.
#[tokio::test]
async fn the_longest_font_is_taken_and_a_longer_one_is_not() {
    let stub = StubPrinter::recording().await;
    let svc = Service::start("").await;
    let mut file = vec![7; MAX_FONT_BYTES];
    file[..4].copy_from_slice(&TRUETYPE[..4]);
    let body = request(&stub.address(), "zpl", load(&file));
    let (code, a) = post(&svc, "/v2/label/font", &body).await;
    assert_eq!((code, &a["outcome"]), (200, &json!("printed")), "{a}");
    let jobs = stub.wait_jobs(1, SOON).await;
    let head = b"~DYE:SANS.TTF,B,T,4194304,,";
    assert!(jobs[0] == [&head[..], &file].concat());

    file.push(7);
    let body = request(&stub.address(), "zpl", load(&file));
    let part = "font.data has 4194305 bytes, more than 4194304";
    refused(&svc, &body, 400, "bad_request", part).await;

    // The body itself: as long as it may be, and a byte more.
    let too_long = json!([400, "bad_request"]);
    let small = request(&stub.address(), "zpl", load(TRUETYPE)).to_string();
    for route in ["/v2/label/font", "/v2/label/font/preview"] {
        let mut body = small.clone();
        body += &" ".repeat(MAX_FONT_BODY_BYTES - body.len());
        assert_eq!(svc.post_raw(route, &body).await.0, 200, "{route}");
        body.push(' ');
        let (code, a) = svc.post_raw(route, &body).await;
        assert_eq!(json!([code, a["reason_code"]]), too_long, "{a}");
    }
    let longer = small + &" ".repeat(2 * 1024 * 1024);
    for route in ["/v2/label", "/v2/label/preview", "/v2/raw", "/v2/print"] {
        let (code, a) = svc.post_raw(route, &longer).await;
        assert_eq!(json!([code, a["reason_code"]]), too_long, "{a}");
        let text = a["reason_text"].as_str().unwrap();
        assert!(text.contains("limit"), "{route}: {text}");
    }
}
