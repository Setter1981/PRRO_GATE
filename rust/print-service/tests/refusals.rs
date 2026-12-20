//! Every refusal of a print request, through the route, and the skipped device niceties.

mod support;

use std::time::Duration;

use serde_json::json;
use support::{big_items, file, job, tcp, Service, StubPrinter};

fn text(t: &str) -> serde_json::Value {
    json!({"kind": "text", "text": t})
}

#[tokio::test]
async fn an_unknown_printer_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let svc = Service::start(&file("front", dir.path(), "")).await;
    let (code, a) = svc.print(job("back", "wait", json!([text("x")]))).await;
    assert_eq!(code, 404);
    assert_eq!(a["outcome"], "refused");
    assert_eq!(a["reason_code"], "unknown_printer");
    assert_eq!(a["schema_version"], 1);
    assert!(std::fs::read_dir(dir.path()).unwrap().next().is_none());
}

#[tokio::test]
async fn an_unknown_item_kind_is_refused_by_name_and_index() {
    let dir = tempfile::tempdir().unwrap();
    let svc = Service::start(&file("front", dir.path(), "")).await;
    let items = json!([text("x"), {"kind": "barcode", "data": "123"}]);
    let (code, a) = svc.print(job("front", "queue", items)).await;
    assert_eq!(code, 400);
    assert_eq!(a["reason_code"], "unknown_item");
    assert_eq!(a["item_index"], 1);
    assert!(
        a["reason_text"].as_str().unwrap().contains("\"barcode\""),
        "{a}"
    );
    // An item with an unknown field is refused too, never half-understood.
    let items = json!([text("x"), {"kind": "text", "text": "y", "underline": true}]);
    let (_, a) = svc.print(job("front", "queue", items)).await;
    assert_eq!(a["reason_code"], "bad_item");
    assert_eq!(a["item_index"], 1);
    assert!(
        a["reason_text"].as_str().unwrap().contains("underline"),
        "{a}"
    );
}

#[tokio::test]
async fn a_character_outside_the_code_page_is_refused_naming_item_and_character() {
    let dir = tempfile::tempdir().unwrap();
    // cp866 (the base's default) has no Ukrainian і.
    let svc = Service::start(&file("front", dir.path(), "")).await;
    let items = json!([text("Хлеб"), {"kind": "pair", "left": "Хліб", "right": "25.00"}]);
    let (code, a) = svc.print(job("front", "wait", items)).await;
    assert_eq!(code, 400);
    assert_eq!(a["reason_code"], "char_not_in_code_page");
    assert_eq!(a["item_index"], 1);
    assert_eq!(a["character"], "і");
    assert!(a["reason_text"].as_str().unwrap().contains("U+0456"), "{a}");
    assert!(std::fs::read_dir(dir.path()).unwrap().next().is_none());
}

#[tokio::test]
async fn a_qr_on_a_printer_without_qr_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let svc = Service::start(&file("front", dir.path(), "qr = \"none\"")).await;
    let items = json!([text("x"), {"kind": "qr", "data": "https://example.com/1"}]);
    let (code, a) = svc.print(job("front", "queue", items)).await;
    assert_eq!(code, 400);
    assert_eq!(a["reason_code"], "qr_not_supported");
    assert_eq!(a["item_index"], 1);
}

