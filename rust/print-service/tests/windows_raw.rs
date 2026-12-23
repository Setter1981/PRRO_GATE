//! `windows_raw` through a real Windows print queue, no hardware: the Windows leg of
//! `.github/workflows/print-service.yml` creates two printers with the built-in
//! "Generic / Text Only" driver on Standard TCP/IP ports (protocol RAW) and names them here:
//!
//! * `PRINT_SERVICE_TEST_PRINTER`, its port to `127.0.0.1:PRINT_SERVICE_TEST_PORT` — this test
//!   listens on that port and receives what Windows sends to the printer;
//! * `PRINT_SERVICE_TEST_HELD_PRINTER`, its port to one nothing listens on — its jobs stay in its
//!   queue, where their document names can be read back.
//!
//! Without the variables these tests FAIL when `CI` is set (never a silent skip) and are skipped
//! with a printed line otherwise. The tests that listen on the port take [`PORT`] first, so the
//! tests may run at once.
#![cfg(windows)]

mod support;

use std::time::Duration;

use print_contract::{Base, Item};
use print_service::caps::{Capabilities, Overrides};
use print_service::render::render;
use serde_json::{json, Value};
use support::{job, windows, Service};
use tokio::io::AsyncReadExt;

/// One test at a time listens behind the test printer's port.
static PORT: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Listen on the test printer's port. A test before may have left the port's last connection
/// lingering a while (Windows then refuses a plain bind: "only one usage of each socket
/// address"): the address is taken for reuse, and tried again for a minute.
async fn listen(port: u16) -> tokio::net::TcpListener {
    let addr: std::net::SocketAddr = ([127, 0, 0, 1], port).into();
    let until = std::time::Instant::now() + Duration::from_secs(60);
    loop {
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.set_reuseaddr(true).unwrap();
        match socket.bind(addr) {
            Ok(()) => {
                return socket
                    .listen(16)
                    .expect("listening on the test printer's port")
            }
            Err(e) if std::time::Instant::now() < until => {
                eprintln!("the test printer's port is not free yet ({e}); trying again");
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            Err(e) => panic!("the test printer's port is free for the test to listen on: {e}"),
        }
    }
}

/// Listen on the test printer's port and receive the next job Windows sends there.
async fn receive_one(port: u16) -> tokio::task::JoinHandle<Vec<u8>> {
    let listener = listen(port).await;
    tokio::spawn(async move {
        let (mut conn, _) = tokio::time::timeout(Duration::from_secs(60), listener.accept())
            .await
            .expect("Windows connected to the test printer's port")
            .unwrap();
        let mut got = Vec::new();
        tokio::time::timeout(Duration::from_secs(60), conn.read_to_end(&mut got))
            .await
            .expect("Windows ended the job's connection")
            .unwrap();
        got
    })
}

struct TestPrinters {
    printer: String,
    port: u16,
    held: String,
}

fn test_printers() -> Option<TestPrinters> {
    let var = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
    let names = (
        var("PRINT_SERVICE_TEST_PRINTER"),
        var("PRINT_SERVICE_TEST_PORT"),
        var("PRINT_SERVICE_TEST_HELD_PRINTER"),
    );
    match names {
        (Some(printer), Some(port), Some(held)) => Some(TestPrinters {
            printer,
            port: port
                .trim()
                .parse()
                .expect("PRINT_SERVICE_TEST_PORT is a port number"),
            held,
        }),
        _ if std::env::var_os("CI").is_some() => panic!(
            "PRINT_SERVICE_TEST_PRINTER, PRINT_SERVICE_TEST_PORT and \
             PRINT_SERVICE_TEST_HELD_PRINTER must be set on CI: the workflow creates the test \
             printers (print-service.yml)"
        ),
        _ => {
            eprintln!(
                "skipped: no test printers (set PRINT_SERVICE_TEST_PRINTER, \
                 PRINT_SERVICE_TEST_PORT and PRINT_SERVICE_TEST_HELD_PRINTER; \
                 .github/workflows/print-service.yml shows how to create them)"
            );
            None
        }
    }
}

fn hex(s: &str) -> Vec<u8> {
    s.split_whitespace()
        .map(|b| u8::from_str_radix(b, 16).unwrap())
        .collect()
}

/// The fixed job of the golden tests (`tests/render_bytes.rs`), as a caller sends it.
fn fixed_job() -> Value {
    json!([
        {"kind": "text", "text": "Чек", "align": "center", "bold": true, "size": "double"},
        {"kind": "text", "text": "Хліб"},
        {"kind": "rule", "ch": "="},
        {"kind": "pair", "left": "Хліб", "right": "25.00"},
        {"kind": "qr", "data": "1"},
        {"kind": "feed", "lines": 2},
        {"kind": "cut"},
        {"kind": "drawer"}
    ])
}

/// The golden bytes of that job on an 80 mm cp1251 printer with a drawer
/// (`golden_bytes_80mm_cp1251_with_cutter_and_drawer`).
fn golden_80mm() -> Vec<u8> {
    let mut want = hex("1B 40 1B 74 2E");
    want.extend(hex("1B 61 01 1B 21 38 D7 E5 EA 0A"));
    want.extend(hex("1B 61 00 1B 21 00 D5 EB B3 E1 0A"));
    want.extend(hex("1B 61 00 1B 21 00"));
    want.extend([0x3D; 48]);
    want.extend(hex("0A"));
    want.extend(hex("1B 61 00 1B 21 00 D5 EB B3 E1"));
    want.extend([0x20; 39]);
    want.extend(b"25.00\n");
    want.extend(hex("1B 61 01 \
         1D 28 6B 04 00 31 41 32 00 \
         1D 28 6B 03 00 31 43 06 \
         1D 28 6B 03 00 31 45 31 \
         1D 28 6B 04 00 31 50 30 31 \
         1D 28 6B 03 00 31 51 30 \
         1B 61 00"));
    want.extend(hex("1B 64 02"));
    want.extend(hex("1D 56 42 00"));
    want.extend(hex("1B 70 00 50 00"));
    want
}

const PRINTER_80MM: &str = "base = \"80mm\"\ncode_page = \"cp1251\"\ndrawer = true";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_job_reaches_the_windows_printers_port_byte_for_byte() {
    let Some(p) = test_printers() else { return };
    let _port = PORT.lock().await;
    let receiver = receive_one(p.port).await;
    let toml = format!(
        "max_wait_ms = 30000\nwrite_timeout_ms = 30000\n{}",
        windows("front", &p.printer, PRINTER_80MM)
    );
    let svc = Service::start(&toml).await;
    let mut body = job("front", "wait", fixed_job());
    body["wait_ms"] = json!(30000);
    body["job_id"] = json!(format!("ps-ci-bytes-{}", std::process::id()));
    let (code, a) = svc.print(body).await;
    let got = match receiver.await {
        Ok(got) => got,
        Err(e) => panic!("nothing reached the port ({e}); the service answered {a}"),
    };
    assert_eq!(got, golden_80mm(), "the bytes at the port; the answer: {a}");
    // Gone from the Windows queue within the wait: printed.
    assert_eq!(code, 200, "{a}");
    assert_eq!(a["outcome"], "printed", "{a}");
    assert_eq!(svc.printer_state("front").await["state"], "ready");
}

/// A job of several of the hand-over's pieces (`WritePrinter` is given at most 64 KiB a call):
/// every byte reaches the port, in order.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_job_longer_than_one_write_reaches_the_port_whole() {
    let Some(p) = test_printers() else { return };
    let _port = PORT.lock().await;
    let receiver = receive_one(p.port).await;
    let toml = format!(
        "max_wait_ms = 30000\nwrite_timeout_ms = 30000\n{}",
        windows("front", &p.printer, "base = \"80mm\"")
    );
    let svc = Service::start(&toml).await;
    let items = support::big_items(300_000);
    let want = render(
        &serde_json::from_value::<Vec<Item>>(items.clone()).unwrap(),
        &Capabilities::build(Base::Mm80, &Overrides::default()).unwrap(),
    )
    .unwrap()
    .bytes;
    assert!(want.len() > 4 * 64 * 1024, "{} bytes", want.len());
    let mut body = job("front", "wait", items);
    body["wait_ms"] = json!(30000);
    body["job_id"] = json!(format!("ps-ci-long-{}", std::process::id()));
    let (code, a) = svc.print(body).await;
    let got = match receiver.await {
        Ok(got) => got,
        Err(e) => panic!("nothing reached the port ({e}); the service answered {a}"),
    };
    assert_eq!(got.len(), want.len(), "bytes at the port; the answer: {a}");
    assert!(got == want, "the bytes at the port differ; the answer: {a}");
    assert_eq!(code, 200, "{a}");
}

