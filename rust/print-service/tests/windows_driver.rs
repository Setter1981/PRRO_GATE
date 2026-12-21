//! `windows_driver` through a real Windows print queue, no hardware: the Windows leg of
//! `.github/workflows/print-service.yml` creates two printers with the built-in
//! "Generic / Text Only" driver (it takes the drawing and keeps only text, so nothing here sees
//! the page itself — `src/wingdi.rs` proves the drawing on pixels):
//!
//! * `PRINT_SERVICE_TEST_PRINTER` — only looked at here (`tests/windows_raw.rs` listens behind its
//!   port; a job left in its queue would reach that test);
//! * `PRINT_SERVICE_TEST_HELD_PRINTER`, its port to one nothing listens on — the jobs drawn here
//!   stay in its queue, where their document names and page counts can be read back.
//!
//! Without the variables these tests FAIL when `CI` is set (never a silent skip) and are skipped
//! with a printed line otherwise.
#![cfg(windows)]

mod support;

use serde_json::{json, Value};
use support::{job, Service};

struct TestPrinters {
    printer: String,
    held: String,
}

fn test_printers() -> Option<TestPrinters> {
    let var = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
    match (
        var("PRINT_SERVICE_TEST_PRINTER"),
        var("PRINT_SERVICE_TEST_HELD_PRINTER"),
    ) {
        (Some(printer), Some(held)) => Some(TestPrinters { printer, held }),
        _ if std::env::var_os("CI").is_some() => panic!(
            "PRINT_SERVICE_TEST_PRINTER and PRINT_SERVICE_TEST_HELD_PRINTER must be set on CI: \
             the workflow creates the test printers (print-service.yml)"
        ),
        _ => {
            eprintln!(
                "skipped: no test printers (set PRINT_SERVICE_TEST_PRINTER and \
                 PRINT_SERVICE_TEST_HELD_PRINTER; .github/workflows/print-service.yml shows how \
                 to create them)"
            );
            None
        }
    }
}

/// A `windows_driver` entry (58 mm: the widest cells on a driver whose page is a text grid).
fn driver(name: &str, printer: &str) -> String {
    format!(
        "max_wait_ms = 30000\nwrite_timeout_ms = 30000\n[[printer]]\nname = \"{name}\"\nmethod = \
         \"windows_driver\"\nprinter = '{printer}'\nbase = \"58mm\"\n"
    )
}

