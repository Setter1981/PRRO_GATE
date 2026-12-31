//! Version 2 against USB printers, without one: a fake of the system's calls behind the service's own
//! seam. Which printer of several gets a job, and what is said when that cannot be told, is driven
//! over generated cases in `tests/fuzz/usb.rs`; whether a printer is ready, in `tests/fuzz/status.rs`.

mod support;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::Request;
use axum::Router;
use print_contract::v2;
use print_service::printers::{Registry, Systems};
use print_service::serial::{Fault, Lines, SerialError, SerialPort, Step};
use print_service::usb::{UsbDevice, UsbSystem};
use print_service::Settings;
use serde_json::{json, Value};
use support::StubPrinter;
use tower::ServiceExt;

const SOON: Duration = Duration::from_secs(20);

/// The port status of a printer that is well, and of one without paper.
const WELL: u8 = 0x18;
const NO_PAPER: u8 = 0x38;

#[derive(Default)]
struct Seen {
    printers: Vec<UsbDevice>,
    /// How many times they were plugged in anew.
    plugged: usize,
    port_status: Option<u8>,
    /// How many opens went through.
    opened: usize,
    /// What is open now: the path, and [`Seen::plugged`] of its open.
    open: Vec<(String, usize)>,
    /// The bytes of each write, and by which path.
    written: Vec<(String, Vec<u8>)>,
}

/// The USB printers of the fake system. An open one is good until they are plugged in anew.
#[derive(Clone, Default)]
struct Usb(Arc<Mutex<Seen>>);

impl Usb {
    fn with<T>(&self, f: impl FnOnce(&mut Seen) -> T) -> T {
        f(&mut self.0.lock().unwrap())
    }

    fn connected(&self, printers: &[UsbDevice]) {
        self.with(|s| {
            s.printers = printers.to_vec();
            s.plugged += 1;
        });
    }

    /// The paths by which something was written, in order.
    fn by(&self) -> Vec<String> {
        self.with(|s| s.written.iter().map(|w| w.0.clone()).collect())
    }
}

/// An open printer, as [`Seen::open`] has it.
struct Open(Usb, (String, usize));

impl UsbSystem for Usb {
    fn list(&self) -> Result<Vec<UsbDevice>, String> {
        Ok(self.with(|s| s.printers.clone()))
    }

    fn open(&self, path: &str) -> Result<Box<dyn SerialPort>, SerialError> {
        let open = self.with(|s| {
            let open = (path.to_string(), s.plugged);
            let error = |fault, text: &str| Err(SerialError::new(Step::Open, fault, text));
            if path == "broken" {
                error(Fault::Failed, "error 31")
            } else if s.open.contains(&open) {
                error(Fault::Busy, "error 5")
            } else {
                s.opened += 1;
                s.open.push(open.clone());
                Ok(open)
            }
        })?;
        Ok(Box::new(Open(self.clone(), open)))
    }
}

impl SerialPort for Open {
    fn write(&mut self, bytes: &[u8], _deadline: Instant) -> Result<(), SerialError> {
        self.port_status()?;
        let job = (self.1 .0.clone(), bytes.to_vec());
        self.0.with(|s| s.written.push(job));
        Ok(())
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
        self.0.with(|s| {
            let gone = SerialError::new(Step::Write, Fault::Failed, "no such device");
            let there = s.plugged == self.1 .1;
            there.then_some(s.port_status).ok_or(gone)
        })
    }

    fn device_id(&self) -> Option<String> {
        Some("MFG:ACME;MDL:58-B;".into())
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        self.0.with(|s| s.open.retain(|p| *p != self.1));
    }
}

fn printer(serial: Option<&str>, socket: &str, path: Option<&str>) -> UsbDevice {
    UsbDevice {
        vendor_id: 0x04B8,
        product_id: 0x0202,
        serial: serial.map(String::from),
        port_path: Some(socket.into()),
        id: None,
        path: path.map(String::from),
    }
}

fn service(usb: Option<&Usb>) -> Router {
    let systems = Systems {
        usb: usb.map(|u| Arc::new(u.clone()) as Arc<dyn UsbSystem>),
        ..Systems::this()
    };
    let settings = Settings {
        allow_local_described_printers: true,
        ..Settings::default()
    };
    let reg = Registry::start_on(&settings, systems);
    print_service::api::router(reg)
}

async fn send(app: &Router, req: Request<Body>) -> (u16, Value) {
    let resp = app.clone().oneshot(req).await.unwrap();
    let code = resp.status().as_u16();
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20).await;
    let answer = serde_json::from_slice(&bytes.unwrap());
    (code, answer.expect("a JSON answer"))
}

async fn get(app: &Router, path: &str) -> Value {
    let (code, a) = send(app, Request::get(path).body(Body::empty()).unwrap()).await;
    assert_eq!(code, 200, "{a}");
    a
}

