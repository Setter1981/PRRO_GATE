//! The kinds of waiting, job ids, and printers that do not hold each other up.

mod support;

use std::time::{Duration, Instant};

use print_contract::{Base, Item};
use print_service::caps::{Capabilities, Overrides};
use print_service::render::render;
use serde_json::json;
use support::{big_items, job, refusing_address, tcp, Service, StubPrinter};

fn text(t: &str) -> serde_json::Value {
    json!({"kind": "text", "text": t})
}

/// The bytes the service sends for `items` on a default 58 mm printer.
fn bytes_58(items: serde_json::Value) -> Vec<u8> {
    let items: Vec<Item> = serde_json::from_value(items).unwrap();
    let caps = Capabilities::build(Base::Mm58, &Overrides::default()).unwrap();
    render(&items, &caps).unwrap().bytes
}

async fn until_connected(stub: &StubPrinter, n: usize) {
    for _ in 0..300 {
        if stub.connections() >= n {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the stub never got {n} connection(s)");
}

#[tokio::test]
async fn wait_answers_printed_when_the_device_took_the_bytes() {
    let stub = StubPrinter::recording().await;
    let svc = Service::start(&tcp("front", &stub.address(), "")).await;
    let items = json!([text("Hello"), {"kind": "rule"}]);
    let (code, a) = svc.print(job("front", "wait", items.clone())).await;
    assert_eq!(code, 200);
    assert_eq!(a["outcome"], "printed", "{a}");
    assert!(a["job_id"].as_str().unwrap().starts_with("ps-"));
    let jobs = stub.wait_jobs(1, Duration::from_secs(5)).await;
    assert_eq!(jobs, vec![bytes_58(items)]);
    let st = svc.printer_state("front").await;
    assert_eq!(st["state"], "ready");
    assert_eq!(st["queued"], 0);
    assert!(st["last_printed_at"].as_str().unwrap().ends_with('Z'));
}

#[tokio::test]
async fn wait_answers_failed_when_the_connection_is_refused() {
    let nobody = refusing_address();
    let svc = Service::start(&tcp("front", &nobody, "")).await;
    let (code, a) = svc.print(job("front", "wait", json!([text("x")]))).await;
    assert_eq!(code, 502);
    assert_eq!(a["outcome"], "failed");
    assert_eq!(a["reason_code"], "device_connect");
    let st = svc.printer_state("front").await;
    assert_eq!(st["state"], "unreachable");
    assert!(st["last_error"]
        .as_str()
        .unwrap()
        .starts_with("device_connect"));
    assert!(st["last_error_at"].is_string());
}

#[tokio::test]
async fn wait_answers_accepted_not_finished_when_the_wait_runs_out_and_the_job_prints_later() {
    let stub = StubPrinter::paused().await;
    let toml = format!(
        "write_timeout_ms = 30000\n{}",
        tcp("front", &stub.address(), "")
    );
    let svc = Service::start(&toml).await;
    let (_, a) = svc.print(job("front", "queue", big_items(400_000))).await;
    assert_eq!(a["outcome"], "queued");
    until_connected(&stub, 1).await;
    let items = json!([text("later")]);
    let mut body = job("front", "wait", items.clone());
    body["wait_ms"] = json!(300);
    body["job_id"] = json!("later-1");
    let t = Instant::now();
    let (code, a) = svc.print(body.clone()).await;
    assert!(t.elapsed() < Duration::from_secs(3));
    assert_eq!(code, 202);
    assert_eq!(a["outcome"], "accepted_not_finished");
    assert_eq!(a["job_id"], "later-1");
    // The job stays queued and is printed once the printer takes jobs again.
    stub.release();
    let jobs = stub.wait_jobs(2, Duration::from_secs(10)).await;
    assert_eq!(jobs.len(), 2);
    // The two connections finish reading in either order.
    assert!(jobs.contains(&bytes_58(items)));
    // Asked again with the same id: the first job's outcome as known now.
    let (code, a) = svc.print(body).await;
    assert_eq!(code, 200);
    assert_eq!(a["outcome"], "printed");
    assert_eq!(a["duplicate"], true);
}

#[tokio::test]
async fn queue_answers_queued_at_once_even_while_the_printer_is_busy() {
    let stub = StubPrinter::paused().await;
    let toml = format!(
        "write_timeout_ms = 30000\n{}",
        tcp("front", &stub.address(), "")
    );
    let svc = Service::start(&toml).await;
    let (_, a) = svc.print(job("front", "queue", big_items(400_000))).await;
    assert_eq!(a["outcome"], "queued");
    until_connected(&stub, 1).await;
    let t = Instant::now();
    let (code, a) = svc.print(job("front", "queue", json!([text("x")]))).await;
    assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
    assert_eq!(code, 200);
    assert_eq!(a["outcome"], "queued");
    assert_eq!(svc.printer_state("front").await["queued"], 2);
}

#[tokio::test]
async fn a_repeated_job_id_prints_once() {
    let stub = StubPrinter::recording().await;
    let svc = Service::start(&tcp("front", &stub.address(), "")).await;
    let mut body = job("front", "wait", json!([text("once")]));
    body["job_id"] = json!("order-1");
    let (_, first) = svc.print(body.clone()).await;
    assert_eq!(first["outcome"], "printed");
    assert!(first.get("duplicate").is_none());
    let (_, again) = svc.print(body.clone()).await;
    assert_eq!(again["outcome"], "printed");
    assert_eq!(again["duplicate"], true);
    body["mode"] = json!("queue");
    let (_, third) = svc.print(body).await;
    assert_eq!(third["outcome"], "printed");
    assert_eq!(third["duplicate"], true);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(stub.jobs().len(), 1);
    assert_eq!(stub.connections(), 1);
}

#[tokio::test]
async fn a_hung_printer_does_not_hold_up_another() {
    let hung = StubPrinter::paused().await;
    let good = StubPrinter::recording().await;
    let toml = format!(
        "write_timeout_ms = 30000\n{}{}",
        tcp("a", &hung.address(), ""),
        tcp("b", &good.address(), "")
    );
    let svc = Service::start(&toml).await;
    let (_, a) = svc.print(job("a", "queue", big_items(400_000))).await;
    assert_eq!(a["outcome"], "queued");
    until_connected(&hung, 1).await;
    let t = Instant::now();
    let (code, b) = svc.print(job("b", "wait", json!([text("b prints")]))).await;
    assert_eq!(code, 200);
    assert_eq!(b["outcome"], "printed");
    assert!(t.elapsed() < Duration::from_secs(3), "{:?}", t.elapsed());
    assert_eq!(good.jobs().len(), 1);
    // A is still busy with its job.
    assert_eq!(svc.printer_state("a").await["queued"], 1);
    assert!(hung.jobs().is_empty());
}

#[tokio::test]
async fn a_failed_job_is_not_retried_and_the_worker_goes_on() {
    let stub = StubPrinter::paused().await;
    let toml = format!(
        "write_timeout_ms = 300\n{}",
        tcp("front", &stub.address(), "")
    );
    let svc = Service::start(&toml).await;
    let (code, a) = svc.print(job("front", "wait", big_items(400_000))).await;
    assert_eq!(code, 502);
    assert_eq!(a["outcome"], "failed");
    assert_eq!(a["reason_code"], "device_timeout");
    assert_eq!(svc.printer_state("front").await["state"], "unknown");
    stub.release();
    let items = json!([text("next")]);
    let (_, a) = svc.print(job("front", "wait", items.clone())).await;
    assert_eq!(a["outcome"], "printed");
    let jobs = stub.wait_jobs(2, Duration::from_secs(5)).await;
    assert!(jobs.contains(&bytes_58(items)));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(stub.connections(), 2, "the failed job was sent again");
}

#[tokio::test]
async fn a_wait_is_clamped_to_the_services_maximum() {
    let stub = StubPrinter::paused().await;
    let toml = format!(
        "max_wait_ms = 300\nwrite_timeout_ms = 30000\n{}",
        tcp("front", &stub.address(), "")
    );
    let svc = Service::start(&toml).await;
    let (_, a) = svc.print(job("front", "queue", big_items(400_000))).await;
    assert_eq!(a["outcome"], "queued");
    until_connected(&stub, 1).await;
    for wait_ms in [json!(60_000), serde_json::Value::Null] {
        let mut body = job("front", "wait", json!([text("x")]));
        if !wait_ms.is_null() {
            body["wait_ms"] = wait_ms;
        }
        let t = Instant::now();
        let (_, a) = svc.print(body).await;
        assert_eq!(a["outcome"], "accepted_not_finished");
        assert!(t.elapsed() < Duration::from_secs(3), "{:?}", t.elapsed());
    }
}