/// The jobs of a Windows printer's queue — (document name, total pages) — read by Windows' own
/// `Get-PrintJob` (not by the service).
fn queue_jobs(printer: &str) -> Vec<(String, u32)> {
    let script = format!(
        "Get-PrintJob -PrinterName '{}' | ForEach-Object {{ \"$($_.DocumentName)`t$($_.TotalPages)\" }}",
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
        .filter_map(|l| {
            let (doc, pages) = l.trim_end().rsplit_once('\t')?;
            Some((doc.trim().to_string(), pages.trim().parse().unwrap_or(0)))
        })
        .collect()
}

fn lines(n: usize) -> Value {
    Value::Array(
        (0..n)
            .map(|i| json!({"kind": "text", "text": format!("рядок {i}: Хліб житній 25.00")}))
            .collect(),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_test_printers_driver_is_asked_and_its_state_shows_the_page_and_the_font() {
    let Some(p) = test_printers() else { return };
    let svc = Service::start(&driver("front", &p.printer)).await;
    let (code, v) = svc.get("/v1/printers/front/status?wait_ms=20000").await;
    eprintln!("the test printer's state: {v}");
    assert_eq!(code, 200, "{v}");
    assert_eq!(v["state"], "ready", "{v}");
    assert_eq!(v["method"], "windows_driver", "{v}");
    assert_eq!(v["capabilities"]["code_page"], "unicode", "{v}");
    let page = &v["page"];
    for key in [
        "printable_width_px",
        "printable_height_px",
        "dpi_x",
        "dpi_y",
    ] {
        assert!(page[key].as_u64().unwrap_or(0) > 0, "{key}: {v}");
    }
    assert!(page["cell_width_px"].as_u64().unwrap_or(0) >= 4, "{v}");
    assert!(!page["font"].as_str().unwrap_or("").is_empty(), "{v}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_drawn_job_waits_in_the_held_queue_under_its_job_id_with_its_pages_and_is_not_finished() {
    let Some(p) = test_printers() else { return };
    let svc = Service::start(&driver("held", &p.held)).await;
    for (n, what) in [(3usize, "short"), (300, "long")] {
        let job_id = format!("ps-ci-drawn-{what}-{}", std::process::id());
        let mut body = job("held", "wait", lines(n));
        body["wait_ms"] = json!(3000);
        body["job_id"] = json!(job_id);
        let (code, a) = svc.print(body).await;
        eprintln!("the held {what} job's answer: {a}");
        // Nothing listens on the held printer's port: the job stays in its queue, never
        // cancelled.
        assert_eq!(code, 202, "{a}");
        assert_eq!(a["outcome"], "accepted_not_finished", "{a}");
        let pages = a["pages"].as_u64().unwrap_or(0) as u32;
        assert!(pages >= 1, "{a}");
        let jobs = queue_jobs(&p.held);
        eprintln!("the held queue: {jobs:?}");
        let Some(&(_, queue_pages)) = jobs.iter().find(|(d, _)| *d == job_id) else {
            panic!("{job_id} is not among the queue's documents {jobs:?}")
        };
        // The queue counts the pages of a spooled document itself: when it tells, it must
        // tell the plan's.
        if queue_pages > 0 {
            assert_eq!(queue_pages, pages, "the queue's pages and the answer's");
        } else {
            eprintln!("the queue does not count {job_id}'s pages (0)");
        }
        let (_, st) = svc.get("/v1/printers").await;
        eprintln!(
            "the held printer's state after the job: {}",
            st["printers"][0]
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_test_sheet_of_the_held_printer_reaches_its_queue() {
    let Some(p) = test_printers() else { return };
    let svc = Service::start(&driver("held", &p.held)).await;
    let (code, a) = svc.post("/v1/printers/held/test?wait_ms=20000").await;
    eprintln!("the held test sheet's answer: {a}");
    assert_eq!(code, 202, "{a}");
    assert_eq!(a["outcome"], "accepted_not_finished", "{a}");
    assert!(a["pages"].as_u64().unwrap_or(0) >= 1, "{a}");
    assert_eq!(a["skipped"][0]["kind"], "cut", "{a}");
}

/// A printer whose port asks for a file name (Windows' own "Microsoft Print to PDF", on
/// `PORTPROMPT:`) is refused, saying so — no dialog, nothing in its queue.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_printer_whose_port_asks_for_a_file_name_is_refused_not_printed_to() {
    let Some(p) = test_printers() else { return };
    let svc = Service::start(&driver("front", &p.printer)).await;
    let (_, list) = svc.get("/v1/system/printers?wait_ms=10000").await;
    let Some(pdf) = list["printers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["port"] == "PORTPROMPT:")
        .and_then(|e| e["name"].as_str())
        .map(String::from)
    else {
        eprintln!("no printer on PORTPROMPT: here ({list}); only tests/driver.rs shows it");
        return;
    };
    let svc = Service::start(&driver("pdf", &pdf)).await;
    let job_id = format!("ps-ci-prompt-{}", std::process::id());
    let mut body = job("pdf", "wait", json!([{"kind": "text", "text": "x"}]));
    body["job_id"] = json!(job_id);
    let (code, a) = svc.print(body).await;
    eprintln!("the job to {pdf:?}: {a}");
    assert_eq!(code, 502, "{a}");
    assert_eq!(a["reason_code"], "device_connect", "{a}");
    let t = a["reason_text"].as_str().unwrap();
    assert!(t.contains("PORTPROMPT: asks for a file name"), "{t}");
    let jobs = queue_jobs(&pdf);
    assert!(
        !jobs.iter().any(|(d, _)| *d == job_id),
        "{job_id} is in the queue of {pdf:?}: {jobs:?}"
    );
    let (_, v) = svc.get("/v1/printers/pdf/status?wait_ms=10000").await;
    assert_eq!(v["state"], "unreachable", "{v}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unknown_windows_printer_is_failed_with_the_spoolers_reason() {
    let name = format!("print-service no such printer {}", std::process::id());
    let svc = Service::start(&driver("front", &name)).await;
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
}
