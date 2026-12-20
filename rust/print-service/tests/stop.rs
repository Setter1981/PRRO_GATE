//! The graceful stop: nothing new is accepted, the job in hand is finished within a bounded
//! time, what is still queued is dropped.

mod support;

use std::time::{Duration, Instant};

use serde_json::json;
use support::{big_items, job, tcp, Service, StubPrinter};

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
async fn a_stop_finishes_the_job_in_hand_drops_the_queue_and_accepts_nothing_new() {
    let stub = StubPrinter::paused().await;
    let toml = format!(
        "write_timeout_ms = 30000\nstop_grace_ms = 10000\n{}",
        tcp("front", &stub.address(), "")
    );
    let mut svc = Service::start(&toml).await;
    let big = big_items(400_000);
    let (_, a) = svc.print(job("front", "queue", big.clone())).await;
    assert_eq!(a["outcome"], "queued");
    until_connected(&stub, 1).await;
    let (_, a) = svc
        .print(job(
            "front",
            "queue",
            json!([{"kind": "text", "text": "queued"}]),
        ))
        .await;
    assert_eq!(a["outcome"], "queued");

    let base = svc.base.clone();
    let stopping = svc.signal_stop();
    tokio::time::sleep(Duration::from_millis(200)).await;
    // Nothing new: the listener is closed (or, on a kept connection, the job is refused).
    let late = reqwest::Client::new()
        .post(format!("{base}/v1/print"))
        .json(&job(
            "front",
            "queue",
            json!([{"kind": "text", "text": "late"}]),
        ))
        .timeout(Duration::from_secs(2))
        .send()
        .await;
    if let Ok(r) = late {
        let v: serde_json::Value = r.json().await.unwrap();
        assert_eq!(v["reason_code"], "stopping", "{v}");
    }
    assert!(
        !stopping.is_finished(),
        "the stop must wait for the job in hand"
    );
    // The printer takes the job in hand; the service then exits.
    stub.release();
    let t = Instant::now();
    tokio::time::timeout(Duration::from_secs(10), stopping)
        .await
        .expect("the stop ends once the job in hand is done")
        .unwrap()
        .unwrap();
    assert!(t.elapsed() < Duration::from_secs(9));
    tokio::time::sleep(Duration::from_millis(300)).await;
    // Only the job in hand reached the printer, whole.
    assert_eq!(
        stub.connections(),
        1,
        "a queued job was sent after the stop"
    );
    let jobs = stub.jobs();
    assert_eq!(jobs.len(), 1);
    assert!(jobs[0].len() > 400_000);
}

#[tokio::test]
async fn a_stop_is_bounded_when_the_job_in_hand_does_not_finish() {
    let stub = StubPrinter::paused().await; // never released
    let toml = format!(
        "write_timeout_ms = 30000\nstop_grace_ms = 300\n{}",
        tcp("front", &stub.address(), "")
    );
    let svc = Service::start(&toml).await;
    let (_, a) = svc.print(job("front", "queue", big_items(400_000))).await;
    assert_eq!(a["outcome"], "queued");
    until_connected(&stub, 1).await;
    let took = svc.stop().await;
    assert!(took < Duration::from_secs(3), "the stop took {took:?}");
    assert!(
        took >= Duration::from_millis(250),
        "the stop did not wait: {took:?}"
    );
}