#[tokio::test]
async fn a_full_queue_is_refused_and_a_repeat_of_an_accepted_job_is_not() {
    let stub = StubPrinter::paused().await;
    let toml = format!(
        "queue_len = 1\nwrite_timeout_ms = 30000\n{}",
        tcp("front", &stub.address(), "")
    );
    let svc = Service::start(&toml).await;
    let (_, a) = svc.print(job("front", "queue", big_items(400_000))).await;
    assert_eq!(a["outcome"], "queued");
    // The worker has the first job in hand (connected, blocked on the stub).
    for _ in 0..200 {
        if stub.connections() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(stub.connections(), 1);
    let mut second = job("front", "queue", json!([text("second")]));
    second["job_id"] = json!("second");
    let (_, a) = svc.print(second.clone()).await;
    assert_eq!(a["outcome"], "queued");
    let (code, a) = svc
        .print(job("front", "queue", json!([text("third")])))
        .await;
    assert_eq!(code, 503);
    assert_eq!(a["reason_code"], "queue_full");
    let (code, a) = svc.print(second).await;
    assert_eq!(code, 200);
    assert_eq!(a["outcome"], "queued");
    assert_eq!(a["duplicate"], true);
    assert_eq!(svc.printer_state("front").await["queued"], 2);
}

#[tokio::test]
async fn an_inline_printer_is_refused_while_the_switch_is_off() {
    let stub = StubPrinter::recording().await;
    let dir = tempfile::tempdir().unwrap();
    let svc = Service::start(&file("front", dir.path(), "")).await;
    let body = json!({
        "schema_version": 1,
        "printer": {"method": "escpos_tcp", "address": stub.address(), "base": "58mm"},
        "mode": "wait",
        "items": [text("x")]
    });
    let (code, a) = svc.print(body).await;
    assert_eq!(code, 403);
    assert_eq!(a["reason_code"], "inline_printer_off");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(stub.connections(), 0);
}

#[tokio::test]
async fn an_inline_printer_prints_when_the_switch_is_on() {
    let stub = StubPrinter::recording().await;
    let svc = Service::start("allow_inline_printer = true\n").await;
    let body = json!({
        "schema_version": 1,
        "printer": {"method": "escpos_tcp", "address": stub.address(), "base": "80mm", "code_page": "cp1251"},
        "mode": "wait",
        "items": [text("Хліб")]
    });
    let (code, a) = svc.print(body).await;
    assert_eq!((code, &a["outcome"]), (200, &json!("printed")), "{a}");
    let jobs = stub.wait_jobs(1, Duration::from_secs(5)).await;
    assert!(jobs[0].windows(4).any(|w| w == [0xD5, 0xEB, 0xB3, 0xE1]));
    let name = format!("inline:{}", stub.address());
    assert_eq!(svc.printer_state(&name).await["state"], "ready");
    // Only escpos_tcp may be described.
    let body = json!({
        "schema_version": 1,
        "printer": {"method": "file", "address": "x:1", "base": "80mm"},
        "mode": "wait",
        "items": [text("x")]
    });
    let (_, a) = svc.print(body).await;
    assert_eq!(a["reason_code"], "bad_printer");
}

#[tokio::test]
async fn a_windows_printer_cannot_be_described_in_a_request() {
    let svc = Service::start("allow_inline_printer = true\n").await;
    for method in ["windows_raw", "windows_driver"] {
        let body = json!({
            "schema_version": 1,
            "printer": {"method": method, "address": "127.0.0.1:9", "base": "80mm"},
            "mode": "wait",
            "wait_ms": 2000,
            "items": [text("x")]
        });
        let (code, a) = svc.print(body).await;
        assert_eq!(code, 400, "{method}: {a}");
        assert_eq!(a["outcome"], "refused", "{method}: {a}");
        assert_eq!(a["reason_code"], "bad_printer", "{method}: {a}");
        assert!(
            a["reason_text"]
                .as_str()
                .unwrap()
                .contains("only method \"escpos_tcp\""),
            "{method}: {a}"
        );
    }
    // Nothing was set up for them.
    let (_, v) = svc.get("/v1/printers").await;
    assert_eq!(v["printers"], json!([]), "{v}");
}

#[tokio::test]
async fn a_wrong_schema_version_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let svc = Service::start(&file("front", dir.path(), "")).await;
    for v in [json!(2), json!("1"), json!(0)] {
        let mut body = job("front", "wait", json!([text("x")]));
        body["schema_version"] = v.clone();
        let (code, a) = svc.print(body).await;
        assert_eq!(code, 400, "{v}");
        assert_eq!(a["reason_code"], "bad_schema_version", "{v}");
    }
    let mut body = job("front", "wait", json!([text("x")]));
    body.as_object_mut().unwrap().remove("schema_version");
    let (_, a) = svc.print(body).await;
    assert_eq!(a["reason_code"], "bad_schema_version");
    assert!(std::fs::read_dir(dir.path()).unwrap().next().is_none());
}

#[tokio::test]
async fn a_body_that_is_not_the_contract_is_a_bad_request() {
    let dir = tempfile::tempdir().unwrap();
    let svc = Service::start(&file("front", dir.path(), "")).await;
    let (code, a) = svc.post_raw("/v1/print", "{not json").await;
    assert_eq!((code, &a["reason_code"]), (400, &json!("bad_request")));
    let mut body = job("front", "later", json!([text("x")]));
    body["job_id"] = json!("j-7");
    let (_, a) = svc.print(body).await;
    assert_eq!(a["reason_code"], "bad_request");
    assert_eq!(a["job_id"], "j-7");
    let (_, a) = svc.print(job("front", "wait", json!([]))).await;
    assert_eq!(a["reason_code"], "bad_request");
}

#[tokio::test]
async fn cut_and_drawer_on_a_printer_without_them_are_skipped_and_reported() {
    let dir = tempfile::tempdir().unwrap();
    // The 58 mm base has no cutter and no drawer.
    let svc = Service::start(&file("front", dir.path(), "")).await;
    let items = json!([text("x"), {"kind": "cut"}, {"kind": "drawer"}]);
    let (code, a) = svc.print(job("front", "wait", items)).await;
    assert_eq!(code, 200);
    assert_eq!(a["outcome"], "printed");
    assert_eq!(
        a["skipped"],
        json!([{"index": 1, "kind": "cut"}, {"index": 2, "kind": "drawer"}])
    );
    let files: Vec<_> = std::fs::read_dir(dir.path()).unwrap().collect();
    assert_eq!(files.len(), 1);
    let bytes = std::fs::read(files[0].as_ref().unwrap().path()).unwrap();
    assert!(!bytes.windows(2).any(|w| w == [0x1D, 0x56]));
    assert!(!bytes.windows(2).any(|w| w == [0x1B, 0x70]));
}
