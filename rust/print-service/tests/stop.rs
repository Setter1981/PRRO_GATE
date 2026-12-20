//! The graceful stop: nothing new is accepted, the job in hand is finished within a bounded
//! time, what is still queued is dropped.

mod support;

use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::Request;
use serde_json::json;
use support::{big_items, job, tcp, Service, StubPrinter};
use tower::ServiceExt;

fn post(path: &str, body: &serde_json::Value) -> Request<Body> {
    Request::post(path)
        .header("content-type", "application/json")
        .body(Body::from(serde_json::to_vec(body).unwrap()))
        .unwrap()
}

/// Once the stop began, a request that still reaches the routes (on a connection opened
/// before) is refused, not queued — also for a printer busy with the job in hand, whose queue
/// is still open: a job queued there now would only be dropped.
#[tokio::test]
async fn once_the_stop_began_a_request_is_refused_stopping() {
    let stub = StubPrinter::paused().await; // never released: the job stays in hand
    let toml = format!(
        "write_timeout_ms = 30000\n{}",
        tcp("front", &stub.address(), "")
    );
    let settings = print_service::Settings::from_toml(&toml).unwrap();
    let reg = print_service::printers::Registry::start(&settings);
    let app = print_service::api::router(reg.clone());
    let first = job("front", "queue", big_items(400_000));
    let resp = app
        .clone()
        .oneshot(post("/v1/print", &first))
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    until_connected(&stub, 1).await;

    reg.begin_stop();
    let late = job("front", "queue", json!([{"kind": "text", "text": "x"}]));
    let resp = app.clone().oneshot(post("/v1/print", &late)).await.unwrap();
    assert_eq!(resp.status(), 503);
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(v["outcome"], "refused");
    assert_eq!(v["reason_code"], "stopping");
    let req = Request::post("/v1/printers/front/test")
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), 503);
    // Only the job in hand is there.
    assert_eq!(reg.all()[0].status().queued, 1);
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
