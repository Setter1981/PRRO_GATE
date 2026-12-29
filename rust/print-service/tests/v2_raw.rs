//! `POST /v2/raw`: the printer's bytes, made by the caller. They arrive as they are, in the one queue
//! of their printer.

mod support;

use std::time::Duration;

use base64::prelude::{Engine, BASE64_STANDARD};
use print_contract::v2;
use print_service::Settings;
use serde_json::{json, Value};
use support::{Service, StubPrinter};

const SOON: Duration = Duration::from_secs(10);

/// Commands of a printer, every byte there is, and a text no code page made.
fn bytes() -> Vec<u8> {
    let mut b = vec![0x1B, 0x40, 0x10, 0x04, 0x01, 0x1D, 0x56, 0x00];
    b.extend(0..=255u8);
    b.extend("Чай".as_bytes());
    b
}

fn at(address: &str) -> Value {
    json!({"kind": "tcp", "address": address})
}

/// A raw job that is waited for.
fn raw(connection: &Value, data: &[u8]) -> Value {
    json!({"schema_version": 2, "connection": connection, "mode": "wait",
        "data": BASE64_STANDARD.encode(data)})
}

fn items(address: &str, text: &str) -> Value {
    let items = json!([{"kind": "text", "text": text}]);
    support::described_job(address, &json!({"base": "80mm"}), &items)
}

async fn post(svc: &Service, path: &str, body: &Value) -> (u16, Value) {
    svc.post_raw(path, &body.to_string()).await
}

async fn printed(svc: &Service, path: &str, body: &Value) -> Value {
    let (code, a) = post(svc, path, body).await;
    assert_eq!((code, a["outcome"].as_str()), (200, Some("printed")), "{a}");
    a
}

