//! What version 2 says of a Windows queue, without Windows: its state before a job and at a look, what
//! became of a job in it, and `queue_stuck_job`. The print system here keeps a queue as Windows does:
//! jobs by their numbers, each with its flags, those of other programs among them. That version 1
//! answers as it always did is `tests/windows_queue.rs`.

mod support;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::Request;
use axum::Router;
use print_contract::SystemPrinter;
use print_service::config::Platform;
use print_service::driver::{DrawError, Drawer, Measured};
use print_service::plan::{PageInfo, Plan};
use print_service::printers::Registry;
use print_service::spooler::flags::*;
use print_service::spooler::{HandOverError, JobView, PrinterView, SpoolError, Spooler};
use print_service::windows_queue::QueueView;
use print_service::Settings;
use serde_json::{json, Value};
use tower::ServiceExt;

/// The jobs of other programs that are always there.
const OTHERS: [u32; 2] = [100, 102];

/// The number the first job of the service gets: between the others'.
const OURS: u32 = 101;

struct State {
    /// The printer's flags, or why they are not told.
    printer: Result<PrinterView, SpoolError>,
    jobs: BTreeMap<u32, JobView>,
    next: u32,
    /// The flags a job has once it is handed over; `None`: it is printed at once.
    arrives: Option<u32>,
    /// How often a job of the service may be looked at before it is gone.
    leaves_after: Option<usize>,
    looks: usize,
    /// The names of the jobs handed over.
    handed: Vec<String>,
    /// The numbers of the jobs deleted by the service.
    deleted: Vec<u32>,
    cannot_delete: Option<SpoolError>,
    /// How long a deletion takes.
    deletes_for: Duration,
}

struct Windows(Mutex<State>);

fn view(status: u32, document: &str) -> JobView {
    JobView {
        status,
        status_text: String::new(),
        document: document.into(),
    }
}

impl Windows {
    /// A printer that says nothing, with a queue that keeps a job with these flags.
    fn keeping(arrives: Option<u32>) -> Arc<Windows> {
        let theirs = |n| (n, view(JOB_STATUS_PRINTING, "their report"));
        Arc::new(Windows(Mutex::new(State {
            printer: Ok(PrinterView {
                status: 0,
                attributes: 0,
            }),
            jobs: OTHERS.into_iter().map(theirs).collect(),
            next: OURS,
            arrives,
            leaves_after: None,
            looks: 0,
            handed: Vec::new(),
            deleted: Vec::new(),
            cannot_delete: None,
            deletes_for: Duration::ZERO,
        })))
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap()
    }

    fn printer_is(&self, status: u32, attributes: u32) {
        self.state().printer = Ok(PrinterView { status, attributes });
    }

    fn handed(&self) -> Vec<String> {
        self.state().handed.clone()
    }

    fn deleted(&self) -> Vec<u32> {
        self.state().deleted.clone()
    }

    fn numbers(&self) -> Vec<u32> {
        self.state().jobs.keys().copied().collect()
    }

    fn take(&self, document: &str) -> u32 {
        let mut s = self.state();
        s.handed.push(document.into());
        let number = s.next;
        s.next += 2;
        if let Some(status) = s.arrives {
            s.jobs.insert(number, view(status, document));
        }
        number
    }
}

impl Spooler for Windows {
    fn print_raw(
        &self,
        _printer: &str,
        document: &str,
        _bytes: &[u8],
        _go_on: &dyn Fn() -> bool,
    ) -> Result<u32, HandOverError> {
        Ok(self.take(document))
    }

    fn printer(&self, _printer: &str) -> Result<PrinterView, SpoolError> {
        self.state().printer.clone()
    }

    fn queue(&self, printer: &str) -> Result<QueueView, SpoolError> {
        let jobs = self.state().jobs.len() as u32;
        Ok(QueueView {
            printer: self.printer(printer)?,
            jobs: Some(jobs),
        })
    }

    fn job(&self, _printer: &str, job: u32) -> Result<Option<JobView>, SpoolError> {
        let mut s = self.state();
        s.looks += 1;
        if s.leaves_after.is_some_and(|n| s.looks > n) {
            s.jobs.remove(&job);
        }
        Ok(s.jobs.get(&job).cloned())
    }

