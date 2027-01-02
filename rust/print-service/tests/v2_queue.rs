//! Version 2: one queue per physical printer — across the two versions, at the first request, around
//! the drop of an idle printer, when the table is full and when the service stops.

mod support;

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::Request;
use print_service::printers::Registry;
use print_service::Settings;
use serde_json::{json, Value};
use support::{big_items, file, job, tcp, Service, StubPrinter, Unanswering};
use tower::ServiceExt;

const SOON: Duration = Duration::from_secs(20);
/// Long enough for a second worker, if there were one, to connect.
const A_WHILE: Duration = Duration::from_millis(400);

fn at(address: &str) -> Value {
    json!({"kind": "tcp", "address": address})
}

fn look(connection: Value) -> Value {
    json!({
        "schema_version": 2,
        "printer": {"connection": connection, "profile": {"base": "58mm"}},
    })
}

fn print(connection: Value, mode: &str, items: Value) -> Value {
    let mut body = look(connection);
    body["mode"] = json!(mode);
    body["items"] = items;
    body
}

fn text(t: &str) -> Value {
    json!([{"kind": "text", "text": t}])
}

fn with_id(mut body: Value, job_id: &str) -> Value {
    body["job_id"] = json!(job_id);
    body
}

async fn post(svc: &Service, path: &str, body: &Value) -> (u16, Value) {
    svc.post_raw(path, &body.to_string()).await
}

async fn queue(svc: &Service, path: &str, body: &Value) {
    let (code, a) = post(svc, path, body).await;
    assert_eq!((code, a["outcome"].as_str()), (200, Some("queued")), "{a}");
}

/// Print and wait: whether the service took it for a repeat.
async fn is_a_repeat(svc: &Service, path: &str, body: &Value) -> bool {
    let (code, a) = post(svc, path, body).await;
    assert_eq!((code, a["outcome"].as_str()), (200, Some("printed")), "{a}");
    a["duplicate"] == true
}

/// Which of `words` each job has in it, in the order the jobs came.
fn words(jobs: &[Vec<u8>], words: &[&str]) -> Vec<String> {
    let has = |job: &str| {
        words
            .iter()
            .filter(|w| job.contains(**w))
            .copied()
            .collect()
    };
    jobs.iter()
        .map(|j| has(&String::from_utf8_lossy(j)))
        .collect()
}

/// A big job that says `word` at its beginning.
fn big(word: &str) -> Value {
    let mut items = big_items(400_000);
    items
        .as_array_mut()
        .unwrap()
        .insert(0, text(word)[0].clone());
    items
}

// ── the order ────────────────────────────────────────────────────────────────

#[tokio::test]
async fn the_jobs_of_one_address_print_in_the_order_they_were_accepted() {
    let stub = StubPrinter::paused().await;
    let svc = Service::start("").await;
    let to = || at(&stub.address());
    for items in [big("FIRST"), text("SECOND"), big("THIRD"), text("FOURTH")] {
        queue(&svc, "/v2/print", &print(to(), "queue", items)).await;
    }
    stub.release();
    stub.wait_jobs(4, SOON).await;
    let names = ["FIRST", "SECOND", "THIRD", "FOURTH"];
    assert_eq!(words(&stub.jobs_as_they_came(), &names), names);
}

/// A printer of the settings and a version 2 description of its address, written another way: one
/// worker, one connection at a time, and the jobs in the order they were accepted.
#[tokio::test]
async fn a_named_printer_and_a_description_of_its_address_are_one_queue() {
    let stub = StubPrinter::paused().await;
    let svc = Service::start(&tcp("front", &stub.address(), "")).await;
    let same = at(&format!("127.0.0.1:0{}", stub.addr.port()));
    queue(&svc, "/v1/print", &job("front", "queue", big("FIRST"))).await;
    let second = print(same.clone(), "queue", big("SECOND"));
    queue(&svc, "/v2/print", &second).await;
    queue(&svc, "/v1/print", &job("front", "queue", text("THIRD"))).await;
    tokio::time::sleep(A_WHILE).await;
    assert_eq!(stub.connections(), 1);
    assert_eq!(svc.printer_state("front").await["queued"], 3);

    stub.release();
    stub.wait_jobs(3, SOON).await;
    let names = ["FIRST", "SECOND", "THIRD"];
    assert_eq!(words(&stub.jobs_as_they_came(), &names), names);
    // A look says the printer's key, whatever the settings call it.
    let (_, st) = post(&svc, "/v2/look", &look(same)).await;
    assert_eq!(st["name"], format!("tcp:{}", stub.address()), "{st}");
}