async fn refused(svc: &Service, body: &Value, code: u16, reason: &str) -> String {
    let (had, a) = post(svc, "/v2/raw", body).await;
    let answer = (had, a["outcome"].as_str(), a["reason_code"].as_str());
    assert_eq!(answer, (code, Some("refused"), Some(reason)), "{a}");
    a["reason_text"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn the_bytes_arrive_as_they_are() {
    let stub = StubPrinter::recording().await;
    let svc = Service::start("").await;
    let a = printed(&svc, "/v2/raw", &raw(&at(&stub.address()), &bytes())).await;
    let known = ["schema_version", "outcome", "job_id"];
    let extra = a.as_object().unwrap().keys();
    let extra: Vec<_> = extra.filter(|k| !known.contains(&k.as_str())).collect();
    assert!(extra.is_empty(), "{a}");
    assert_eq!(stub.wait_jobs(1, SOON).await, [bytes()]);

    // The longest there may be, and one byte more.
    let longest = vec![b'x'; v2::MAX_RAW_BYTES];
    printed(&svc, "/v2/raw", &raw(&at(&stub.address()), &longest)).await;
    let jobs = stub.wait_jobs(2, SOON).await;
    assert!(jobs[1] == longest, "{} bytes", jobs[1].len());
    let longer = raw(&at(&stub.address()), &[longest, vec![b'x']].concat());
    let said = refused(&svc, &longer, 400, "bad_request").await;
    assert!(said.contains("1048577 bytes, more than 1048576"), "{said}");
    assert_eq!(stub.connections(), 2);
}

#[tokio::test]
async fn a_folder_takes_a_raw_job_too() {
    let dir = tempfile::tempdir().unwrap();
    let svc = Service::start("allow_file_connection = true").await;
    let to = json!({"kind": "file", "dir": dir.path()});
    printed(&svc, "/v2/raw", &raw(&to, &bytes())).await;
    let files: Vec<_> = std::fs::read_dir(dir.path()).unwrap().collect();
    assert_eq!(files.len(), 1);
    let file = files[0].as_ref().unwrap().path();
    assert_eq!(std::fs::read(file).unwrap(), bytes());
}

/// One queue: whichever of the two is first at the printer is first on paper.
#[tokio::test]
async fn raw_jobs_and_jobs_of_items_are_printed_in_the_order_they_came() {
    for raw_first in [true, false] {
        let stub = StubPrinter::paused().await;
        let address = stub.address();
        let svc = Service::start("").await;
        let mut both = [
            ("/v2/raw", raw(&at(&address), b"RAW")),
            ("/v2/print", items(&address, "ITEMS")),
        ];
        if !raw_first {
            both.reverse();
        }
        // It holds the printer while the others come: more than the buffers on the way take.
        let big = raw(&at(&address), &vec![b'.'; v2::MAX_RAW_BYTES]);
        for (path, mut body) in [("/v2/raw", big)].into_iter().chain(both) {
            body["mode"] = json!("queue");
            let (code, a) = post(&svc, path, &body).await;
            assert_eq!((code, a["outcome"].as_str()), (200, Some("queued")), "{a}");
        }
        stub.release();
        stub.wait_jobs(3, SOON).await;
        let jobs = stub.jobs_as_they_came();
        assert_eq!(jobs.len(), 3, "raw first: {raw_first}");
        let is_raw: Vec<bool> = jobs[1..].iter().map(|j| j == b"RAW").collect();
        assert_eq!(is_raw, [raw_first, !raw_first]);
        assert_eq!(stub.connections(), 3);
    }
}

#[tokio::test]
async fn a_repeat_is_the_same_id_with_the_same_bytes() {
    let stub = StubPrinter::recording().await;
    let svc = Service::start("").await;
    let to = at(&stub.address());
    let named = |mut body: Value| {
        body["job_id"] = json!("one");
        body
    };
    let first = named(raw(&to, b"A"));
    let a = printed(&svc, "/v2/raw", &first).await;
    assert_eq!(
        (&a["duplicate"], &a["job_id_reused"]),
        (&Value::Null, &Value::Null)
    );
    let a = printed(&svc, "/v2/raw", &first).await;
    assert_eq!(a["duplicate"], true, "{a}");
    // Other bytes, and a job of items, are other jobs.
    for (path, body) in [
        ("/v2/raw", named(raw(&to, b"B"))),
        ("/v2/print", named(items(&stub.address(), "A"))),
    ] {
        let a = printed(&svc, path, &body).await;
        assert_eq!(a["job_id_reused"], true, "{a}");
        assert_eq!(a["duplicate"], Value::Null, "{a}");
    }
    assert_eq!(stub.wait_jobs(3, SOON).await.len(), 3);
    assert_eq!(stub.connections(), 3);
}

#[tokio::test]
async fn what_is_not_a_raw_job_is_refused_and_nothing_is_sent() {
    let stub = StubPrinter::recording().await;
    let svc = Service::start("").await;
    let to = at(&stub.address());
    let with = |key: &str, value: Value| {
        let mut body = raw(&to, b"x");
        body[key] = value;
        body
    };
    for (body, part) in [
        (with("data", json!("")), "data is empty"),
        (with("data", json!("QUI")), "data is not base64"),
        (with("data", json!("QUI*")), "data is not base64"),
        (with("data", json!("QU I=")), "data is not base64"),
        // The other alphabet.
        (with("data", json!("_-8=")), "data is not base64"),
        (with("data", json!([1])), "data"),
        (with("connection", Value::Null), "connection must say how"),
        (
            with("connection", json!("front")),
            "connection must say how",
        ),
        (
            with("profile", json!({"base": "80mm"})),
            "unknown field `profile`",
        ),
        (with("items", json!([])), "unknown field `items`"),
        (with("job_id", json!("")), "job_id"),
        (with("mode", json!("later")), "mode"),
    ] {
        let said = refused(&svc, &body, 400, "bad_request").await;
        assert!(said.contains(part), "{said}, not {part}");
    }
    let mut lacking = raw(&to, b"x");
    lacking.as_object_mut().unwrap().remove("data");
    let said = refused(&svc, &lacking, 400, "bad_request").await;
    assert!(said.contains("missing field `data`"), "{said}");
    refused(
        &svc,
        &with("schema_version", json!(1)),
        400,
        "bad_schema_version",
    )
    .await;

    let said = refused(&svc, &with("connection", at("nowhere")), 400, "bad_printer").await;
    assert!(said.starts_with("connection: "), "{said}");
    let driver = json!({"kind": "windows_driver", "printer": "P"});
    let reason = "raw_needs_a_byte_connection";
    let said = refused(&svc, &with("connection", driver), 400, reason).await;
    assert!(said.contains("windows_raw"), "{said}");
    let dir = std::env::temp_dir();
    let file = with("connection", json!({"kind": "file", "dir": dir}));
    refused(&svc, &file, 400, "connection_not_supported").await;
    assert_eq!(stub.connections(), 0);
}

#[tokio::test]
async fn a_service_without_raw_jobs_prints_none_and_says_so() {
    let stub = StubPrinter::recording().await;
    let off = |text: &str| Settings::from_toml(text).unwrap();
    for (settings, reason, raw_too) in [
        (off("allow_raw = false"), Some("raw_disabled"), false),
        (
            off("allow_described_printer = false"),
            Some("described_printer_off"),
            true,
        ),
        (off(""), None, true),
    ] {
        let svc = Service::start_with(settings).await;
        let (_, about) = svc.get("/v2/about").await;
        let features = about["features"].as_array().unwrap();
        assert_eq!(features.contains(&json!("raw")), raw_too, "{about}");
        let body = raw(&at(&stub.address()), b"x");
        match reason {
            Some(reason) => drop(refused(&svc, &body, 403, reason).await),
            None => drop(printed(&svc, "/v2/raw", &body).await),
        }
    }
    assert_eq!(stub.wait_jobs(1, SOON).await.len(), 1);
    assert_eq!(stub.connections(), 1);
}