async fn post(app: &Router, path: &str, body: &Value) -> (u16, Value) {
    let req = Request::post(path)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    send(app, req).await
}

/// The printer with these fields more.
fn epson(more: Value) -> Value {
    let mut c = json!({"kind": "usb", "vendor_id": 0x04B8, "product_id": 0x0202});
    for (key, value) in more.as_object().unwrap() {
        c[key] = value.clone();
    }
    c
}

fn look(connection: &Value, profile: Value) -> Value {
    let printer = json!({"connection": connection, "profile": profile});
    json!({"schema_version": 2, "printer": printer})
}

fn job(connection: &Value, profile: Value) -> Value {
    let mut body = look(connection, profile);
    body["mode"] = json!("wait");
    body["items"] = json!([
        {"kind": "pair", "left": "Чай", "right": "12,50"},
        {"kind": "qr", "data": "https://example.test/1"},
        {"kind": "cut"},
    ]);
    body
}

fn plain() -> Value {
    json!({"base": "80mm"})
}

async fn printed(app: &Router, connection: &Value) {
    let (code, a) = post(app, "/v2/print", &job(connection, plain())).await;
    assert_eq!((code, a["outcome"].as_str()), (200, Some("printed")), "{a}");
}

/// The job fails with this reason; its text.
async fn failed(app: &Router, connection: &Value, reason: &str) -> String {
    let (code, a) = post(app, "/v2/print", &job(connection, plain())).await;
    let had = (code, a["outcome"].as_str(), a["reason_code"].as_str());
    assert_eq!(had, (502, Some("failed"), Some(reason)), "{a}");
    a["reason_text"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn a_usb_printer_gets_the_bytes_a_network_one_gets() {
    let usb = Usb::default();
    usb.connected(&[printer(Some("J1"), "1-1", Some("lp0"))]);
    let app = service(Some(&usb));
    let stub = StubPrinter::recording().await;
    printed(&app, &epson(json!({}))).await;
    printed(&app, &json!({"kind": "tcp", "address": stub.address()})).await;
    let network = stub.wait_jobs(1, SOON).await.remove(0);
    assert_eq!(usb.with(|s| s.written.clone()), [("lp0".into(), network)]);
    assert_eq!(usb.with(|s| s.open.len()), 0);
}

#[tokio::test]
async fn the_connected_printers_are_listed() {
    let usb = Usb::default();
    let known = UsbDevice {
        id: Some("MFG:EPSON;MDL:TM-T20;".into()),
        ..printer(Some("J1"), "1-1", Some("lp0"))
    };
    usb.connected(&[
        known,
        printer(None, "1-2", Some("lp1")),
        printer(None, "1-3", None),
        printer(None, "1-4", Some("broken")),
    ]);
    let app = service(Some(&usb));
    let v = get(&app, "/v2/system/usb?wait_ms=2000").await;
    let first = json!({"vendor_id": 1208, "product_id": 514, "serial": "J1", "port_path": "1-1",
        "manufacturer": "EPSON", "model": "TM-T20", "can_open": true});
    let second = json!({"vendor_id": 1208, "product_id": 514, "port_path": "1-2",
        "manufacturer": "ACME", "model": "58-B", "can_open": true});
    assert_eq!((&v["printers"][0], &v["printers"][1]), (&first, &second));
    for (n, why) in [(2, "another driver"), (3, "error 31")] {
        let one = &v["printers"][n];
        assert_eq!(one["can_open"], false, "{one}");
        let told = one["why_not"].as_str().unwrap();
        assert!(told.contains(why), "{told}");
    }
    let list: v2::UsbPrinterList = serde_json::from_value(v).unwrap();
    assert_eq!((list.schema_version, list.supported), (2, true));
    assert_eq!(list.printers.len(), 4);
    assert_eq!(usb.with(|s| (s.open.len(), s.written.len())), (0, 0));

    let about: v2::About = serde_json::from_value(get(&app, "/v2/about").await).unwrap();
    assert!(about.connections.iter().any(|c| c == "usb"), "{about:?}");
    assert!(about.features.iter().any(|f| f == v2::feature::USB));
}

#[tokio::test]
async fn a_build_without_usb_printers_says_so() {
    let app = service(None);
    let (code, a) = post(&app, "/v2/print", &job(&epson(json!({})), plain())).await;
    assert_eq!(
        (code, a["reason_code"].as_str()),
        (400, Some("connection_not_supported"))
    );
    assert_eq!(
        a["reason_text"],
        "this build of the print service has no usb connection"
    );
    let v = get(&app, "/v2/system/usb").await;
    assert_eq!(
        v,
        json!({"schema_version": 2, "supported": false, "printers": []})
    );
    let about: v2::About = serde_json::from_value(get(&app, "/v2/about").await).unwrap();
    assert!(about.connections.iter().all(|c| c != "usb"), "{about:?}");
    assert!(about.features.iter().all(|f| f != v2::feature::USB));
}

#[tokio::test]
async fn a_printer_that_cannot_be_opened_is_told_by_its_name() {
    let usb = Usb::default();
    let app = service(Some(&usb));
    let any = epson(json!({}));
    let text = failed(&app, &any, "device_connect").await;
    assert!(
        text.starts_with("USB printer 04b8:0202 cannot be opened: no such"),
        "{text}"
    );

    // Which one was meant is never guessed.
    usb.connected(&[
        printer(Some("0000"), "1-1", Some("lp0")),
        printer(Some("0000"), "1-2", Some("lp1")),
    ]);
    for connection in [&any, &epson(json!({"serial": "0000"}))] {
        let text = failed(&app, connection, "usb_ambiguous").await;
        assert!(text.contains("in 1-1, 1-2;"), "{text}");
    }
    let (_, st) = post(&app, "/v2/look", &look(&any, plain())).await;
    assert_eq!(
        (&st["state"], &st["status"]["ready"]),
        (&json!("unknown"), &json!("unknown"))
    );
    printed(&app, &epson(json!({"serial": "0000", "port_path": "1-2"}))).await;

    usb.connected(&[printer(None, "1-1", None)]);
    let text = failed(&app, &any, "usb_interface_taken").await;
    assert!(text.contains("another driver"), "{text}");
    usb.connected(&[printer(None, "1-1", Some("broken"))]);
    let text = failed(&app, &any, "usb_open_failed").await;
    assert!(text.contains("error 31"), "{text}");
    assert_eq!(usb.by(), ["lp1"]);
}

#[tokio::test]
async fn a_look_tells_the_port_status() {
    let usb = Usb::default();
    usb.connected(&[printer(None, "1-1", Some("lp0"))]);
    let app = service(Some(&usb));
    let any = epson(json!({}));
    let is = "USB printer 04b8:0202 opens; its port status";
    for (byte, state, status, text) in [
        (
            Some(WELL),
            "ready",
            json!({"ready": "yes", "reasons": [], "source": "usb_port_status"}),
            format!("{is} (0x18): nothing is wrong"),
        ),
        (
            Some(NO_PAPER),
            "not_ready",
            json!({"ready": "no", "reasons": ["paper_out"], "source": "usb_port_status"}),
            format!("{is} (0x38): no paper"),
        ),
        (
            None,
            "ready",
            json!({"ready": "unknown", "reasons": [], "source": "none"}),
            format!("{is} cannot be read"),
        ),
    ] {
        usb.with(|s| s.port_status = byte);
        let (code, st) = post(&app, "/v2/look", &look(&any, plain())).await;
        assert_eq!((code, st["state"].as_str()), (200, Some(state)), "{st}");
        assert_eq!((&st["status"], &st["state_text"]), (&status, &json!(text)));
        assert_eq!(st["method"], "usb", "{st}");
    }

    usb.with(|s| s.port_status = Some(NO_PAPER));
    let checked = json!({"base": "80mm", "check_before_print": true});
    let (code, a) = post(&app, "/v2/print", &job(&any, checked)).await;
    assert_eq!(
        (code, a["outcome"].as_str()),
        (503, Some("not_ready")),
        "{a}"
    );
    assert_eq!(a["status"]["reasons"], json!(["paper_out"]), "{a}");
    assert_eq!(usb.with(|s| s.written.len()), 0);
}

#[tokio::test]
async fn a_kept_printer_that_was_plugged_in_again_is_found_by_its_description() {
    let usb = Usb::default();
    let mine = |path| printer(Some("J1"), "1-1", Some(path));
    let other = |path| printer(Some("J2"), "1-2", Some(path));
    usb.connected(&[mine("lp0")]);
    let app = service(Some(&usb));
    let kept = epson(json!({"serial": "J1", "hold": "keep_open"}));
    printed(&app, &kept).await;
    printed(&app, &kept).await;
    assert_eq!(usb.with(|s| (s.opened, s.open.len())), (1, 1));
    // Its file is another one now, and the one it had is another printer's.
    usb.connected(&[other("lp0"), mine("lp1")]);
    printed(&app, &kept).await;
    usb.connected(&[]);
    failed(&app, &kept, "device_connect").await;
    usb.connected(&[other("lp1"), mine("lp0")]);
    printed(&app, &kept).await;
    assert_eq!(usb.by(), ["lp0", "lp0", "lp1", "lp0"]);
    // The one it does not keep is closed after the job.
    printed(&app, &epson(json!({"serial": "J1"}))).await;
    assert_eq!(usb.with(|s| s.open.len()), 0);
}