/// The other way round and for a printer a version 1 request describes: it is one queue, and a
/// repeat that comes by the other version is seen as one.
#[tokio::test]
async fn both_versions_describe_one_printer_whichever_came_first() {
    let settings = Settings {
        allow_inline_printer: true,
        idle_printer: Duration::from_millis(300),
        ..Settings::default()
    };
    let svc = Service::start_with(settings).await;
    for version_1_first in [true, false] {
        let stub = StubPrinter::recording().await;
        let mut inline = job("-", "wait", text("x"));
        inline["printer"] =
            json!({"method": "escpos_tcp", "address": stub.address(), "base": "58mm"});
        let by_1 = |id: &str| with_id(inline.clone(), id);
        let by_2 = |id: &str| with_id(print(at(&stub.address()), "wait", text("x")), id);
        if version_1_first {
            assert!(!is_a_repeat(&svc, "/v1/print", &by_1("a")).await);
            assert!(is_a_repeat(&svc, "/v2/print", &by_2("a")).await);
        } else {
            assert!(!is_a_repeat(&svc, "/v2/print", &by_2("a")).await);
            assert!(is_a_repeat(&svc, "/v1/print", &by_1("a")).await);
        }
        // Version 1 knows it by its own name, and it stays however long it is idle.
        tokio::time::sleep(Duration::from_millis(1200)).await;
        let name = format!("inline:{}", stub.address());
        assert_eq!(svc.printer_state(&name).await["name"], name);
        let (code, st) = svc.get(&format!("/v1/printers/{name}/status")).await;
        assert_eq!((code, st["state"].as_str()), (200, Some("ready")), "{st}");
        assert!(is_a_repeat(&svc, "/v2/print", &by_2("a")).await);
        assert!(!is_a_repeat(&svc, "/v2/print", &by_2("b")).await);
        assert!(is_a_repeat(&svc, "/v1/print", &by_1("b")).await);
    }
}

#[tokio::test]
async fn a_folder_of_the_settings_and_its_description_are_one_queue() {
    let dir = tempfile::tempdir().unwrap();
    let toml = format!(
        "allow_file_connection = true\n{}",
        file("archive", dir.path(), "")
    );
    let svc = Service::start(&toml).await;
    let named = with_id(job("archive", "wait", text("x")), "a");
    assert!(!is_a_repeat(&svc, "/v1/print", &named).await);
    let slashed = format!("{}/", dir.path().display());
    let folder = json!({"kind": "file", "dir": slashed});
    let described = with_id(print(folder, "wait", text("x")), "a");
    assert!(is_a_repeat(&svc, "/v2/print", &described).await);
}

// ── the first request and the drop of an idle printer ────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn first_requests_at_the_same_moment_make_one_queue() {
    let svc = Arc::new(Service::start("").await);
    for _ in 0..10 {
        let stub = StubPrinter::paused().await;
        let gate = Arc::new(tokio::sync::Barrier::new(2));
        let both: Vec<_> = ["ONE", "TWO"]
            .into_iter()
            .map(|word| {
                let (svc, gate) = (svc.clone(), gate.clone());
                let body = print(at(&stub.address()), "queue", big(word));
                tokio::spawn(async move {
                    gate.wait().await;
                    queue(&svc, "/v2/print", &body).await;
                })
            })
            .collect();
        for one in both {
            one.await.unwrap();
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(stub.connections(), 1, "two workers");
        stub.release();
        stub.wait_jobs(2, SOON).await;
        let mut came = words(&stub.jobs_as_they_came(), &["ONE", "TWO"]);
        came.sort();
        assert_eq!(came, ["ONE", "TWO"]);
    }
}

/// The printer is dropped a few milliseconds after every job: requests arrive before, at and after
/// that moment, two at a time.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_request_around_the_idle_drop_is_neither_lost_nor_printed_twice() {
    const JOBS: usize = 300;
    let stub = StubPrinter::recording().await;
    let settings = Settings {
        idle_printer: Duration::from_millis(3),
        ..Settings::default()
    };
    let svc = Service::start_with(settings).await;
    let send = |n: usize| {
        let word = format!("<{n}>");
        let body = print(at(&stub.address()), "wait", text(&word));
        let svc = &svc;
        async move { assert!(!is_a_repeat(svc, "/v2/print", &body).await) }
    };
    for n in (0..JOBS).step_by(2) {
        tokio::join!(send(n), send(n + 1));
        tokio::time::sleep(Duration::from_micros(500 * (n as u64 % 12))).await;
    }
    stub.wait_jobs(JOBS, SOON).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let got: Vec<String> = stub
        .jobs()
        .iter()
        .map(|j| String::from_utf8_lossy(j).into_owned())
        .collect();
    for n in 0..JOBS {
        let word = format!("<{n}>");
        let times = got.iter().filter(|j| j.contains(&word)).count();
        assert_eq!(times, 1, "job {n}");
    }
    assert_eq!(got.len(), JOBS);
}

#[tokio::test]
async fn a_printer_held_only_by_a_slow_look_is_not_dropped() {
    let silent = Unanswering::new().await;
    let other = StubPrinter::recording().await;
    let settings = Settings {
        max_described_printers: 1,
        idle_printer: Duration::from_millis(50),
        ..Settings::default()
    };
    let svc = Service::start_with(settings).await;
    let mut slow = look(at(&silent.address()));
    slow["wait_ms"] = json!(1500);
    let another = look(at(&other.address()));
    let (slow, during) = tokio::join!(post(&svc, "/v2/look", &slow), async {
        // Many times the time an idle printer is kept.
        tokio::time::sleep(Duration::from_millis(700)).await;
        post(&svc, "/v2/look", &another).await
    });
    assert_eq!(
        (slow.0, slow.1["state"].as_str()),
        (200, Some("unknown")),
        "{slow:?}"
    );
    assert_eq!(
        (during.0, during.1["reason_code"].as_str()),
        (503, Some("too_many_printers")),
        "{during:?}"
    );
    let (code, after) = post(&svc, "/v2/look", &another).await;
    assert_eq!(code, 200, "{after}");
}

