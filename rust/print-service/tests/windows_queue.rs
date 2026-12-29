//! `windows_raw` without Windows: everything of the Windows print queue but the Windows calls —
//! the device's answers and bounds, the `wait` follow-up, the printer's state, the system printer
//! list — against a fake print system, and the pure mappings as tables. The Windows calls
//! themselves are tested on the Windows CI leg (`tests/windows_raw.rs`).

mod support;

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::Request;
use axum::Router;
use print_contract::{Base, Item, Outcome, SystemPrinter};
use print_service::caps::{Capabilities, Overrides};
use print_service::config::Platform;
use print_service::printers::Registry;
use print_service::render::render;
use print_service::spooler::flags::*;
use print_service::spooler::{
    job_words, printer_problems, reason_for_step, Follow, HandOverError, JobLook, JobView,
    PrinterView, SpoolError, Spooler, Step, JOB_WORDS, PRINTER_NOT_READY, READS_IN_FLIGHT,
};
use print_service::Settings;
use serde_json::{json, Value};
use support::windows;
use tower::ServiceExt;

// ── the fake print system ─────────────────────────────────────────────────────

struct FakeState {
    /// Every hand-over that reached the queue: (printer, document name, bytes).
    handed: Vec<(String, String, Vec<u8>)>,
    /// `print_raw` calls that began.
    calls: usize,
    /// While true, a hand-over hangs (as if opening the printer never returned).
    hold_hand_over: bool,
    /// The next hand-over fails with this.
    fail_next: Option<HandOverError>,
    next_job: u32,
    /// What the next looks at a job find (`None`: the queue no longer has it), then `then`.
    looks: VecDeque<Option<JobView>>,
    then: Option<JobView>,
    job_reads: usize,
    printer: Result<PrinterView, SpoolError>,
    printers: Result<Vec<SystemPrinter>, SpoolError>,
    /// While true, every read hangs.
    hold_reads: bool,
    /// The account's default printer.
    default: Result<Option<String>, SpoolError>,
    /// The default printer changes to this as soon as a job is handed over.
    default_after_job: Option<String>,
    /// How often the default printer was asked for.
    default_asked: usize,
    /// The printers whose state was asked, and those whose queue was asked about a job.
    looked_at: Vec<String>,
    jobs_asked_of: Vec<String>,
}

struct Fake {
    state: Mutex<FakeState>,
    changed: Condvar,
}

/// No hold lasts longer than this, so that a failing test cannot hang the runtime's exit.
const HOLD_AT_MOST: Duration = Duration::from_secs(20);

impl Fake {
    fn new() -> Arc<Fake> {
        Arc::new(Fake {
            state: Mutex::new(FakeState {
                handed: Vec::new(),
                calls: 0,
                hold_hand_over: false,
                fail_next: None,
                next_job: 100,
                looks: VecDeque::new(),
                then: None,
                job_reads: 0,
                printer: Ok(PrinterView {
                    status: 0,
                    attributes: 0,
                }),
                printers: Ok(Vec::new()),
                hold_reads: false,
                default: Ok(None),
                default_after_job: None,
                default_asked: 0,
                looked_at: Vec::new(),
                jobs_asked_of: Vec::new(),
            }),
            changed: Condvar::new(),
        })
    }

    fn set(&self, f: impl FnOnce(&mut FakeState)) {
        f(&mut self.state.lock().unwrap());
        self.changed.notify_all();
    }

    fn get<T>(&self, f: impl FnOnce(&FakeState) -> T) -> T {
        f(&self.state.lock().unwrap())
    }

    fn release(&self) {
        self.set(|s| {
            s.hold_hand_over = false;
            s.hold_reads = false;
        });
    }

    fn held<'a>(
        &'a self,
        mut s: MutexGuard<'a, FakeState>,
        hold: impl Fn(&FakeState) -> bool,
    ) -> MutexGuard<'a, FakeState> {
        let until = Instant::now() + HOLD_AT_MOST;
        while hold(&s) && Instant::now() < until {
            s = self
                .changed
                .wait_timeout(s, Duration::from_millis(50))
                .unwrap()
                .0;
        }
        s
    }
}

impl Spooler for Fake {
    fn print_raw(
        &self,
        printer: &str,
        document: &str,
        bytes: &[u8],
        go_on: &dyn Fn() -> bool,
    ) -> Result<u32, HandOverError> {
        let mut s = self.state.lock().unwrap();
        s.calls += 1;
        let mut s = self.held(s, |s| s.hold_hand_over);
        if !go_on() {
            return Err(HandOverError::Abandoned);
        }
        if let Some(e) = s.fail_next.take() {
            return Err(e);
        }
        s.handed
            .push((printer.to_string(), document.to_string(), bytes.to_vec()));
        s.next_job += 1;
        if let Some(name) = s.default_after_job.take() {
            s.default = Ok(Some(name));
        }
        Ok(s.next_job)
    }

    fn printer(&self, printer: &str) -> Result<PrinterView, SpoolError> {
        let mut s = self.held(self.state.lock().unwrap(), |s| s.hold_reads);
        s.looked_at.push(printer.to_string());
        s.printer.clone()
    }