    fn delete(&self, _printer: &str, job: u32) -> Result<(), SpoolError> {
        let takes = self.state().deletes_for;
        std::thread::sleep(takes);
        let mut s = self.state();
        match s.cannot_delete.clone() {
            Some(e) => Err(e),
            None => {
                s.jobs.remove(&job).expect("a job that is there");
                s.deleted.push(job);
                Ok(())
            }
        }
    }

    fn printers(&self) -> Result<Vec<SystemPrinter>, SpoolError> {
        Ok(Vec::new())
    }

    fn default_printer(&self) -> Result<Option<String>, SpoolError> {
        Ok(None)
    }
}

impl Drawer for Windows {
    fn measure(
        &self,
        _printer: &str,
        _wanted_length: Option<u32>,
        _font: Option<&str>,
    ) -> Result<Measured, DrawError> {
        Ok(Measured {
            page: PageInfo {
                printable_w: 576,
                printable_h: 1000,
                dpi_x: 203,
                dpi_y: 203,
                custom_length: false,
            },
            physical_h: 1040,
            face: "Consolas".into(),
        })
    }

    fn draw(
        &self,
        _printer: &str,
        document: &str,
        _wanted_length: Option<u32>,
        _plan: &Plan,
        _face: &str,
        _go_on: &dyn Fn() -> bool,
    ) -> Result<u32, DrawError> {
        Ok(self.take(document))
    }
}

/// The service on this Windows, with a printer the settings name too.
fn on(windows: &Arc<Windows>) -> Router {
    let toml = support::windows("front", "POS-80", "base = \"80mm\"");
    let settings = Settings::from_toml_on(&toml, Platform::Windows).expect("test settings");
    let spooler: Arc<dyn Spooler> = windows.clone();
    let drawer: Arc<dyn Drawer> = windows.clone();
    let reg = Registry::start_with_drawer(&settings, Some(spooler), Some(drawer));
    print_service::api::router(reg)
}

async fn post(app: &Router, path: &str, body: &Value) -> (u16, Value) {
    let req = Request::post(path)
        .header("content-type", "application/json")
        .body(Body::from(serde_json::to_vec(body).unwrap()))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let code = resp.status().as_u16();
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
        .await
        .unwrap();
    (code, serde_json::from_slice(&bytes).expect("a JSON answer"))
}

/// The three ways a job gets into a Windows queue: a receipt as bytes, one that the driver draws, a
/// label.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Way {
    Bytes,
    Drawn,
    Label,
}

const WAYS: [Way; 3] = [Way::Bytes, Way::Drawn, Way::Label];

impl Way {
    fn path(self) -> &'static str {
        match self {
            Way::Bytes | Way::Drawn => "/v2/print",
            Way::Label => "/v2/label",
        }
    }

    /// A job of this name whose profile has `more`; it waits for `wait_ms`.
    fn job(self, job_id: &str, wait_ms: u64, more: Value) -> Value {
        let kind = match self {
            Way::Drawn => "windows_driver",
            Way::Bytes | Way::Label => "windows_raw",
        };
        let connection = json!({"kind": kind, "printer": "POS-80"});
        let mut profile = match self {
            Way::Label => json!({"language": "tspl"}),
            Way::Bytes | Way::Drawn => json!({"base": "80mm"}),
        };
        let more = more.as_object().unwrap().clone();
        profile.as_object_mut().unwrap().extend(more);
        let mut job = json!({"schema_version": 2, "mode": "wait", "wait_ms": wait_ms,
                             "job_id": job_id});
        let text = json!({"kind": "text", "text": "Tea"});
        match self {
            Way::Bytes | Way::Drawn => {
                job["printer"] = json!({"connection": connection, "profile": profile});
                job["items"] = json!([text]);
            }
            Way::Label => {
                job["printer"] = json!({"connection": connection, "label_profile": profile});
                let place = json!({"kind": "text", "text": "Tea", "font": "3", "x_mm": 1.0,
                                   "y_mm": 1.0});
                job["label"] = json!({"width_mm": 58.0, "height_mm": 40.0, "items": [place]});
            }
        }
        job
    }

    async fn print(self, app: &Router, job_id: &str, wait_ms: u64, more: Value) -> (u16, Value) {
        post(app, self.path(), &self.job(job_id, wait_ms, more)).await
    }
}