// ── a full table ─────────────────────────────────────────────────────────────

#[tokio::test]
async fn one_printer_more_takes_the_place_of_the_one_idle_longest() {
    let mut stubs = Vec::new();
    for _ in 0..3 {
        stubs.push(StubPrinter::recording().await);
    }
    // Nothing is dropped for its idle time here.
    let svc = Service::start("max_described_printers = 2").await;
    let kept = |i: usize| has_printed(&svc, &stubs[i]);
    let repeat = |i: usize| {
        let body = with_id(print(at(&stubs[i].address()), "wait", text("x")), "a");
        let svc = &svc;
        async move { is_a_repeat(svc, "/v2/print", &body).await }
    };
    assert!(!repeat(0).await);
    assert!(!repeat(1).await);
    assert!(repeat(0).await);
    // The third one takes the place of the second, not of the first, which was used after it.
    assert!(!repeat(2).await);
    assert!(kept(0).await);
    assert!(kept(2).await);
    // The second is made anew; now the first one goes.
    assert!(!kept(1).await);
    assert!(kept(2).await);
    assert!(!kept(0).await);
    // The job ids are the service's: whoever gave its place meanwhile, nothing prints twice.
    for (i, stub) in stubs.iter().enumerate() {
        assert!(repeat(i).await);
        assert_eq!(printed_jobs(stub), 1);
    }
}

// ── the job ids ──────────────────────────────────────────────────────────────

/// Whether the service's printer at `stub` has printed: it has not when a look made it anew.
async fn has_printed(svc: &Service, stub: &StubPrinter) -> bool {
    let (code, st) = post(svc, "/v2/look", &look(at(&stub.address()))).await;
    assert_eq!(code, 200, "{st}");
    st["last_printed_at"].is_string()
}

/// The jobs that came (a look is a connection with nothing in it).
fn printed_jobs(stub: &StubPrinter) -> usize {
    stub.jobs().iter().filter(|j| !j.is_empty()).count()
}

#[tokio::test]
async fn a_job_id_outlives_the_idle_drop_and_is_of_one_printer() {
    let (stub, other) = (
        StubPrinter::recording().await,
        StubPrinter::recording().await,
    );
    let settings = || Settings {
        idle_printer: Duration::from_millis(50),
        ..Settings::default()
    };
    let svc = Service::start_with(settings()).await;
    let body = |s: &StubPrinter| with_id(print(at(&s.address()), "wait", text("x")), "a");
    assert!(!is_a_repeat(&svc, "/v2/print", &body(&stub)).await);
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert!(!has_printed(&svc, &stub).await, "it was not dropped");
    assert!(is_a_repeat(&svc, "/v2/print", &body(&stub)).await);
    assert_eq!(printed_jobs(&stub), 1);
    // The same id on another printer is another job.
    assert!(!is_a_repeat(&svc, "/v2/print", &body(&other)).await);
    // A restart forgets.
    let svc = Service::start_with(settings()).await;
    assert!(!is_a_repeat(&svc, "/v2/print", &body(&stub)).await);
    assert_eq!(printed_jobs(&stub), 2);
}

// ── the stop ─────────────────────────────────────────────────────────────────

#[tokio::test]
async fn once_the_stop_began_every_described_printer_is_refused_stopping() {
    let stub = StubPrinter::recording().await;
    let settings = Settings {
        allow_local_described_printers: true,
        ..Settings::default()
    };
    let reg = Registry::start(&settings);
    let app = print_service::api::router(reg.clone());
    let ask = |path: &'static str, body: Value| {
        let app = app.clone();
        async move {
            let request = Request::post(path)
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap();
            let r = app.oneshot(request).await.unwrap();
            let code = r.status().as_u16();
            let body = axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap();
            (code, serde_json::from_slice::<Value>(&body).unwrap())
        }
    };
    let known = at(&stub.address());
    assert_eq!(ask("/v2/look", look(known.clone())).await.0, 200);
    reg.begin_stop();
    for connection in [known, at("192.0.2.10:9100")] {
        for (path, body) in [
            ("/v2/print", print(connection.clone(), "queue", text("x"))),
            ("/v2/test", look(connection.clone())),
            ("/v2/look", look(connection.clone())),
        ] {
            let (code, a) = ask(path, body).await;
            assert_eq!(
                (code, a["reason_code"].as_str()),
                (503, Some("stopping")),
                "{path}: {a}"
            );
        }
    }
    // The first look, and nothing after it.
    stub.wait_jobs(1, SOON).await;
    assert_eq!(stub.connections(), 1);
}