/// Windows' own default printer for the user the tests run as (`Win32_Printer.Default`).
fn windows_default_printer() -> Option<String> {
    let out = std::process::Command::new("powershell")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "(Get-CimInstance -ClassName Win32_Printer | Where-Object { $_.Default }).Name",
        ])
        .output()
        .expect("powershell runs");
    let name = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!name.is_empty()).then_some(name)
}

/// Make `printer` Windows' default printer for the user the tests run as.
fn set_windows_default_printer(printer: &str) {
    let script = format!(
        "Get-CimInstance -ClassName Win32_Printer -Filter \"Name='{}'\" | Invoke-CimMethod -MethodName SetDefaultPrinter | Out-Null",
        printer.replace('\'', "''")
    );
    let out = std::process::Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .output()
        .expect("powershell runs");
    assert!(
        out.status.success(),
        "SetDefaultPrinter failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_system_printer_list_marks_the_systems_default_printer_and_no_other() {
    let Some(p) = test_printers() else { return };
    // The runner may have no default printer: then the held test printer is made the default
    // (the tests' own computer; the service itself never changes it).
    let default = match windows_default_printer() {
        Some(d) => d,
        None => {
            set_windows_default_printer(&p.held);
            windows_default_printer().expect("a default printer once one was set")
        }
    };
    let svc = Service::start(&windows("front", "@default", "")).await;
    // An `@default` entry is that same printer.
    let (_, st) = svc.get("/v1/printers/front/status?wait_ms=10000").await;
    assert_eq!(st["system_printer"], default.as_str(), "{st}");
    let (code, v) = svc.get("/v1/system/printers?wait_ms=10000").await;
    assert_eq!(code, 200, "{v}");
    let marked: Vec<&str> = v["printers"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["default"] == true)
        .map(|e| e["name"].as_str().unwrap())
        .collect();
    assert_eq!(marked, [default.as_str()], "{v}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unknown_windows_printer_is_device_connect() {
    let name = format!("print-service no such printer {}", std::process::id());
    let svc = Service::start(&windows("front", &name, "")).await;
    let (code, a) = svc
        .print(job("front", "wait", json!([{"kind": "text", "text": "x"}])))
        .await;
    assert_eq!(code, 502, "{a}");
    assert_eq!(a["outcome"], "failed", "{a}");
    assert_eq!(a["reason_code"], "device_connect", "{a}");
    let t = a["reason_text"].as_str().unwrap();
    assert!(t.contains("OpenPrinterW failed (Windows error "), "{t}");
    let (_, v) = svc.get("/v1/printers/front/status?wait_ms=5000").await;
    assert_eq!(v["state"], "unreachable", "{v}");
    assert!(
        v["last_error"]
            .as_str()
            .unwrap()
            .starts_with("device_connect: "),
        "{v}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_windows_test_printer_is_ready() {
    let Some(p) = test_printers() else { return };
    let svc = Service::start(&windows("front", &p.printer, PRINTER_80MM)).await;
    let (code, v) = svc.get("/v1/printers/front/status?wait_ms=5000").await;
    assert_eq!(code, 200, "{v}");
    assert_eq!(v["state"], "ready", "{v}");
    assert_eq!(v["method"], "windows_raw", "{v}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_system_printer_list_names_the_windows_test_printers() {
    let Some(p) = test_printers() else { return };
    let svc = Service::start(&windows("front", &p.printer, "")).await;
    let (code, v) = svc.get("/v1/system/printers?wait_ms=10000").await;
    assert_eq!(code, 200, "{v}");
    assert_eq!(v["supported"], true, "{v}");
    for name in [&p.printer, &p.held] {
        let entry = v["printers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["name"] == name.as_str())
            .unwrap_or_else(|| panic!("{name} is not in {v}"));
        assert_eq!(entry["driver"], "Generic / Text Only", "{entry}");
        assert!(!entry["port"].as_str().unwrap().is_empty(), "{entry}");
        assert!(entry["default"].is_boolean(), "{entry}");
    }
}

/// The document names of the jobs in a Windows printer's queue, read by Windows' own
/// `Get-PrintJob` (not by the service).
fn queue_documents(printer: &str) -> Vec<String> {
    let script = format!(
        "Get-PrintJob -PrinterName '{}' | ForEach-Object {{ $_.DocumentName }}",
        printer.replace('\'', "''")
    );
    let out = std::process::Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .output()
        .expect("powershell runs");
    assert!(
        out.status.success(),
        "Get-PrintJob failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_job_waits_in_the_windows_queue_under_its_job_id_and_is_not_finished() {
    let Some(p) = test_printers() else { return };
    let svc = Service::start(&windows("held", &p.held, PRINTER_80MM)).await;
    let job_id = format!("ps-ci-held-{}", std::process::id());
    let mut body = job("held", "wait", json!([{"kind": "text", "text": "held"}]));
    body["wait_ms"] = json!(2000);
    body["job_id"] = json!(job_id);
    let (code, a) = svc.print(body).await;
    // Nothing listens on the held printer's port: the job stays in its queue, never cancelled.
    eprintln!("the held job's answer: {a}");
    assert_eq!(code, 202, "{a}");
    assert_eq!(a["outcome"], "accepted_not_finished", "{a}");
    let documents = queue_documents(&p.held);
    assert!(
        documents.contains(&job_id),
        "{job_id} is not among the queue's documents {documents:?}"
    );
}