fn cancel() -> Value {
    json!({"queue_stuck_job": "cancel"})
}

fn checked() -> Value {
    json!({"check_before_print": true})
}

/// The outcome, the reason code and what was seen in the queue.
fn told(answer: &Value) -> [&str; 3] {
    ["outcome", "reason_code", "queue"].map(|key| answer[key].as_str().unwrap_or("-"))
}

fn text(answer: &Value) -> &str {
    answer["reason_text"].as_str().unwrap_or_default()
}

// ── before a job ─────────────────────────────────────────────────────────────

/// Each trouble a queue can show, and the reason it is told by.
const TROUBLES: [(u32, u32, &str); 8] = [
    (PRINTER_STATUS_PAUSED, 0, "queue_paused"),
    (PRINTER_STATUS_OFFLINE, 0, "queue_offline"),
    (0, PRINTER_ATTRIBUTE_WORK_OFFLINE, "queue_offline"),
    (PRINTER_STATUS_PAPER_OUT, 0, "queue_paper_out"),
    (PRINTER_STATUS_PAPER_JAM, 0, "queue_paper_jam"),
    (PRINTER_STATUS_DOOR_OPEN, 0, "queue_door_open"),
    (PRINTER_STATUS_ERROR, 0, "queue_error"),
    (
        PRINTER_STATUS_USER_INTERVENTION,
        0,
        "queue_user_intervention",
    ),
];

#[tokio::test]
async fn a_queue_in_trouble_gets_no_job_that_is_to_be_checked_and_every_other_one() {
    for way in WAYS {
        let windows = Windows::keeping(None);
        let app = on(&windows);
        for (n, (status, attributes, reason)) in TROUBLES.into_iter().enumerate() {
            windows.printer_is(status, attributes);
            let (code, a) = way.print(&app, &format!("c{n}"), 3000, checked()).await;
            assert_eq!(code, 503, "{way:?}: {a}");
            assert_eq!(told(&a), ["not_ready", "-", "-"], "{a}");
            let want = json!({"ready": "no", "reasons": [reason], "source": "windows_queue"});
            assert_eq!(a["status"], want, "{a}");
            assert!(text(&a).contains("\"POS-80\" is not ready: "), "{a}");
            assert_eq!(windows.handed().len(), n, "nothing was handed over");

            // Without the check it goes into the queue, as it always did.
            let (code, a) = way.print(&app, &format!("u{n}"), 3000, json!({})).await;
            assert_eq!((code, told(&a)), (200, ["printed", "-", "delivered"]));
        }
        // Put right, the same job is no repeat: it was never handed over.
        windows.printer_is(0, 0);
        let (code, a) = way.print(&app, "c0", 3000, checked()).await;
        assert_eq!((code, told(&a)), (200, ["printed", "-", "delivered"]));
        assert!(a["duplicate"].is_null(), "{a}");
        assert_eq!(windows.handed().last().unwrap(), "c0");
    }
}

/// Many drivers say nothing at all, and a queue may not answer: neither is a reason to hold a job back.
#[tokio::test]
async fn a_queue_that_says_nothing_gets_the_checked_job() {
    let busy = PRINTER_STATUS_PRINTING | PRINTER_STATUS_TONER_LOW | PRINTER_STATUS_POWER_SAVE;
    let says = |status| {
        Ok(PrinterView {
            status,
            attributes: 0,
        })
    };
    let silent = Err(SpoolError::new("GetPrinterW", 5, "Access is denied."));
    for (n, printer) in [says(0), says(busy), silent].into_iter().enumerate() {
        let windows = Windows::keeping(None);
        windows.state().printer = printer;
        let app = on(&windows);
        for way in WAYS {
            let id = format!("{way:?}-{n}");
            let (code, a) = way.print(&app, &id, 3000, checked()).await;
            assert_eq!((code, told(&a)), (200, ["printed", "-", "delivered"]));
        }
        assert_eq!(windows.handed().len(), WAYS.len());
    }
}