    fn job(&self, printer: &str, _job: u32) -> Result<Option<JobView>, SpoolError> {
        let mut s = self.held(self.state.lock().unwrap(), |s| s.hold_reads);
        s.job_reads += 1;
        s.jobs_asked_of.push(printer.to_string());
        let next = s.looks.pop_front();
        Ok(next.unwrap_or_else(|| s.then.clone()))
    }

    fn printers(&self) -> Result<Vec<SystemPrinter>, SpoolError> {
        let s = self.held(self.state.lock().unwrap(), |s| s.hold_reads);
        s.printers.clone()
    }

    fn default_printer(&self) -> Result<Option<String>, SpoolError> {
        let mut s = self.state.lock().unwrap();
        s.default_asked += 1;
        s.default.clone()
    }
}

/// Lets every held call go when the test ends, passed or failed.
struct ReleaseAtEnd(Arc<Fake>);

impl Drop for ReleaseAtEnd {
    fn drop(&mut self) {
        self.0.release();
    }
}

fn job_view(status: u32, text: &str) -> JobView {
    JobView {
        status,
        status_text: text.into(),
        document: "j".into(),
    }
}

// ── the service with the fake ────────────────────────────────────────────────

/// The routes over printers of `toml` (checked as a Windows build checks them) with the fake as
/// the print system.
fn start(fake: &Arc<Fake>, toml: &str) -> (Arc<Registry>, Router) {
    let settings = Settings::from_toml_on(toml, Platform::Windows).expect("test settings");
    let spooler: Arc<dyn Spooler> = fake.clone();
    let reg = Registry::start_with(&settings, Some(spooler));
    let app = print_service::api::router(reg.clone());
    (reg, app)
}

async fn send(app: &Router, req: Request<Body>) -> (u16, Value) {
    let resp = app.clone().oneshot(req).await.unwrap();
    let code = resp.status().as_u16();
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
        .await
        .unwrap();
    (code, serde_json::from_slice(&bytes).expect("a JSON answer"))
}

async fn get(app: &Router, path: &str) -> (u16, Value) {
    send(app, Request::get(path).body(Body::empty()).unwrap()).await
}

async fn print(app: &Router, body: &Value) -> (u16, Value) {
    post(app, "/v1/print", body).await
}

async fn post(app: &Router, path: &str, body: &Value) -> (u16, Value) {
    let req = Request::post(path)
        .header("content-type", "application/json")
        .body(Body::from(serde_json::to_vec(body).unwrap()))
        .unwrap();
    send(app, req).await
}

fn job(mode: &str, job_id: &str, items: Value) -> Value {
    json!({"schema_version": 1, "printer": "front", "mode": mode, "job_id": job_id, "items": items})
}

fn text(t: &str) -> Value {
    json!([{"kind": "text", "text": t}])
}

async fn printer_state(app: &Router) -> Value {
    let (_, v) = get(app, "/v1/printers").await;
    v["printers"][0].clone()
}

