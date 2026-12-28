//! USB printers that go wrong at the worst moment, on a fake of the system's calls: one that is slow to
//! say how it is, one that is pulled out or takes another's place between two calls, one that two
//! requests describe in two ways.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::Request;
use axum::Router;
use print_service::printers::{Registry, Systems};
use print_service::serial::{Fault, Lines, SerialError, SerialPort, Step};
use print_service::usb::{UsbDevice, UsbSystem};
use print_service::Settings;
use serde_json::{json, Value};
use tower::ServiceExt;

const SOON: Duration = Duration::from_secs(20);
/// The time a job has where a test waits for it to run out.
const SHORT: Duration = Duration::from_millis(300);

/// The port status of a printer that is well, and of one without paper.
const WELL: u8 = 0x18;
const NO_PAPER: u8 = 0x38;

/// How a write fails on a handle whose printer is gone.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Gone {
    #[default]
    AtOnce,
    /// The system says that the time was out, long before it is.
    AsTimedOut,
    /// Not at all until the time is out.
    AtTheDeadline,
}

#[derive(Default)]
struct Seen {
    printers: Vec<UsbDevice>,
    /// How many times they were plugged in anew: a handle is good until the next time.
    plugged: usize,
    /// Plugged in as soon as the list was given once more.
    after_the_list: Option<Vec<UsbDevice>>,
    /// Plugged in as soon as a job is being written.
    at_the_write: Option<Vec<UsbDevice>>,
    gone: Gone,
    port_status: Option<u8>,
    /// How long the printer takes to say it.
    status_takes: Duration,
    /// Another program has every printer open.
    held: bool,
    opened: usize,
    /// What is open now: the path, and [`Seen::plugged`] of its open.
    open: Vec<(String, usize)>,
    /// Writes on a handle whose printer was gone.
    in_vain: usize,
    written: Vec<String>,
}

impl Seen {
    fn plug(&mut self, printers: Vec<UsbDevice>) {
        self.printers = printers;
        self.plugged += 1;
    }
}

#[derive(Clone, Default)]
struct Usb(Arc<Mutex<Seen>>);

impl Usb {
    fn with<T>(&self, f: impl FnOnce(&mut Seen) -> T) -> T {
        f(&mut self.0.lock().unwrap())
    }

    fn plug(&self, printers: &[UsbDevice]) {
        self.with(|s| s.plug(printers.to_vec()));
    }