// ── after the job was handed over ────────────────────────────────────────────

#[tokio::test]
async fn a_job_that_leaves_the_queue_or_is_marked_printed_is_delivered() {
    for way in WAYS {
        for stuck in [json!({}), cancel()] {
            let windows = Windows::keeping(Some(JOB_STATUS_PRINTING));
            windows.state().leaves_after = Some(3);
            let (code, a) = way.print(&on(&windows), "a", 5000, stuck.clone()).await;
            assert_eq!((code, told(&a)), (200, ["printed", "-", "delivered"]));
            assert!(a["reason_text"].is_null(), "{a}");
            assert_eq!(windows.state().looks, 4);

            // Printed, and kept in the queue by its settings.
            let kept = JOB_STATUS_PRINTED | JOB_STATUS_RETAINED;
            let windows = Windows::keeping(Some(kept));
            let (code, a) = way.print(&on(&windows), "a", 5000, stuck).await;
            assert_eq!((code, told(&a)), (200, ["printed", "-", "delivered"]));
            assert!(windows.deleted().is_empty());
        }
    }
}

#[tokio::test]
async fn a_job_in_an_error_state_is_failed_and_stays_in_the_queue() {
    for (n, (flag, reason, word)) in [
        (JOB_STATUS_ERROR, "queue_error", "error"),
        (JOB_STATUS_BLOCKED_DEVQ, "queue_error", "blocked"),
        (JOB_STATUS_OFFLINE, "queue_offline", "offline"),
        (JOB_STATUS_PAPEROUT, "queue_paper_out", "paper out"),
        (
            JOB_STATUS_USER_INTERVENTION,
            "queue_user_intervention",
            "user intervention",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let way = WAYS[n % WAYS.len()];
        let windows = Windows::keeping(Some(flag | JOB_STATUS_PRINTING));
        let app = on(&windows);
        let begun = Instant::now();
        let (code, a) = way.print(&app, "a", 20_000, json!({})).await;
        assert_eq!((code, told(&a)), (502, ["failed", reason, "stuck"]), "{a}");
        // Not at the first glimpse, and long before the wait is over.
        let took = begun.elapsed();
        assert!(took >= Duration::from_secs(1), "{took:?}");
        assert!(took < Duration::from_secs(10), "{took:?}");
        for part in [
            "shown for 1.",
            word,
            "The queue holds the job: it may print when the printer is put right",
        ] {
            assert!(text(&a).contains(part), "{part:?} is not in {a}");
        }
        // Asked for again it is the same job, and it is never handed over twice.
        let (_, a) = way.print(&app, "a", 20_000, json!({})).await;
        assert_eq!(told(&a), ["failed", reason, "stuck"], "{a}");
        assert_eq!(a["duplicate"], true, "{a}");
        // The paper is put in, and the receipt comes out.
        windows.state().jobs.remove(&OURS).expect("left there");
        let (code, a) = way.print(&app, "a", 20_000, json!({})).await;
        assert_eq!((code, told(&a)), (200, ["printed", "-", "delivered"]));
        assert_eq!(windows.handed(), ["a"]);
        assert!(windows.deleted().is_empty());
    }
}

#[tokio::test]
async fn a_job_that_outlives_the_wait_is_waiting_whatever_one_glimpse_showed() {
    for (status, words) in [
        (JOB_STATUS_PRINTING, "printing"),
        (JOB_STATUS_PAUSED, "paused"),
        // Too short a wait to call it a trouble.
        (JOB_STATUS_PAPEROUT, "paper out"),
    ] {
        for way in WAYS {
            let windows = Windows::keeping(Some(status));
            let (code, a) = way.print(&on(&windows), "a", 400, json!({})).await;
            assert_eq!(code, 202, "{a}");
            assert_eq!(told(&a), ["accepted_not_finished", "-", "waiting"]);
            assert_eq!(text(&a), format!("still in the Windows queue: {words}"));
            assert_eq!(windows.numbers(), [100, OURS, 102]);
        }
    }
}

#[tokio::test]
async fn a_job_that_somebody_deletes_in_the_queue_is_not_known_to_be_printed() {
    let windows = Windows::keeping(Some(JOB_STATUS_DELETING | JOB_STATUS_ERROR));
    windows.state().leaves_after = Some(2);
    let app = on(&windows);
    for stuck in [json!({}), cancel()] {
        let windows = Windows::keeping(Some(JOB_STATUS_DELETING | JOB_STATUS_ERROR));
        windows.state().leaves_after = Some(2);
        let (code, a) = Way::Bytes.print(&on(&windows), "a", 3000, stuck).await;
        assert_eq!(code, 202, "{a}");
        assert_eq!(told(&a), ["accepted_not_finished", "-", "deleted"]);
        assert!(windows.deleted().is_empty());
    }
    // Version 1 gives the same words, and nothing beside them.
    let job = support::job("front", "wait", json!([{"kind": "text", "text": "Tea"}]));
    let (code, a) = post(&app, "/v1/print", &job).await;
    assert_eq!((code, a["queue"].is_null()), (202, true), "{a}");
    assert!(text(&a).contains("whether it was printed is not known"));
}

// ── queue_stuck_job = "cancel" ───────────────────────────────────────────────

#[tokio::test]
async fn cancel_deletes_the_stuck_job_and_only_that_one() {
    for way in WAYS {
        let windows = Windows::keeping(Some(JOB_STATUS_PAPEROUT));
        let app = on(&windows);
        let (code, a) = way.print(&app, "a", 20_000, cancel()).await;
        let want = ["failed", "queue_paper_out", "cancelled"];
        assert_eq!((code, told(&a)), (502, want), "{a}");
        for part in ["paper out", "deleted it from the queue", "may be on paper"] {
            assert!(text(&a).contains(part), "{part:?} is not in {a}");
        }
        assert_eq!(windows.deleted(), [OURS]);
        assert_eq!(windows.numbers(), OTHERS);

        // It is not there any more, and still nobody is told that it printed: by whatever setting the
        // same job is asked for again, waited for or not.
        for (stuck, mode) in [(cancel(), "wait"), (json!({}), "wait"), (cancel(), "queue")] {
            let mut again = way.job("a", 3000, stuck);
            again["mode"] = json!(mode);
            let (_, a) = post(&app, way.path(), &again).await;
            assert_eq!(told(&a), want, "{mode}: {a}");
            assert_eq!(a["duplicate"], true, "{a}");
        }
        assert_eq!(windows.handed(), ["a"]);
        assert_eq!(windows.deleted(), [OURS]);

        // Another job is another job.
        windows.state().arrives = None;
        let (code, _) = way.print(&app, "b", 3000, cancel()).await;
        assert_eq!(code, 200);
    }
}

/// A caller of version 1 that repeats the job by its id is told that it failed too, in its own words.
#[tokio::test]
async fn a_cancelled_job_is_failed_for_version_1_too() {
    let windows = Windows::keeping(Some(JOB_STATUS_PAPEROUT));
    let app = on(&windows);
    Way::Bytes.print(&app, "a", 20_000, cancel()).await;
    for mode in ["wait", "queue"] {
        let mut job = support::job("front", mode, json!([{"kind": "text", "text": "Tea"}]));
        job["job_id"] = json!("a");
        let (_, a) = post(&app, "/v1/print", &job).await;
        assert_eq!(told(&a), ["failed", "device_connect", "-"], "{a}");
        assert!(text(&a).contains("deleted it from the queue"), "{a}");
        assert_eq!(a["duplicate"], true, "{a}");
    }
    assert_eq!(windows.handed(), ["a"]);
}

#[tokio::test]
async fn cancel_deletes_a_job_that_outlives_the_wait() {
    for (status, words) in [
        (0, "the wait ran out"),
        (JOB_STATUS_PAUSED, "still in the Windows queue: paused"),
    ] {
        let windows = Windows::keeping(Some(status));
        let (code, a) = Way::Drawn.print(&on(&windows), "a", 400, cancel()).await;
        let want = ["failed", "queue_job_cancelled", "cancelled"];
        assert_eq!((code, told(&a)), (502, want), "{a}");
        assert!(text(&a).starts_with(words), "{a}");
        assert_eq!(windows.deleted(), [OURS]);
        assert_eq!(windows.numbers(), OTHERS);
    }
}

/// The numbers of a queue begin again some day: a job by our number that is called otherwise is not
/// ours.
#[tokio::test]
async fn cancel_leaves_a_job_of_another_name_alone() {
    let windows = Windows::keeping(None);
    let theirs = view(JOB_STATUS_ERROR, "their invoice");
    windows.state().jobs.insert(OURS, theirs);
    let (code, a) = Way::Bytes.print(&on(&windows), "a", 400, cancel()).await;
    assert_eq!(code, 202, "{a}");
    assert_eq!(told(&a), ["accepted_not_finished", "-", "waiting"]);
    assert!(text(&a).contains("\"their invoice\""), "{a}");
    assert!(windows.deleted().is_empty());
    assert_eq!(windows.numbers(), [100, OURS, 102]);
}

#[tokio::test]
async fn a_job_that_windows_does_not_let_delete_is_answered_as_a_job_left_there() {
    let windows = Windows::keeping(Some(JOB_STATUS_ERROR));
    let denied = SpoolError::new("SetJobW", 5, "Access is denied.");
    windows.state().cannot_delete = Some(denied);
    let app = on(&windows);
    let (code, a) = Way::Bytes.print(&app, "a", 20_000, cancel()).await;
    assert_eq!((code, told(&a)), (502, ["failed", "queue_error", "stuck"]));
    for part in ["may print", "could not delete it: SetJobW failed"] {
        assert!(text(&a).contains(part), "{part:?} is not in {a}");
    }
    // It may be asked for again, and is deleted then.
    windows.state().cannot_delete = None;
    let (_, a) = Way::Bytes.print(&app, "a", 400, cancel()).await;
    assert_eq!(told(&a), ["failed", "queue_job_cancelled", "cancelled"]);
    assert_eq!(windows.handed(), ["a"]);
}

/// The answer does not wait for a print system that hangs, and what it does later is known later.
#[tokio::test]
async fn a_slow_deletion_is_said_to_be_asked_for_and_remembered_when_it_is_done() {
    let windows = Windows::keeping(Some(JOB_STATUS_PRINTING));
    windows.state().deletes_for = Duration::from_millis(3500);
    let app = on(&windows);
    let begun = Instant::now();
    let (code, a) = Way::Bytes.print(&app, "a", 300, cancel()).await;
    assert!(begun.elapsed() < Duration::from_millis(3300), "{a}");
    assert_eq!(code, 202, "{a}");
    assert_eq!(told(&a), ["accepted_not_finished", "-", "waiting"]);
    assert!(text(&a).contains("has not answered within 2000 ms"), "{a}");
    let (_, a) = Way::Bytes.print(&app, "a", 8000, json!({})).await;
    assert_eq!(told(&a), ["failed", "queue_job_cancelled", "cancelled"]);
    assert_eq!(windows.deleted(), [OURS]);
}

/// Two requests for one job, both with `cancel`: it is deleted once, and both are told so.
#[tokio::test]
async fn two_requests_for_one_job_are_told_the_same() {
    let windows = Windows::keeping(Some(JOB_STATUS_PRINTING));
    windows.state().deletes_for = Duration::from_millis(300);
    let app = on(&windows);
    let (a, b) = tokio::join!(
        Way::Bytes.print(&app, "a", 500, cancel()),
        Way::Bytes.print(&app, "a", 600, cancel()),
    );
    let want = ["failed", "queue_job_cancelled", "cancelled"];
    assert_eq!((told(&a.1), told(&b.1)), (want, want));
    assert_eq!(windows.handed(), ["a"]);
    assert_eq!(windows.deleted(), [OURS]);
}

#[tokio::test]
async fn a_job_is_deleted_though_its_caller_went_away() {
    let windows = Windows::keeping(Some(JOB_STATUS_PRINTING));
    let app = on(&windows);
    let print = Way::Bytes.print(&app, "a", 800, cancel());
    let gone = tokio::time::timeout(Duration::from_millis(300), print).await;
    assert!(gone.is_err());
    let until = Instant::now() + Duration::from_secs(10);
    while windows.deleted().is_empty() {
        assert!(Instant::now() < until, "it was never deleted");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(windows.numbers(), OTHERS);
}

/// Nobody waits for a job in `queue` mode, and a raw job has no profile: both stay.
#[tokio::test]
async fn a_job_nobody_waits_for_and_a_raw_one_are_left_in_the_queue() {
    let windows = Windows::keeping(Some(JOB_STATUS_ERROR));
    let app = on(&windows);
    let mut job = Way::Bytes.job("a", 400, cancel());
    job["mode"] = json!("queue");
    let (code, a) = post(&app, "/v2/print", &job).await;
    assert_eq!((code, told(&a)), (200, ["queued", "-", "-"]), "{a}");
    let raw = json!({"schema_version": 2, "mode": "wait", "wait_ms": 400, "job_id": "b",
                     "connection": {"kind": "windows_raw", "printer": "POS-80"},
                     "data": "G0A="});
    let (code, a) = post(&app, "/v2/raw", &raw).await;
    assert_eq!(code, 202, "{a}");
    assert_eq!(told(&a), ["accepted_not_finished", "-", "waiting"]);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(windows.deleted().is_empty());
    assert_eq!(windows.numbers(), [100, OURS, 102, 103]);
}

// ── a look ───────────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_look_shows_the_queue_and_never_calls_a_silent_one_ready() {
    let windows = Windows::keeping(None);
    let app = on(&windows);
    for kind in ["windows_raw", "windows_driver"] {
        let look = json!({"schema_version": 2, "printer": {
            "connection": {"kind": kind, "printer": "POS-80"}, "profile": {"base": "80mm"}}});
        for (status, flags) in [
            (0, json!([])),
            (
                PRINTER_STATUS_PRINTING | PRINTER_STATUS_TONER_LOW,
                json!(["printing", "toner low"]),
            ),
        ] {
            windows.printer_is(status, 0);
            let (code, st) = post(&app, "/v2/look", &look).await;
            assert_eq!(code, 200, "{st}");
            let want = json!({"ready": "unknown", "reasons": [], "source": "windows_queue"});
            assert_eq!(st["status"], want, "{st}");
            assert_eq!(st["windows_queue"], json!({"flags": flags, "jobs": 2}));
            let words = st["state_text"].as_str().unwrap();
            assert!(words.contains("does not mean that the printer is ready"));
        }
        for (status, attributes, reason) in TROUBLES {
            windows.printer_is(status | PRINTER_STATUS_BUSY, attributes);
            let (_, st) = post(&app, "/v2/look", &look).await;
            let want = json!({"ready": "no", "reasons": [reason], "source": "windows_queue"});
            assert_eq!(st["status"], want, "{st}");
            assert_eq!(st["state"], "not_ready", "{st}");
            let shown = st["windows_queue"]["flags"].as_array().unwrap();
            assert_eq!((shown.len(), &shown[1]), (2, &json!("busy")), "{st}");
        }
        // One that cannot be read says nothing.
        let denied = SpoolError::new("GetPrinterW", 5, "Access is denied.");
        windows.state().printer = Err(denied);
        let (_, st) = post(&app, "/v2/look", &look).await;
        assert_eq!(st["state"], "unreachable", "{st}");
        assert_eq!(st["status"]["source"], "none", "{st}");
        assert!(st["windows_queue"].is_null(), "{st}");
    }
}

#[tokio::test]
async fn the_service_says_that_it_reads_a_windows_queue() {
    let app = on(&Windows::keeping(None));
    let req = Request::get("/v2/about").body(Body::empty()).unwrap();
    let resp = app.oneshot(req).await.unwrap();
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
        .await
        .unwrap();
    let about: Value = serde_json::from_slice(&bytes).unwrap();
    let features = about["features"].as_array().unwrap();
    assert!(features.contains(&json!("windows_queue")), "{about}");
}