async fn until(what: &str, mut done: impl FnMut() -> bool) {
    let until = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < until, "never happened: {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

// ── through the routes ───────────────────────────────────────────────────────

#[tokio::test]
async fn a_job_goes_into_the_queue_as_its_bytes_under_its_job_id_and_wait_follows_it_out() {
    let fake = Fake::new();
    let _release = ReleaseAtEnd(fake.clone());
    fake.set(|s| {
        s.looks = VecDeque::from([
            Some(job_view(JOB_STATUS_SPOOLING, "")),
            Some(job_view(JOB_STATUS_PRINTING, "")),
            None,
        ])
    });
    let toml = windows("front", "POS-80", "base = \"80mm\"\ncode_page = \"cp1251\"");
    let (_reg, app) = start(&fake, &toml);
    let items = json!([{"kind": "text", "text": "Хліб"}, {"kind": "cut"}]);
    let (code, a) = print(&app, &job("wait", "order-7", items.clone())).await;
    assert_eq!(code, 200, "{a}");
    assert_eq!(a["outcome"], "printed", "{a}");
    assert!(a.get("reason_text").is_none(), "{a}");
    // The queue's document is the job id; the bytes are the service's own, as they are.
    let items: Vec<Item> = serde_json::from_value(items).unwrap();
    let caps = Capabilities::build(
        Base::Mm80,
        &Overrides {
            code_page: Some("cp1251".into()),
            ..Overrides::default()
        },
    )
    .unwrap();
    let handed = fake.get(|s| s.handed.clone());
    assert_eq!(
        handed,
        vec![(
            "POS-80".to_string(),
            "order-7".to_string(),
            render(&items, &caps).unwrap().bytes
        )]
    );
    // It was looked at until it left the queue: two looks found it, the third did not.
    assert_eq!(fake.get(|s| s.job_reads), 3);
    let st = printer_state(&app).await;
    assert_eq!(st["method"], "windows_raw");
    assert_eq!(st["state"], "ready");
    assert!(st["last_printed_at"].is_string());
}

#[tokio::test]
async fn a_job_still_in_the_queue_is_accepted_not_finished_with_the_queues_words_never_failed() {
    let fake = Fake::new();
    let _release = ReleaseAtEnd(fake.clone());
    let stuck =
        JOB_STATUS_ERROR | JOB_STATUS_OFFLINE | JOB_STATUS_PAPEROUT | JOB_STATUS_USER_INTERVENTION;
    fake.set(|s| s.then = Some(job_view(stuck, "Printer offline")));
    let (_reg, app) = start(&fake, &windows("front", "POS-80", ""));
    let mut body = job("wait", "order-8", text("x"));
    body["wait_ms"] = json!(500);
    let t = Instant::now();
    let (code, a) = print(&app, &body).await;
    assert!(t.elapsed() < Duration::from_secs(3), "{:?}", t.elapsed());
    assert_eq!(code, 202, "{a}");
    assert_eq!(a["outcome"], "accepted_not_finished", "{a}");
    assert!(a.get("reason_code").is_none(), "{a}");
    assert_eq!(
        a["reason_text"],
        "still in the Windows queue: error, offline, paper out, user intervention (\"Printer offline\")"
    );
    // Looked at more than once within the wait; the job was handed over once and left there.
    assert!(fake.get(|s| s.job_reads) >= 2);
    assert_eq!(fake.get(|s| s.handed.len()), 1);
    // The hand-over itself succeeded: the printer is not called unreachable for it.
    assert_eq!(printer_state(&app).await["state"], "ready");
}

#[tokio::test]
async fn queue_mode_answers_at_once_and_does_not_look_at_the_queue() {
    let fake = Fake::new();
    let _release = ReleaseAtEnd(fake.clone());
    let (_reg, app) = start(&fake, &windows("front", "POS-80", ""));
    let body = job("queue", "order-9", text("x"));
    let (code, a) = print(&app, &body).await;
    assert_eq!((code, &a["outcome"]), (200, &json!("queued")), "{a}");
    until("the hand-over", || fake.get(|s| s.handed.len()) == 1).await;
    // Repeated in queue mode: the hand-over is what is known.
    let (_, a) = print(&app, &body).await;
    assert_eq!(a["outcome"], "printed", "{a}");
    assert_eq!(a["duplicate"], true, "{a}");
    assert_eq!(fake.get(|s| s.job_reads), 0);
    // Repeated in wait mode: followed in the queue (the fake's queue no longer has it).
    let mut again = body.clone();
    again["mode"] = json!("wait");
    let (_, a) = print(&app, &again).await;
    assert_eq!(a["outcome"], "printed", "{a}");
    assert_eq!(a["duplicate"], true, "{a}");
    assert_eq!(fake.get(|s| s.job_reads), 1);
    assert_eq!(fake.get(|s| s.handed.len()), 1, "printed twice");
}

#[tokio::test]
async fn a_failed_call_names_the_windows_error_and_its_step_decides_the_reason() {
    let fake = Fake::new();
    let _release = ReleaseAtEnd(fake.clone());
    let (_reg, app) = start(&fake, &windows("front", "POS-80", ""));
    fake.set(|s| {
        s.fail_next = Some(HandOverError::Failed {
            step: Step::Open,
            error: SpoolError::new("OpenPrinterW", 1801, "The printer name is invalid."),
            written: 0,
        })
    });
    let (code, a) = print(&app, &job("wait", "j1", text("x"))).await;
    assert_eq!(code, 502, "{a}");
    assert_eq!(a["outcome"], "failed");
    assert_eq!(a["reason_code"], "device_connect");
    assert_eq!(
        a["reason_text"],
        "Windows printer \"POS-80\": OpenPrinterW failed (Windows error 1801): The printer name is invalid."
    );
    let st = printer_state(&app).await;
    assert_eq!(st["state"], "unreachable");
    let last = st["last_error"].as_str().unwrap();
    assert!(last.starts_with("device_connect: "), "{last}");
    assert!(last.contains("Windows error 1801"), "{last}");

    fake.set(|s| {
        s.fail_next = Some(HandOverError::Failed {
            step: Step::Write,
            error: SpoolError::new(
                "WritePrinter",
                1784,
                "The supplied user buffer is not valid.",
            ),
            written: 3,
        })
    });
    let (code, a) = print(&app, &job("wait", "j2", text("x"))).await;
    assert_eq!(code, 502, "{a}");
    assert_eq!(a["reason_code"], "device_write");
    let t = a["reason_text"].as_str().unwrap();
    assert!(
        t.contains("WritePrinter failed (Windows error 1784)"),
        "{t}"
    );
    assert!(t.contains("3 of "), "{t}");

    // Not retried; the next job goes on.
    let (_, a) = print(&app, &job("wait", "j3", text("x"))).await;
    assert_eq!(a["outcome"], "printed", "{a}");
    let documents: Vec<String> = fake.get(|s| s.handed.iter().map(|h| h.1.clone()).collect());
    assert_eq!(documents, ["j3"]);
}

#[tokio::test]
async fn a_spooler_that_hangs_times_the_job_out_the_worker_goes_on_and_nothing_starts_late() {
    let fake = Fake::new();
    let _release = ReleaseAtEnd(fake.clone());
    fake.set(|s| s.hold_hand_over = true);
    let toml = format!("write_timeout_ms = 300\n{}", windows("front", "POS-80", ""));
    let (_reg, app) = start(&fake, &toml);
    let t = Instant::now();
    let (code, a) = print(&app, &job("wait", "hung", text("x"))).await;
    assert!(t.elapsed() < Duration::from_secs(3), "{:?}", t.elapsed());
    assert_eq!(code, 502, "{a}");
    assert_eq!(a["reason_code"], "device_timeout", "{a}");
    assert_eq!(printer_state(&app).await["state"], "unknown");

    // The blocked call still holds the printer's one hand-over: the next job is not sent at
    // all, and says why at once.
    let t = Instant::now();
    let (_, a) = print(&app, &job("wait", "next", text("x"))).await;
    assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
    assert_eq!(a["reason_code"], "device_timeout", "{a}");
    assert!(
        a["reason_text"].as_str().unwrap().contains("earlier job"),
        "{a}"
    );
    assert_eq!(fake.get(|s| s.calls), 1);

    // Windows returns at last: the job the service gave up on is not started then.
    fake.release();
    let mut n = 0;
    let a = loop {
        n += 1;
        let (_, a) = print(&app, &job("wait", &format!("after-{n}"), text("x"))).await;
        if a["outcome"] == "printed" || n >= 100 {
            break a;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(a["outcome"], "printed", "{a}");
    let documents: Vec<String> = fake.get(|s| s.handed.iter().map(|h| h.1.clone()).collect());
    assert_eq!(
        documents,
        [format!("after-{n}")],
        "the abandoned job was handed over"
    );
}

#[tokio::test]
async fn the_state_of_a_windows_printer_comes_from_its_status_flags() {
    let fake = Fake::new();
    let _release = ReleaseAtEnd(fake.clone());
    let (_reg, app) = start(&fake, &windows("front", "POS-80", ""));
    let look = |status: u32, attributes: u32| {
        fake.set(|s| {
            s.printer = Ok(PrinterView { status, attributes });
        })
    };

    look(0, 0);
    let (code, v) = get(&app, "/v1/printers/front/status?wait_ms=2000").await;
    assert_eq!(code, 200);
    assert_eq!(v["state"], "ready", "{v}");

    look(PRINTER_STATUS_PRINTING | PRINTER_STATUS_BUSY, 0);
    let (_, v) = get(&app, "/v1/printers/front/status?wait_ms=2000").await;
    assert_eq!(v["state"], "ready", "{v}");

    look(PRINTER_STATUS_OFFLINE | PRINTER_STATUS_PAPER_OUT, 0);
    let (_, v) = get(&app, "/v1/printers/front/status?wait_ms=2000").await;
    assert_eq!(v["state"], "unreachable", "{v}");
    let last = v["last_error"].as_str().unwrap();
    assert!(last.starts_with("device_connect: "), "{last}");
    assert!(last.contains("is not ready: paper out, offline"), "{last}");

    look(0, PRINTER_ATTRIBUTE_WORK_OFFLINE);
    let (_, v) = get(&app, "/v1/printers/front/status?wait_ms=2000").await;
    assert_eq!(v["state"], "unreachable", "{v}");

    // No such printer: what Windows answers opening it.
    fake.set(|s| {
        s.printer = Err(SpoolError::new(
            "OpenPrinterW",
            1801,
            "The printer name is invalid.",
        ))
    });
    let (_, v) = get(&app, "/v1/printers/front/status?wait_ms=2000").await;
    assert_eq!(v["state"], "unreachable", "{v}");
    assert!(
        v["last_error"]
            .as_str()
            .unwrap()
            .contains("Windows error 1801"),
        "{v}"
    );

    // A print system that does not answer: unknown within the wait.
    fake.set(|s| s.hold_reads = true);
    let t = Instant::now();
    let (_, v) = get(&app, "/v1/printers/front/status?wait_ms=300").await;
    assert!(t.elapsed() < Duration::from_secs(3), "{:?}", t.elapsed());
    assert_eq!(v["state"], "unknown", "{v}");
}

#[tokio::test]
async fn looks_at_a_print_system_that_hangs_are_bounded() {
    let fake = Fake::new();
    let _release = ReleaseAtEnd(fake.clone());
    let (_reg, app) = start(&fake, &windows("front", "POS-80", ""));
    fake.set(|s| s.hold_reads = true);
    // Each look that gets no answer leaves its call blocked in a thread — at most
    // READS_IN_FLIGHT of them.
    for _ in 0..READS_IN_FLIGHT {
        let (_, v) = get(&app, "/v1/printers/front/status?wait_ms=100").await;
        assert_eq!(v["state"], "unknown", "{v}");
    }
    // One more is not started: answered at once, "unknown" (the look did not finish).
    let t = Instant::now();
    let (_, v) = get(&app, "/v1/printers/front/status?wait_ms=5000").await;
    assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
    assert_eq!(v["state"], "unknown", "{v}");
    assert!(
        v["last_error"].as_str().unwrap().contains("earlier looks"),
        "{v}"
    );
    // Windows answers at last: the looks work again.
    fake.release();
    let until = Instant::now() + Duration::from_secs(10);
    loop {
        let (_, v) = get(&app, "/v1/printers/front/status?wait_ms=1000").await;
        if v["state"] == "ready" {
            break;
        }
        assert!(Instant::now() < until, "{v}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn the_system_printer_list_comes_from_the_print_system_within_the_wait() {
    let fake = Fake::new();
    let _release = ReleaseAtEnd(fake.clone());
    let (_reg, app) = start(&fake, &windows("front", "POS-80", ""));
    let pos = SystemPrinter {
        name: "POS-80".into(),
        driver: "Generic / Text Only".into(),
        port: "IP_192.0.2.10".into(),
        default: true,
    };
    fake.set(|s| s.printers = Ok(vec![pos]));
    let (code, v) = get(&app, "/v1/system/printers").await;
    assert_eq!(code, 200);
    assert_eq!(
        v,
        json!({"schema_version": 1, "supported": true, "printers": [
            {"name": "POS-80", "driver": "Generic / Text Only", "port": "IP_192.0.2.10", "default": true}
        ]})
    );

    fake.set(|s| {
        s.printers = Err(SpoolError::new(
            "EnumPrintersW",
            1722,
            "The RPC server is unavailable.",
        ))
    });
    let (code, v) = get(&app, "/v1/system/printers").await;
    assert_eq!(code, 502, "{v}");
    assert_eq!(v["reason_code"], "device_connect");
    assert!(
        v["reason_text"]
            .as_str()
            .unwrap()
            .contains("Windows error 1722"),
        "{v}"
    );

    fake.set(|s| s.hold_reads = true);
    let t = Instant::now();
    let (code, v) = get(&app, "/v1/system/printers?wait_ms=300").await;
    assert!(t.elapsed() < Duration::from_secs(3), "{:?}", t.elapsed());
    assert_eq!(code, 504, "{v}");
    assert_eq!(v["reason_code"], "device_timeout");
    fake.release();

    let (code, v) = get(&app, "/v1/system/printers?wait_ms=soon").await;
    assert_eq!(code, 400, "{v}");
    assert_eq!(v["reason_code"], "bad_request");
}

// ── `printer = "@default"` ───────────────────────────────────────────────────

const FIRST: &str = "POS-80 (redirected 3)";
const THEN: &str = "POS-80 (redirected 7)";

/// Every job and every look asks Windows anew: a printer redirected into a session has another
/// name after every logon.
#[tokio::test]
async fn a_default_printer_is_asked_of_windows_at_every_job_and_every_look() {
    let fake = Fake::new();
    let _release = ReleaseAtEnd(fake.clone());
    let (_reg, app) = start(&fake, &windows("front", "@default", ""));
    let st = printer_state(&app).await;
    assert!(
        st.get("system_printer").is_none(),
        "nothing asked yet: {st}"
    );

    for (i, name) in [FIRST, THEN, FIRST].into_iter().enumerate() {
        fake.set(|s| s.default = Ok(Some(name.into())));
        let (code, a) = print(&app, &job("wait", &format!("j{i}"), text("x"))).await;
        assert_eq!(code, 200, "{a}");
        assert_eq!(a["outcome"], "printed", "{a}");
        assert_eq!(a["system_printer"], name, "{a}");
        assert_eq!(printer_state(&app).await["system_printer"], name);
    }
    let printers: Vec<String> = fake.get(|s| s.handed.iter().map(|h| h.0.clone()).collect());
    assert_eq!(printers, [FIRST, THEN, FIRST]);

    for name in [THEN, FIRST] {
        fake.set(|s| s.default = Ok(Some(name.into())));
        let (_, v) = get(&app, "/v1/printers/front/status?wait_ms=2000").await;
        assert_eq!(v["state"], "ready", "{v}");
        assert_eq!(v["system_printer"], name, "{v}");
    }
    assert_eq!(fake.get(|s| s.looked_at.clone()), [THEN, FIRST]);

    // The test page is a job like any other.
    fake.set(|s| s.default = Ok(Some(THEN.into())));
    let req = Request::post("/v1/printers/front/test")
        .body(Body::empty())
        .unwrap();
    let (_, a) = send(&app, req).await;
    assert_eq!(a["outcome"], "printed", "{a}");
    assert_eq!(a["system_printer"], THEN, "{a}");
    assert_eq!(fake.get(|s| s.handed.last().unwrap().0.clone()), THEN);
}

#[tokio::test]
async fn a_job_is_followed_in_the_queue_it_went_to_when_the_default_printer_changes() {
    let fake = Fake::new();
    let _release = ReleaseAtEnd(fake.clone());
    fake.set(|s| {
        s.default = Ok(Some(FIRST.into()));
        s.default_after_job = Some(THEN.into());
        s.looks = VecDeque::from([Some(job_view(JOB_STATUS_PRINTING, "")), None]);
    });
    let (_reg, app) = start(&fake, &windows("front", "@default", ""));
    let (_, a) = print(&app, &job("wait", "j", text("x"))).await;
    assert_eq!(a["outcome"], "printed", "{a}");
    assert_eq!(a["system_printer"], FIRST, "{a}");
    assert_eq!(fake.get(|s| s.jobs_asked_of.clone()), [FIRST, FIRST]);
    assert_eq!(fake.get(|s| s.default_asked), 1, "one job, one question");
}

#[tokio::test]
async fn without_a_default_printer_a_job_fails_saying_so_and_the_next_one_asks_again() {
    let fake = Fake::new();
    let _release = ReleaseAtEnd(fake.clone());
    let (_reg, app) = start(&fake, &windows("front", "@default", ""));
    let (code, a) = print(&app, &job("wait", "none", text("x"))).await;
    assert_eq!(code, 502, "{a}");
    assert_eq!(a["outcome"], "failed", "{a}");
    assert_eq!(a["reason_code"], "device_connect", "{a}");
    let t = a["reason_text"].as_str().unwrap();
    assert!(t.contains("there is no default printer"), "{t}");
    assert!(a.get("system_printer").is_none(), "{a}");
    let (_, v) = get(&app, "/v1/printers/front/status?wait_ms=2000").await;
    assert_eq!(v["state"], "unreachable", "{v}");
    assert!(v.get("system_printer").is_none(), "{v}");

    // Windows did not answer: said with its own words.
    fake.set(|s| {
        s.default = Err(SpoolError::new(
            "GetDefaultPrinterW",
            1722,
            "The RPC server is unavailable.",
        ))
    });
    let (_, a) = print(&app, &job("wait", "error", text("x"))).await;
    assert_eq!(a["reason_code"], "device_connect", "{a}");
    let t = a["reason_text"].as_str().unwrap();
    assert!(
        t.contains("GetDefaultPrinterW failed (Windows error 1722)"),
        "{t}"
    );
    assert_eq!(fake.get(|s| s.calls), 0, "nothing was handed over");

    fake.set(|s| s.default = Ok(Some(FIRST.into())));
    let (_, a) = print(&app, &job("wait", "again", text("x"))).await;
    assert_eq!(a["outcome"], "printed", "{a}");
    // ... and it went away again: the printer it was is not shown any more.
    fake.set(|s| s.default = Ok(None));
    let (_, v) = get(&app, "/v1/printers/front/status?wait_ms=2000").await;
    assert_eq!(v["state"], "unreachable", "{v}");
    assert!(v.get("system_printer").is_none(), "{v}");
}

#[tokio::test]
async fn a_failed_job_of_a_default_printer_names_the_printer_it_was() {
    let fake = Fake::new();
    let _release = ReleaseAtEnd(fake.clone());
    let toml = format!(
        "write_timeout_ms = 300\n{}",
        windows("front", "@default", "")
    );
    let (_reg, app) = start(&fake, &toml);
    fake.set(|s| {
        s.default = Ok(Some(FIRST.into()));
        s.fail_next = Some(HandOverError::Failed {
            step: Step::Open,
            error: SpoolError::new("OpenPrinterW", 1801, "The printer name is invalid."),
            written: 0,
        });
    });
    let (_, a) = print(&app, &job("wait", "j1", text("x"))).await;
    assert_eq!(a["outcome"], "failed", "{a}");
    assert_eq!(a["system_printer"], FIRST, "{a}");
    let t = a["reason_text"].as_str().unwrap();
    assert!(
        t.starts_with(&format!("Windows printer \"{FIRST}\": ")),
        "{t}"
    );
    // A hand-over that hangs: the printer was known by then.
    fake.set(|s| {
        s.default = Ok(Some(THEN.into()));
        s.hold_hand_over = true;
    });
    let (_, a) = print(&app, &job("wait", "j2", text("x"))).await;
    assert_eq!(a["reason_code"], "device_timeout", "{a}");
    assert_eq!(a["system_printer"], THEN, "{a}");
}

/// A font for a label printer has a time of its own, and a label the ordinary one.
#[tokio::test]
async fn a_slow_queue_is_waited_for_longer_with_a_font() {
    let fake = Fake::new();
    let _release = ReleaseAtEnd(fake.clone());
    fake.set(|s| s.hold_hand_over = true);
    let (_reg, app) = start(&fake, "write_timeout_ms = 300");
    let request = |key: &str, what: Value| {
        let printer = json!({"connection": {"kind": "windows_raw", "printer": "POS-80"},
                             "label_profile": {"language": "tspl"}});
        json!({"schema_version": 2, "mode": "wait", "printer": printer, key: what})
    };
    // The four bytes such a file begins with.
    let load = json!({"action": "load", "name": "SANS.TTF", "data": "AAEAAA=="});
    let font = request("font", load);
    let later = async {
        tokio::time::sleep(Duration::from_millis(900)).await;
        fake.release();
    };
    let ((_, a), ()) = tokio::join!(post(&app, "/v2/label/font", &font), later);
    assert_eq!(a["outcome"], "printed", "{a}");
    let bytes = fake.get(|s| s.handed[0].2.clone());
    assert_eq!(bytes, b"DOWNLOAD F,\"SANS.TTF\",4,\0\x01\0\0");

    fake.set(|s| s.hold_hand_over = true);
    let item = json!({"kind": "text", "x_mm": 0, "y_mm": 0, "text": "x"});
    let label = json!({"width_mm": 58, "height_mm": 40, "items": [item]});
    let (_, a) = post(&app, "/v2/label", &request("label", label)).await;
    assert_eq!(a["reason_code"], "device_timeout", "{a}");
    let text = a["reason_text"].as_str().unwrap();
    assert!(text.contains("within 300 ms"), "{text}");
}

#[tokio::test]
async fn a_printer_the_settings_name_never_asks_for_the_default_one() {
    let fake = Fake::new();
    let _release = ReleaseAtEnd(fake.clone());
    fake.set(|s| s.default = Ok(Some(FIRST.into())));
    let (_reg, app) = start(&fake, &windows("front", "POS-80", ""));
    let (_, a) = print(&app, &job("wait", "j", text("x"))).await;
    assert_eq!(a["outcome"], "printed", "{a}");
    let (_, v) = get(&app, "/v1/printers/front/status?wait_ms=2000").await;
    assert_eq!(v["state"], "ready", "{v}");
    for answer in [a, v] {
        assert!(answer.get("system_printer").is_none(), "{answer}");
    }
    assert_eq!(fake.get(|s| s.default_asked), 0);
    assert_eq!(fake.get(|s| s.handed[0].0.clone()), "POS-80");
}

// ── without Windows ──────────────────────────────────────────────────────────

/// This build has no print system: the list says so, and a `windows_raw` printer (one only a
/// Windows build accepts) fails every job saying why.
#[cfg(not(windows))]
#[tokio::test]
async fn a_build_without_a_print_system_says_so() {
    let settings =
        Settings::from_toml_on(&windows("front", "POS-80", ""), Platform::Windows).unwrap();
    let reg = Registry::start(&settings);
    let app = print_service::api::router(reg);
    let (code, v) = get(&app, "/v1/system/printers").await;
    assert_eq!(code, 200);
    assert_eq!(
        v,
        json!({"schema_version": 1, "supported": false, "printers": []})
    );
    let (code, a) = print(&app, &job("wait", "j", text("x"))).await;
    assert_eq!(code, 502, "{a}");
    assert_eq!(a["reason_code"], "device_connect");
    assert!(
        a["reason_text"]
            .as_str()
            .unwrap()
            .contains("works only on Windows"),
        "{a}"
    );
}

// ── the pure mappings ────────────────────────────────────────────────────────

#[test]
fn printer_status_flags_to_ready_or_not() {
    let rows: &[(u32, u32, &[&str])] = &[
        (0, 0, &[]),
        // Not ready: these stop the paper.
        (PRINTER_STATUS_OFFLINE, 0, &["offline"]),
        (PRINTER_STATUS_ERROR, 0, &["error"]),
        (PRINTER_STATUS_NOT_AVAILABLE, 0, &["not available"]),
        (PRINTER_STATUS_PAPER_OUT, 0, &["paper out"]),
        (PRINTER_STATUS_DOOR_OPEN, 0, &["door open"]),
        (PRINTER_STATUS_PAUSED, 0, &["paused"]),
        (PRINTER_STATUS_PAPER_JAM, 0, &["paper jam"]),
        (PRINTER_STATUS_USER_INTERVENTION, 0, &["user intervention"]),
        (PRINTER_STATUS_SERVER_OFFLINE, 0, &["server offline"]),
        (
            PRINTER_STATUS_OFFLINE | PRINTER_STATUS_PAPER_JAM,
            0,
            &["paper jam", "offline"],
        ),
        (
            0,
            PRINTER_ATTRIBUTE_WORK_OFFLINE,
            &["set to use the printer offline"],
        ),
        // Ready: these do not.
        (PRINTER_STATUS_BUSY, 0, &[]),
        (PRINTER_STATUS_PRINTING, 0, &[]),
        (
            PRINTER_STATUS_PROCESSING | PRINTER_STATUS_IO_ACTIVE | PRINTER_STATUS_WAITING,
            0,
            &[],
        ),
        (
            PRINTER_STATUS_WARMING_UP | PRINTER_STATUS_INITIALIZING | PRINTER_STATUS_POWER_SAVE,
            0,
            &[],
        ),
        (
            PRINTER_STATUS_TONER_LOW | PRINTER_STATUS_DRIVER_UPDATE_NEEDED,
            0,
            &[],
        ),
        // A flag this version does not know.
        (0x8000_0000, 0, &[]),
    ];
    for (status, attributes, words) in rows {
        assert_eq!(
            printer_problems(*status, *attributes),
            *words,
            "status 0x{status:08X} attributes 0x{attributes:08X}"
        );
    }
    for (flag, word) in PRINTER_NOT_READY {
        assert_eq!(printer_problems(flag, 0), [word], "0x{flag:08X}");
    }
}

fn there(status: u32, text: &str) -> JobLook {
    JobLook::There(job_view(status, text))
}

/// The answer a `wait` request gets after these looks (the wait running out after the last).
fn answer(looks: Vec<JobLook>) -> (Outcome, Option<String>) {
    let mut follow = Follow::new();
    for look in looks {
        if let Some(a) = follow.see(look) {
            return a;
        }
    }
    follow.end()
}

#[test]
fn what_the_queue_shows_of_a_job_to_the_answer() {
    use Outcome::{AcceptedNotFinished, Printed};
    // Gone from the queue → printed.
    assert_eq!(answer(vec![JobLook::Gone]), (Printed, None));
    assert_eq!(
        answer(vec![
            there(JOB_STATUS_SPOOLING, ""),
            there(JOB_STATUS_PRINTING, "Printing"),
            JobLook::Gone,
        ]),
        (Printed, None)
    );
    // Marked printed, or sent to the printer (a queue that keeps printed jobs) → printed.
    assert_eq!(answer(vec![there(JOB_STATUS_PRINTED, "")]), (Printed, None));
    assert_eq!(
        answer(vec![there(JOB_STATUS_COMPLETE | JOB_STATUS_RETAINED, "")]),
        (Printed, None)
    );
    // Still there when the wait ran out → accepted_not_finished, with the queue's own words.
    assert_eq!(
        answer(vec![there(
            JOB_STATUS_ERROR | JOB_STATUS_OFFLINE,
            "Printer offline"
        )]),
        (
            AcceptedNotFinished,
            Some("still in the Windows queue: error, offline (\"Printer offline\")".into())
        )
    );
    assert_eq!(
        answer(vec![there(
            JOB_STATUS_PAPEROUT | JOB_STATUS_USER_INTERVENTION,
            ""
        )]),
        (
            AcceptedNotFinished,
            Some("still in the Windows queue: paper out, user intervention".into())
        )
    );
    assert_eq!(
        answer(vec![there(0, " Waiting ")]),
        (
            AcceptedNotFinished,
            Some("still in the Windows queue: \"Waiting\"".into())
        )
    );
    assert_eq!(answer(vec![there(0, "")]), (AcceptedNotFinished, None));
    // The last look is what is told.
    assert_eq!(
        answer(vec![
            there(JOB_STATUS_ERROR, ""),
            there(JOB_STATUS_PRINTING, "")
        ])
        .1,
        Some("still in the Windows queue: printing".into())
    );
    // The queue could not be read → accepted_not_finished, saying so.
    let (o, t) = answer(vec![JobLook::NotRead(
        "GetJobW failed (Windows error 1722): The RPC server is unavailable.".into(),
    )]);
    assert_eq!(o, AcceptedNotFinished);
    assert!(t.unwrap().contains("Windows error 1722"));
    // Seen being deleted, then gone: nobody knows whether it printed.
    let (o, t) = answer(vec![there(JOB_STATUS_DELETING, ""), JobLook::Gone]);
    assert_eq!(o, AcceptedNotFinished);
    assert!(t.unwrap().contains("deleting"));
    // ... unless the queue had marked it printed.
    assert_eq!(
        answer(vec![
            there(JOB_STATUS_DELETING, ""),
            there(JOB_STATUS_DELETING | JOB_STATUS_PRINTED, "")
        ]),
        (Printed, None)
    );
    // No look before the wait ran out.
    assert_eq!(answer(vec![]), (AcceptedNotFinished, None));
}

#[test]
fn a_status_flag_alone_never_fails_a_job() {
    for bit in 0..32 {
        let flag = 1u32 << bit;
        for looks in [
            vec![there(flag, "Error")],
            vec![there(flag, "Error"), JobLook::Gone],
        ] {
            let (o, _) = answer(looks.clone());
            assert!(
                matches!(o, Outcome::Printed | Outcome::AcceptedNotFinished),
                "flag 0x{flag:08X}, {looks:?}: {o:?}"
            );
        }
    }
    let (o, _) = answer(vec![there(u32::MAX, "Error")]);
    assert_ne!(o, Outcome::Failed);
}

#[test]
fn every_job_flag_has_its_word() {
    for (flag, word) in JOB_WORDS {
        assert_eq!(job_words(flag), [word], "0x{flag:08X}");
    }
    assert_eq!(
        job_words(JOB_STATUS_ERROR | JOB_STATUS_PAPEROUT),
        ["error", "paper out"]
    );
    assert!(job_words(0x8000_0000).is_empty());
}

#[test]
fn the_failing_call_decides_the_reason_code() {
    let rows = [
        (Step::Open, "device_connect"),
        (Step::StartDoc, "device_connect"),
        (Step::StartPage, "device_connect"),
        (Step::Write, "device_write"),
        (Step::EndPage, "device_write"),
        (Step::EndDoc, "device_write"),
    ];
    for (step, code) in rows {
        assert_eq!(reason_for_step(step), code, "{step:?}");
    }
}
