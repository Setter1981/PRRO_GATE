//! The printers' state: the list, the fresh look's three states, the test sheet route.

mod support;

use std::time::{Duration, Instant};

use support::{file, refusing_address, tcp, Service, StubPrinter, Unanswering};

#[tokio::test]
async fn the_list_shows_every_printer_with_its_capabilities_before_any_look() {
    let dir = tempfile::tempdir().unwrap();
    let toml = format!(
        "{}{}",
        tcp(
            "front",
            "192.0.2.10:9100",
            "base = \"80mm\"\ncode_page = \"cp1251\"\ndrawer = true"
        ),
        file("archive", dir.path(), "")
    );
    let svc = Service::start(&toml).await;
    let (code, v) = svc.get("/v1/printers").await;
    assert_eq!(code, 200);
    assert_eq!(v["schema_version"], 1);
    let names: Vec<&str> = v["printers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["front", "archive"]);
    let front = &v["printers"][0];
    assert_eq!(front["method"], "escpos_tcp");
    assert_eq!(front["state"], "unknown");
    assert_eq!(front["queued"], 0);
    assert_eq!(
        front["capabilities"],
        serde_json::json!({"base": "80mm", "chars_per_line": 48, "code_page": "cp1251",
                           "code_page_number": 46, "cut": "partial", "qr": "native", "drawer": true})
    );
    assert!(front.get("last_error").is_none());
    assert_eq!(v["printers"][1]["method"], "file");
}

#[tokio::test]
async fn a_fresh_look_tells_ready_unreachable_and_unknown() {
    let stub = StubPrinter::recording().await;
    let silent = Unanswering::new().await;
    let nobody = refusing_address();
    let toml = format!(
        "{}{}{}",
        tcp("up", &stub.address(), ""),
        tcp("down", &nobody, ""),
        tcp("silent", &silent.address(), "")
    );
    let svc = Service::start(&toml).await;

    let (code, v) = svc.get("/v1/printers/up/status?wait_ms=2000").await;
    assert_eq!(code, 200);
    assert_eq!(v["state"], "ready", "{v}");
    assert_eq!(v["name"], "up");
    assert_eq!(v["schema_version"], 1);

    // Windows answers a connect to a closed local port only after retrying for about two
    // seconds; the wait leaves room for that.
    let (_, v) = svc.get("/v1/printers/down/status?wait_ms=5000").await;
    assert_eq!(v["state"], "unreachable", "{v}");
    assert!(v["last_error"]
        .as_str()
        .unwrap()
        .starts_with("device_connect"));

    let t = Instant::now();
    let (_, v) = svc.get("/v1/printers/silent/status?wait_ms=300").await;
    assert_eq!(v["state"], "unknown", "{v}");
    assert!(t.elapsed() < Duration::from_secs(3), "{:?}", t.elapsed());

    // The list keeps what the looks found.
    assert_eq!(svc.printer_state("up").await["state"], "ready");
    assert_eq!(svc.printer_state("down").await["state"], "unreachable");
    assert_eq!(svc.printer_state("silent").await["state"], "unknown");
}

#[tokio::test]
async fn a_folder_printer_is_ready_when_the_folder_can_be_written() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing");
    let toml = format!(
        "{}{}",
        file("here", dir.path(), ""),
        file("gone", &missing, "")
    );
    let svc = Service::start(&toml).await;
    let (_, v) = svc.get("/v1/printers/here/status").await;
    assert_eq!(v["state"], "ready", "{v}");
    let (_, v) = svc.get("/v1/printers/gone/status").await;
    assert_eq!(v["state"], "unreachable", "{v}");
    // The look leaves nothing behind.
    assert!(std::fs::read_dir(dir.path())
        .unwrap()
        .all(|e| e.unwrap().file_name() == "missing"));
}

#[tokio::test]
async fn the_status_of_an_unknown_printer_is_an_error_answer() {
    let dir = tempfile::tempdir().unwrap();
    let svc = Service::start(&file("front", dir.path(), "")).await;
    let (code, v) = svc.get("/v1/printers/back/status").await;
    assert_eq!(code, 404);
    assert_eq!(v["reason_code"], "unknown_printer");
    assert_eq!(v["schema_version"], 1);
    let (code, v) = svc.get("/v1/printers/front/status?wait_ms=soon").await;
    assert_eq!(code, 400);
    assert_eq!(v["reason_code"], "bad_request");
}

#[tokio::test]
async fn the_test_sheet_route_prints_the_sheet_in_the_printers_code_page() {
    let dir = tempfile::tempdir().unwrap();
    let toml = file(
        "front",
        dir.path(),
        "base = \"80mm\"\ncode_page = \"cp1251\"",
    );
    let svc = Service::start(&toml).await;
    let (code, a) = svc.post("/v1/printers/front/test?wait_ms=5000").await;
    assert_eq!(code, 200, "{a}");
    assert_eq!(a["outcome"], "printed");
    let files: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].extension().unwrap(), "prn");
    let bytes = std::fs::read(&files[0]).unwrap();
    let ruler = print_service::render::ruler_units(48);
    assert!(bytes.windows(48).any(|w| w == ruler.as_bytes()));
    // г ґ д, е є ж, и і ї й — the small Ukrainian letters in windows-1251.
    for part in [[0xE3, 0xB4, 0xE4], [0xE5, 0xBA, 0xE6], [0xE8, 0xB3, 0xBF]] {
        assert!(bytes.windows(3).any(|w| w == part), "{part:02X?}");
    }
    let (code, a) = svc.post("/v1/printers/back/test").await;
    assert_eq!(code, 404);
    assert_eq!(a["reason_code"], "unknown_printer");
}