    /// Until every call has come back and nothing is open.
    async fn closed(&self) {
        let until = Instant::now() + SOON;
        while self.with(|s| !s.open.is_empty()) {
            assert!(Instant::now() < until, "a printer is still open");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
}

struct Open(Usb, (String, usize));

impl Open {
    fn there(&self) -> Result<(), SerialError> {
        let there = self.0.with(|s| s.plugged == self.1 .1);
        let gone = SerialError::new(Step::Write, Fault::Failed, "no such device");
        there.then_some(()).ok_or(gone)
    }
}

impl UsbSystem for Usb {
    fn list(&self) -> Result<Vec<UsbDevice>, String> {
        Ok(self.with(|s| {
            let now = s.printers.clone();
            if let Some(next) = s.after_the_list.take() {
                s.plug(next);
            }
            now
        }))
    }

    fn open(&self, path: &str) -> Result<Box<dyn SerialPort>, SerialError> {
        let open = self.with(|s| {
            let open = (path.to_string(), s.plugged);
            if s.held || s.open.contains(&open) {
                return Err(SerialError::new(Step::Open, Fault::Busy, "error 5"));
            }
            s.opened += 1;
            s.open.push(open.clone());
            Ok(open)
        })?;
        Ok(Box::new(Open(self.clone(), open)))
    }
}

impl SerialPort for Open {
    fn write(&mut self, bytes: &[u8], deadline: Instant) -> Result<(), SerialError> {
        self.0.with(|s| {
            if let Some(next) = s.at_the_write.take() {
                s.plug(next);
            }
        });
        let Err(gone) = self.there() else {
            let text = String::from_utf8_lossy(bytes).into_owned();
            self.0.with(|s| s.written.push(text));
            return Ok(());
        };
        let how = self.0.with(|s| {
            s.in_vain += 1;
            s.gone
        });
        if how == Gone::AtTheDeadline {
            std::thread::sleep(deadline.saturating_duration_since(Instant::now()));
        }
        match how {
            Gone::AtOnce => Err(gone),
            Gone::AsTimedOut | Gone::AtTheDeadline => Err(SerialError::timed_out(Step::Write)),
        }
    }

    fn drain(&mut self, _deadline: Instant) -> Result<(), SerialError> {
        Ok(())
    }

    fn lines(&self) -> Result<Lines, SerialError> {
        Ok(Lines::default())
    }

    fn forget_input(&mut self) -> Result<(), SerialError> {
        Ok(())
    }

    fn read(&mut self, _deadline: Instant) -> Result<Option<u8>, SerialError> {
        Ok(None)
    }

    fn port_status(&self) -> Result<Option<u8>, SerialError> {
        std::thread::sleep(self.0.with(|s| s.status_takes));
        self.there()?;
        Ok(self.0.with(|s| s.port_status))
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        self.0.with(|s| s.open.retain(|p| *p != self.1));
    }
}

fn printer(serial: &str, socket: &str, path: &str) -> UsbDevice {
    UsbDevice {
        vendor_id: 0x04B8,
        product_id: 0x0202,
        serial: Some(serial.into()),
        port_path: Some(socket.into()),
        id: None,
        path: Some(path.into()),
    }
}

/// A service whose jobs have little time.
fn hurried(usb: &Usb) -> Router {
    let systems = Systems {
        usb: Some(Arc::new(usb.clone())),
        ..Systems::this()
    };
    let settings = Settings {
        write_timeout: SHORT,
        allow_inline_printer: true,
        ..Settings::default()
    };
    print_service::api::router(Registry::start_on(&settings, systems))
}

async fn post(app: &Router, path: &str, body: &Value) -> (u16, Value) {
    let req = Request::post(path)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let code = resp.status().as_u16();
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20).await;
    (
        code,
        serde_json::from_slice(&bytes.unwrap()).expect("a JSON answer"),
    )
}

/// The printer with these fields more.
fn epson(more: Value) -> Value {
    let mut c = json!({"kind": "usb", "vendor_id": 0x04B8, "product_id": 0x0202});
    for (key, value) in more.as_object().unwrap() {
        c[key] = value.clone();
    }
    c
}

async fn job(app: &Router, connection: &Value, checked: bool) -> (u16, Value) {
    let profile = json!({"base": "80mm", "check_before_print": checked});
    let printer = json!({"connection": connection, "profile": profile});
    let items = json!([{"kind": "text", "text": "Tea"}]);
    let body = json!({"schema_version": 2, "mode": "wait", "printer": printer, "items": items});
    post(app, "/v2/print", &body).await
}

async fn printed(app: &Router, connection: &Value) {
    let (code, a) = job(app, connection, false).await;
    assert_eq!((code, a["outcome"].as_str()), (200, Some("printed")), "{a}");
}

/// The job fails with this reason; its text.
async fn failed(app: &Router, connection: &Value, checked: bool, reason: &str) -> String {
    let (code, a) = job(app, connection, checked).await;
    let had = (code, a["outcome"].as_str(), a["reason_code"].as_str());
    assert_eq!(had, (502, Some("failed"), Some(reason)), "{a}");
    a["reason_text"].as_str().unwrap().to_string()
}

async fn looked(app: &Router, connection: &Value) -> Value {
    let printer = json!({"connection": connection, "profile": {"base": "80mm"}});
    let body = json!({"schema_version": 2, "printer": printer});
    post(app, "/v2/look", &body).await.1
}

// ── the time of a job ────────────────────────────────────────────────────────

/// The property: a job whose caller was told `device_timeout` with nothing sent does not reach the
/// printer afterwards, however late the printer says how it is. Its caller sends it again.
#[tokio::test]
async fn a_job_that_was_given_up_never_reaches_the_printer() {
    for keep in [false, true] {
        // Within the time the service still waits for the call after the deadline, and past it.
        for takes in [SHORT + Duration::from_millis(100), SHORT * 5] {
            let usb = Usb::default();
            usb.plug(&[printer("J1", "1-1", "lp0")]);
            usb.with(|s| s.port_status = Some(WELL));
            let app = hurried(&usb);
            let hold = if keep { "keep_open" } else { "per_job" };
            let to = epson(json!({"hold": hold}));
            printed(&app, &to).await;
            usb.with(|s| s.status_takes = takes);
            let text = failed(&app, &to, true, "device_timeout").await;
            // The call that was given up is back when the printer is closed.
            usb.closed().await;
            let written = usb.with(|s| s.written.len());
            assert_eq!(written, 1, "keep {keep}, {takes:?}: {text}");
            assert!(!text.contains("may be on paper"), "{text}");
        }
    }
}

// ── a printer that is not there any more ─────────────────────────────────────

/// Whatever the dead handle would have said, nothing is written to it: the printer is looked for.
#[tokio::test]
async fn a_kept_printer_that_was_moved_is_opened_anew_before_the_first_byte() {
    for gone in [Gone::AtOnce, Gone::AsTimedOut, Gone::AtTheDeadline] {
        let usb = Usb::default();
        usb.plug(&[printer("J1", "1-1", "lp0")]);
        usb.with(|s| s.gone = gone);
        let app = hurried(&usb);
        let kept = epson(json!({"serial": "J1", "hold": "keep_open"}));
        printed(&app, &kept).await;
        usb.plug(&[printer("J1", "1-2", "lp1")]);
        printed(&app, &kept).await;
        let seen = usb.with(|s| (s.in_vain, s.opened, s.written.len(), s.open.len()));
        assert_eq!(seen, (0, 2, 2, 1), "{gone:?}");
        usb.plug(&[]);
        let text = failed(&app, &kept, false, "device_connect").await;
        assert!(text.contains("no such printer is connected"), "{text}");
    }
}

/// It is pulled out in the very moment of the first write, which takes nothing and calls that a time
/// that was out. The job is sent once more, and once only.
#[tokio::test]
async fn a_first_write_that_finds_the_printer_gone_is_made_once_more() {
    for gone in [Gone::AtOnce, Gone::AsTimedOut] {
        let usb = Usb::default();
        usb.plug(&[printer("J1", "1-1", "lp0")]);
        usb.with(|s| s.gone = gone);
        let app = hurried(&usb);
        let kept = epson(json!({"serial": "J1", "hold": "keep_open"}));
        printed(&app, &kept).await;
        usb.with(|s| s.at_the_write = Some(vec![printer("J1", "1-2", "lp1")]));
        printed(&app, &kept).await;
        let seen = usb.with(|s| (s.in_vain, s.opened, s.written.len()));
        assert_eq!(seen, (1, 2, 2), "{gone:?}");
        // A printer opened for the job is not opened again.
        usb.with(|s| s.at_the_write = Some(vec![printer("J1", "1-1", "lp0")]));
        let once = epson(json!({"serial": "J1", "hold": "per_job"}));
        printed(&app, &once).await;
        usb.closed().await;
        usb.with(|s| s.at_the_write = Some(vec![printer("J1", "1-2", "lp1")]));
        let opened = usb.with(|s| s.opened);
        failed(&app, &once, false, "device_write").await;
        assert_eq!(usb.with(|s| s.opened), opened + 1, "{gone:?}");
    }
}

/// Between the list and the open the printer was pulled out and another one got its file.
#[tokio::test]
async fn a_printer_that_took_the_place_of_another_gets_nothing_of_its_job() {
    let usb = Usb::default();
    usb.plug(&[printer("J1", "1-1", "lp0")]);
    usb.with(|s| s.after_the_list = Some(vec![printer("J2", "1-2", "lp0")]));
    let app = hurried(&usb);
    let to = epson(json!({"serial": "J1"}));
    let (code, a) = job(&app, &to, false).await;
    assert_eq!(usb.with(|s| s.written.clone()), [""; 0], "{a}");
    assert_eq!(
        (code, a["reason_code"].as_str()),
        (502, Some("usb_open_failed")),
        "{a}"
    );
    let text = a["reason_text"].as_str().unwrap();
    assert!(text.contains("changed while it was opened"), "{text}");
    usb.closed().await;
}

/// The printer was put back where it was and got the same file: only the old handle knows. What the
/// new one says is told.
#[tokio::test]
async fn a_look_does_not_believe_an_old_handle() {
    let usb = Usb::default();
    let mine = printer("J1", "1-1", "lp0");
    usb.plug(std::slice::from_ref(&mine));
    usb.with(|s| s.port_status = Some(WELL));
    let app = hurried(&usb);
    let kept = epson(json!({"serial": "J1", "hold": "keep_open"}));
    printed(&app, &kept).await;
    assert_eq!(looked(&app, &kept).await["status"]["ready"], "yes");
    usb.plug(&[mine]);
    usb.with(|s| s.port_status = Some(NO_PAPER));
    let st = looked(&app, &kept).await;
    let want = json!({"ready": "no", "reasons": ["paper_out"], "source": "usb_port_status"});
    assert_eq!(st["status"], want, "{st}");
    assert_eq!(usb.with(|s| (s.opened, s.open.len())), (2, 0));
}

// ── one printer, two descriptions ────────────────────────────────────────────

#[tokio::test]
async fn a_printer_described_in_two_ways_is_not_said_to_be_another_programs() {
    let by_model = (json!({}), "USB printer 04b8:0202");
    let by_serial = (json!({"serial": "J1"}), "(serial number J1)");
    let by_socket = (json!({"port_path": "1-1"}), "(socket 1-1)");
    for (first, second) in [
        (&by_model, &by_serial),
        (&by_serial, &by_model),
        (&by_serial, &by_socket),
    ] {
        let usb = Usb::default();
        usb.plug(&[printer("J1", "1-1", "lp0")]);
        let app = hurried(&usb);
        let mut kept = epson(first.0.clone());
        kept["hold"] = json!("keep_open");
        printed(&app, &kept).await;
        let text = failed(&app, &epson(second.0.clone()), false, "usb_described_twice").await;
        assert!(text.contains("described in two ways"), "{text}");
        assert!(text.contains(first.1), "{text}");
        assert!(!text.contains("another program"), "{text}");
        let st = looked(&app, &epson(second.0.clone())).await;
        assert_eq!(st["state"], "unknown", "{st}");
        assert!(
            st["state_text"].as_str().unwrap().contains("in two ways"),
            "{st}"
        );
        // The one that has it prints on, and gives it back.
        printed(&app, &epson(first.0.clone())).await;
        printed(&app, &epson(second.0.clone())).await;
        assert_eq!(usb.with(|s| s.written.len()), 3);

        usb.with(|s| s.held = true);
        let text = failed(&app, &epson(second.0.clone()), false, "device_busy").await;
        assert!(text.contains("held by another program"), "{text}");
    }
}

// ── version 1 ────────────────────────────────────────────────────────────────

/// Its answers are what they were before the service had these two: it does not know the words.
#[tokio::test]
async fn version_1_does_not_know_the_methods_of_version_2() {
    let app = hurried(&Usb::default());
    for method in ["serial", "usb"] {
        let printer = json!({"method": method, "address": "192.0.2.10:9100", "base": "80mm"});
        let items = json!([{"kind": "text", "text": "Tea"}]);
        let body = json!({"schema_version": 1, "mode": "wait", "printer": printer, "items": items});
        let (code, a) = post(&app, "/v1/print", &body).await;
        assert_eq!(
            (code, a["reason_code"].as_str()),
            (400, Some("bad_printer")),
            "{a}"
        );
        let text = format!(
            "printer: unknown variant `{method}`, expected one of `escpos_tcp`, `file`, \
             `windows_raw`, `windows_driver`"
        );
        assert_eq!(a["reason_text"], text);
    }
}
