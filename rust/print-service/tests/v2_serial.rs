//! Version 2 against a printer on a serial port, without a port: a fake of the system's serial calls
//! behind the service's own seam. The system's real calls are in `tests/v2_serial_unix.rs`.
//!
//! The service is one of Windows here, on whatever system the tests run: its ports are `COM<n>`.

mod support;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::Request;
use axum::Router;
use base64::prelude::{Engine, BASE64_STANDARD};
use print_contract::v2::{self, Flow, Parity, SerialPortInfo};
use print_service::config::Platform;
use print_service::printers::{Registry, Systems};
use print_service::serial::{
    dcb, queue_limit, wait_until_sent, windows_port, wire_time, Fault, Lines, SerialError,
    SerialPort, SerialSettings, SerialSystem, Step, OPENS_IN_FLIGHT,
};
use print_service::Settings;
use serde_json::{json, Value};
use support::StubPrinter;
use tower::ServiceExt;

const SOON: Duration = Duration::from_secs(20);
/// The time a job has where a test waits for it to run out.
const SHORT: Duration = Duration::from_millis(500);

/// What the printer does with a write.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Taking {
    #[default]
    Everything,
    /// The port fails at once (an adapter pulled out).
    Fails,
    /// Nothing: the call ends by itself at the deadline.
    Nothing,
    /// Nothing, and the call does not come back until this changes.
    Hangs,
}

#[derive(Default)]
struct Seen {
    /// Every open that went through: port, settings, exclusive.
    opened: Vec<(String, SerialSettings, bool)>,
    /// Opens refused because another program holds the port.
    refused: usize,
    open_now: usize,
    most_at_once: usize,
    /// The bytes of each write.
    written: Vec<Vec<u8>>,
    /// Another program holds the port.
    held: bool,
    taking: Taking,
    lines: Lines,
    /// The links made so far are gone; the next write on one takes this many bytes and fails.
    asleep: Option<Asleep>,
    /// So many opens, from now on, do not come back until `let_go`.
    hanging: usize,
    let_go: bool,
}

#[derive(Debug, Clone, Copy)]
struct Asleep {
    links: usize,
    taken: usize,
}

/// The serial ports of the fake system; every port behaves the same.
#[derive(Default)]
struct FakePorts(Mutex<Seen>);

impl FakePorts {
    fn get<T>(&self, f: impl FnOnce(&Seen) -> T) -> T {
        f(&self.0.lock().unwrap())
    }

    fn set(&self, f: impl FnOnce(&mut Seen)) {
        f(&mut self.0.lock().unwrap());
    }

    /// How many opens went through, and how many ports are open now.
    fn opens(&self) -> (usize, usize) {
        self.get(|s| (s.opened.len(), s.open_now))
    }

    /// Wait until no port is open.
    async fn closed(&self) {
        let until = Instant::now() + SOON;
        while self.opens().1 > 0 {
            assert!(Instant::now() < until, "the port is still open");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// The printer fell asleep: a write on the link there is takes `taken` bytes and fails.
    fn fall_asleep(&self, taken: usize) {
        self.set(|s| {
            let links = s.opened.len();
            s.asleep = Some(Asleep { links, taken });
        });
    }
}

/// An open port, and which open made it (from 1).
struct FakePort(Arc<FakePorts>, usize);

/// The system hands out ports that know it, so it is the `Arc` that is the system.
struct FakeSystem(Arc<FakePorts>);

impl SerialSystem for FakeSystem {
    fn open(
        &self,
        port: &str,
        settings: &SerialSettings,
        exclusive: bool,
    ) -> Result<Box<dyn SerialPort>, SerialError> {
        let mut hangs = false;
        self.0.set(|s| {
            hangs = s.hanging > 0;
            s.hanging = s.hanging.saturating_sub(1);
        });
        let at_last = Instant::now() + SOON;
        while hangs && !self.0.get(|s| s.let_go) && Instant::now() < at_last {
            std::thread::sleep(Duration::from_millis(5));
        }
        let mut seen = self.0 .0.lock().unwrap();
        if seen.held {
            seen.refused += 1;
            return Err(SerialError::new(Step::Open, Fault::Busy, "Access denied"));
        }
        seen.opened.push((port.into(), *settings, exclusive));
        seen.open_now += 1;
        seen.most_at_once = seen.most_at_once.max(seen.open_now);
        Ok(Box::new(FakePort(self.0.clone(), seen.opened.len())))
    }

    fn list(&self) -> Result<Vec<SerialPortInfo>, String> {
        let nameless = SerialPortInfo {
            port: "COM1".into(),
            description: None,
            bluetooth: false,
        };
        Ok(vec![
            windows_port("\\Device\\VCP0".into(), "COM3".into()),
            nameless,
            windows_port("\\Device\\BthModem0".into(), "COM5".into()),
        ])
    }
}

impl SerialPort for FakePort {
    fn write(&mut self, bytes: &[u8], deadline: Instant) -> Result<(), SerialError> {
        if let Some(a) = self.0.get(|s| s.asleep).filter(|a| self.1 <= a.links) {
            let gone = SerialError::new(Step::Write, Fault::Failed, "the link is gone");
            Err(gone.after(a.taken))?;
        }
        // Whatever a test does, its runtime can end.
        let at_last = Instant::now() + SOON;
        loop {
            match self.0.get(|s| s.taking) {
                Taking::Everything => {
                    self.0.set(|s| s.written.push(bytes.to_vec()));
                    break Ok(());
                }
                Taking::Fails => {
                    break Err(SerialError::new(Step::Write, Fault::Failed, "no device"))
                }
                Taking::Nothing if Instant::now() >= deadline => {
                    break Err(SerialError::timed_out(Step::Write))
                }
                Taking::Hangs if Instant::now() >= at_last => {
                    break Err(SerialError::timed_out(Step::Write))
                }
                _ => std::thread::sleep(Duration::from_millis(5)),
            }
        }
    }

    fn drain(&mut self, _deadline: Instant) -> Result<(), SerialError> {
        Ok(())
    }

    fn lines(&self) -> Result<Lines, SerialError> {
        Ok(self.0.get(|s| s.lines))
    }

    fn forget_input(&mut self) -> Result<(), SerialError> {
        Ok(())
    }

    /// It never says anything: `tests/fuzz/status.rs` has one that does.
    fn read(&mut self, _deadline: Instant) -> Result<Option<u8>, SerialError> {
        Ok(None)
    }
}

impl Drop for FakePort {
    fn drop(&mut self) {
        self.0.set(|s| s.open_now -= 1);
    }
}

/// A service with these settings on the fake ports.
fn on(ports: &Arc<FakePorts>, settings: &Settings) -> (Router, Arc<Registry>) {
    let systems = Systems {
        platform: Platform::Windows,
        spooler: None,
        drawer: None,
        serial: Some(Arc::new(FakeSystem(ports.clone()))),
        usb: None,
        ..Systems::this()
    };
    let reg = Registry::start_on(settings, systems);
    (print_service::api::router(reg.clone()), reg)
}

fn service(ports: &Arc<FakePorts>) -> Router {
    on(ports, &Settings::default()).0
}

/// A service whose jobs have little time.
fn hurried(ports: &Arc<FakePorts>) -> Router {
    let settings = Settings {
        write_timeout: SHORT,
        ..Settings::default()
    };
    on(ports, &settings).0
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

async fn post(app: &Router, path: &str, body: &Value) -> (u16, Value) {
    let req = Request::post(path)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    send(app, req).await
}

/// `COM3` at 9600 with these fields more.
fn com3(more: Value) -> Value {
    let mut c = json!({"kind": "serial", "port": "COM3", "baud": 9600});
    for (key, value) in more.as_object().unwrap() {
        c[key] = value.clone();
    }
    c
}

fn kept() -> Value {
    com3(json!({"hold": "keep_open"}))
}

fn look(connection: &Value) -> Value {
    json!({
        "schema_version": 2,
        "printer": {"connection": connection, "profile": {"base": "80mm"}},
    })
}

fn job(connection: &Value) -> Value {
    let mut body = look(connection);
    body["mode"] = json!("wait");
    body["items"] = json!([{"kind": "text", "text": "Чай"}]);
    body
}

async fn printed(app: &Router, connection: &Value) {
    let (code, a) = post(app, "/v2/print", &job(connection)).await;
    assert_eq!((code, a["outcome"].as_str()), (200, Some("printed")), "{a}");
}

/// The job fails with this reason; its text.
async fn failed(app: &Router, connection: &Value, reason: &str) -> String {
    let (code, a) = post(app, "/v2/print", &job(connection)).await;
    assert_eq!(
        (code, a["outcome"].as_str(), a["reason_code"].as_str()),
        (502, Some("failed"), Some(reason)),
        "{a}"
    );
    a["reason_text"].as_str().unwrap().to_string()
}

/// A look's state and its text.
async fn looked(app: &Router, connection: &Value) -> (String, String) {
    let (code, st) = post(app, "/v2/look", &look(connection)).await;
    assert_eq!(code, 200, "{st}");
    let word = |k: &str| st[k].as_str().unwrap_or_default().to_string();
    (word("state"), word("state_text"))
}

// ── the bytes and the settings ───────────────────────────────────────────────

#[tokio::test]
async fn a_serial_printer_gets_the_bytes_a_network_one_gets() {
    let ports = Arc::new(FakePorts::default());
    let settings = Settings {
        allow_local_described_printers: true,
        ..Settings::default()
    };
    let app = on(&ports, &settings).0;
    let stub = StubPrinter::recording().await;
    let profile = json!({"base": "80mm", "chars_per_line": 42, "code_page": "cp1251",
                         "code_page_number": 17, "cut": "full", "drawer": true, "qr_size": 4,
                         "feed_before": 1, "feed_after": 3, "cut_after": true});
    let items = json!([
        {"kind": "text", "text": "Чай", "align": "center", "bold": true, "size": "double"},
        {"kind": "pair", "left": "Разом", "right": "12,50"},
        {"kind": "rule"},
        {"kind": "qr", "data": "https://example.test/1"},
        {"kind": "cut"},
        {"kind": "drawer"},
    ]);
    for connection in [
        com3(json!({})),
        json!({"kind": "tcp", "address": stub.address()}),
    ] {
        let mut body = job(&connection);
        body["printer"]["profile"] = profile.clone();
        body["items"] = items.clone();
        let (code, a) = post(&app, "/v2/print", &body).await;
        assert_eq!((code, a["outcome"].as_str()), (200, Some("printed")), "{a}");
    }
    let by_tcp = stub.wait_jobs(1, SOON).await;
    assert_eq!(by_tcp.len(), 1);
    assert_eq!(ports.get(|s| s.written.clone()), by_tcp);
}

#[tokio::test]
async fn the_ports_settings_are_those_of_the_request() {
    let ports = Arc::new(FakePorts::default());
    let app = service(&ports);
    printed(&app, &com3(json!({}))).await;
    let all = json!({"baud": 115_200, "data_bits": 7, "parity": "odd", "stop_bits": 2,
                     "flow": "xon_xoff", "hold": "keep_open"});
    printed(&app, &com3(all)).await;
    let plain = SerialSettings {
        baud: 9600,
        data_bits: 8,
        parity: Parity::None,
        stop_bits: 1,
        flow: Flow::None,
    };
    let given = SerialSettings {
        baud: 115_200,
        data_bits: 7,
        parity: Parity::Odd,
        stop_bits: 2,
        flow: Flow::XonXoff,
    };
    assert_eq!(
        ports.get(|s| s.opened.clone()),
        [
            ("COM3".to_string(), plain, false),
            ("COM3".to_string(), given, true)
        ]
    );
}

#[test]
fn the_windows_flags_say_the_flow_control_and_nothing_that_is_not_asked_for() {
    let plain = SerialSettings {
        baud: 9600,
        data_bits: 8,
        parity: Parity::None,
        stop_bits: 1,
        flow: Flow::None,
    };
    // fBinary, fDtrControl = enable, fRtsControl = enable.
    let base = 0b1_0000_0001_0001;
    assert_eq!(dcb::bits(&plain), base);
    for (flow, bit) in [
        (Flow::RtsCts, 1 << 2),
        (Flow::DtrDsr, 1 << 3),
        (Flow::XonXoff, 1 << 8),
    ] {
        assert_eq!(dcb::bits(&SerialSettings { flow, ..plain }), base | bit);
    }
    for parity in [Parity::Even, Parity::Odd] {
        let s = SerialSettings { parity, ..plain };
        assert_eq!(dcb::bits(&s), base | 1 << 1);
    }
}

/// XON / XOFF limits go by the queue there is, a quarter of it each; what the port says of them is
/// not looked at.
#[test]
fn the_limits_of_the_input_queue_are_a_quarter_of_it() {
    for (queue, limit) in [
        (4096, 1024),
        (14, 3),
        (0, 64),
        (200_000, 50_000),
        (u32::MAX, u16::MAX),
    ] {
        assert_eq!(queue_limit(queue), limit, "{queue}");
    }
}

// ── the time a job has, and the end of it ────────────────────────────────────

/// Bytes that all are taken leave the port at its speed: 10 bits each, and a quarter on top.
#[tokio::test]
async fn a_slow_line_gives_a_job_the_time_its_bytes_need_besides() {
    assert_eq!(wire_time(960, 9600), Duration::from_millis(1250));
    let ports = Arc::new(FakePorts::default());
    let app = hurried(&ports);
    let slow = com3(json!({"baud": 1200}));
    printed(&app, &slow).await;
    let bytes = ports.get(|s| s.written[0].len());
    let allowed = SHORT + wire_time(bytes, 1200);
    assert!(allowed > SHORT + Duration::from_millis(50), "{allowed:?}");

    ports.set(|s| s.taking = Taking::Nothing);
    let t = Instant::now();
    let said = failed(&app, &slow, "device_timeout").await;
    assert!(t.elapsed() >= allowed, "{:?} {allowed:?}", t.elapsed());
    let within = format!("within {} ms", allowed.as_millis());
    assert!(said.contains(&within), "{said}, not {within}");
}

/// A request of a label printer at `COM3`.
fn for_labels(key: &str, what: Value) -> Value {
    let printer = json!({"connection": com3(json!({})), "label_profile": {"language": "tspl"}});
    json!({"schema_version": 2, "mode": "wait", "printer": printer, key: what})
}

/// A font whose file has so many bytes; its job has 26 more of commands, when they are 3 digits.
fn font_of(bytes: usize) -> Value {
    let mut file = vec![7; bytes];
    file[..4].copy_from_slice(b"\0\x01\0\0");
    let data = BASE64_STANDARD.encode(file);
    for_labels(
        "font",
        json!({"action": "load", "name": "SANS.TTF", "data": data}),
    )
}

#[tokio::test]
async fn a_slow_port_has_a_time_of_its_own_for_a_font() {
    let ports = Arc::new(FakePorts::default());
    let app = hurried(&ports);
    ports.set(|s| s.taking = Taking::Nothing);
    let item = json!({"kind": "text", "x_mm": 0, "y_mm": 0, "text": "x"});
    let label = json!({"width_mm": 58, "height_mm": 40, "items": [item]});
    let label = for_labels("label", label);
    let (_, shown) = post(&app, "/v2/label/preview", &label).await;
    let bytes = shown["bytes"].as_u64().unwrap() as usize;
    let (_, a) = post(&app, "/v2/label", &label).await;
    assert_eq!(a["reason_code"], "device_timeout", "{a}");
    let allowed = SHORT + wire_time(bytes, 9600);
    let within = format!("within {} ms", allowed.as_millis());
    let text = a["reason_text"].as_str().unwrap();
    assert!(text.contains(&within), "{text}, not {within}");

    // At 9600 these bytes add 39 ms to it.
    let later = async {
        tokio::time::sleep(2 * SHORT).await;
        assert_eq!(ports.opens(), (2, 1));
        ports.set(|s| s.taking = Taking::Everything);
    };
    let font = font_of(4);
    let ((_, a), ()) = tokio::join!(post(&app, "/v2/label/font", &font), later);
    assert_eq!(a["outcome"], "printed", "{a}");
    let written = ports.get(|s| s.written.clone());
    assert_eq!(written, [b"DOWNLOAD F,\"SANS.TTF\",4,\0\x01\0\0"]);
}

/// The wire's own time comes on top of what a batch has for its labels.
#[tokio::test]
async fn a_slow_port_has_time_for_every_label_of_a_batch() {
    let ports = Arc::new(FakePorts::default());
    let settings = Settings {
        write_timeout: SHORT,
        label_time: SHORT / 5,
        ..Settings::default()
    };
    let app = on(&ports, &settings).0;
    ports.set(|s| s.taking = Taking::Nothing);
    let item = json!({"kind": "text", "x_mm": 0, "y_mm": 0, "field": "n"});
    let record = json!({"copies": 3, "values": {"n": "x"}});
    let records = [record.clone(), record];
    let label = json!({"width_mm": 58, "height_mm": 40, "items": [item], "records": records});
    let label = for_labels("label", label);
    let (_, shown) = post(&app, "/v2/label/preview", &label).await;
    let bytes = shown["bytes"].as_u64().unwrap() as usize;
    let (_, a) = post(&app, "/v2/label", &label).await;
    assert_eq!(a["reason_code"], "device_timeout", "{a}");
    let allowed = SHORT + 6 * (SHORT / 5) + wire_time(bytes, 9600);
    let within = format!("within {} ms", allowed.as_millis());
    let text = a["reason_text"].as_str().unwrap();
    assert!(text.contains(&within), "{text}, not {within}");
}

/// What the port cannot take in the time a font has is not begun: 10 bits a byte, and a fifth on top.
#[tokio::test]
async fn a_font_that_a_port_is_too_slow_for_is_refused_before_anything_is_sent() {
    let ports = Arc::new(FakePorts::default());
    let settings = Settings::from_toml("font_write_timeout_ms = 1000").unwrap();
    let app = on(&ports, &settings).0;
    let too_long = font_of(775);
    for path in ["/v2/label/font", "/v2/label/font/preview"] {
        let (code, a) = post(&app, path, &too_long).await;
        let said = (code, a["reason_code"].as_str());
        assert_eq!(said, (400, Some("connection_too_slow")), "{a}");
        let text = a["reason_text"].as_str().unwrap();
        let part = "the font needs 2 s at 9600 baud, and has 1 s";
        assert!(text.starts_with(part), "{text}");
    }
    assert_eq!(ports.opens(), (0, 0));
    assert_eq!(ports.get(|s| s.written.len()), 0);
    // A byte less: 800 of them are just a second.
    let (code, a) = post(&app, "/v2/label/font", &font_of(774)).await;
    assert_eq!((code, a["outcome"].as_str()), (200, Some("printed")), "{a}");
    assert_eq!(ports.get(|s| s.written[0].len()), 800);

    // With the settings as they are, a mebibyte.
    let app = service(&ports);
    let (_, a) = post(&app, "/v2/label/font", &font_of(1024 * 1024)).await;
    let text = a["reason_text"].as_str().unwrap();
    let part = "the font needs 1311 s at 9600 baud, and has 120 s";
    assert!(text.starts_with(part), "{text}");
}

#[test]
fn the_wait_for_the_last_byte_ends_with_the_queue_or_at_the_deadline() {
    const LITTLE: Duration = Duration::from_millis(60);
    // Longer than a test waits, and yet it comes to an end when it is waited for.
    let never = 2 * SOON;
    let queue_of = |mut left: Vec<Option<u32>>| {
        move || {
            let now = left[0];
            if left.len() > 1 {
                left.remove(0);
            }
            Ok::<_, SerialError>(now)
        }
    };
    // Empty at last, and then the chip's own time.
    let t = Instant::now();
    let sent = wait_until_sent(t + SOON, LITTLE, queue_of(vec![Some(9), Some(2), Some(0)]));
    assert_eq!(sent, Ok(()));
    assert!(t.elapsed() >= LITTLE && t.elapsed() < SOON);
    // A printer that takes nothing more: until the deadline, and it is said.
    let t = Instant::now();
    let sent = wait_until_sent(t + LITTLE, never, queue_of(vec![Some(1)]));
    assert_eq!(sent, Err(SerialError::timed_out(Step::Drain)));
    assert!(t.elapsed() >= LITTLE && t.elapsed() < SOON);
    // The queue is empty: the time of the chip ends at the deadline too, and the job was taken.
    let t = Instant::now();
    let sent = wait_until_sent(t + LITTLE, never, queue_of(vec![Some(0)]));
    assert_eq!(sent, Ok(()));
    assert!(t.elapsed() < SOON);
    // A driver that does not tell its queue: every byte was taken, and that is all there is to know.
    let t = Instant::now();
    assert_eq!(
        wait_until_sent(t + LITTLE, Duration::ZERO, queue_of(vec![None])),
        Ok(())
    );
    // A port that is gone is not waited for.
    let gone = SerialError::new(Step::Drain, Fault::Failed, "no device");
    let sent = wait_until_sent(t + SOON, never, || Err(gone.clone()));
    assert_eq!(sent, Err(gone.clone()));
}

// ── who has the port ─────────────────────────────────────────────────────────

#[tokio::test]
async fn with_per_job_the_port_is_opened_and_closed_for_every_job() {
    let ports = Arc::new(FakePorts::default());
    let app = service(&ports);
    for n in 1..=3 {
        printed(&app, &com3(json!({}))).await;
        assert_eq!(ports.opens(), (n, 0));
    }
}

#[tokio::test]
async fn with_keep_open_the_port_is_opened_once_and_the_latest_job_decides() {
    let ports = Arc::new(FakePorts::default());
    let app = service(&ports);
    for _ in 0..3 {
        printed(&app, &kept()).await;
        assert_eq!(ports.opens(), (1, 1));
    }
    // A look takes the port that is open.
    assert_eq!(looked(&app, &kept()).await.0, "ready");
    assert_eq!(ports.opens(), (1, 1));
    // The same port at another speed is opened anew, never twice at once.
    let faster = com3(json!({"baud": 19200, "hold": "keep_open"}));
    printed(&app, &faster).await;
    assert_eq!(ports.opens(), (2, 1));
    // A job that does not keep it takes the open port and closes it.
    printed(&app, &com3(json!({"baud": 19200}))).await;
    assert_eq!(ports.opens(), (2, 0));
    assert_eq!(ports.get(|s| (s.most_at_once, s.written.len())), (1, 5));
}

#[tokio::test]
async fn after_a_failed_write_the_next_job_opens_the_port_anew() {
    let ports = Arc::new(FakePorts::default());
    let app = service(&ports);
    printed(&app, &kept()).await;
    ports.set(|s| s.taking = Taking::Fails);
    let said = failed(&app, &kept(), "device_write").await;
    assert!(
        said.contains("COM3 failed before it took anything"),
        "{said}"
    );
    assert!(said.contains("no device"), "{said}");
    // It was opened again, once.
    assert_eq!(ports.opens(), (2, 0));
    // A port opened for the job is not.
    failed(&app, &com3(json!({})), "device_write").await;
    assert_eq!(ports.opens(), (3, 0));
    ports.set(|s| s.taking = Taking::Everything);
    printed(&app, &kept()).await;
    assert_eq!(ports.opens(), (4, 1));
}

// ── a Bluetooth printer: the open is the connecting, and the link drops by itself ────────────────

#[tokio::test]
async fn an_open_that_does_not_come_back_is_given_up_and_its_port_is_never_used() {
    let ports = Arc::new(FakePorts::default());
    ports.set(|s| s.hanging = 1);
    let app = hurried(&ports);
    let to = com3(json!({"open_timeout_ms": 500, "hold": "keep_open"}));
    let t = Instant::now();
    let said = failed(&app, &to, "device_connect").await;
    assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
    assert!(said.contains("the port did not open in 500 ms"), "{said}");
    assert!(said.contains("a Bluetooth printer that is off"), "{said}");
    assert_eq!(ports.opens(), (0, 0));

    // The first open is still out: the next job does not wait for it.
    printed(&app, &to).await;
    assert_eq!(ports.opens(), (1, 1));
    ports.set(|s| s.let_go = true);
    let until = Instant::now() + SOON;
    while ports.opens() != (2, 1) {
        assert!(Instant::now() < until, "{:?}", ports.opens());
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // The port that came late was closed; the one that is kept prints on.
    printed(&app, &to).await;
    assert_eq!(ports.opens(), (2, 1));
    assert_eq!(ports.get(|s| s.written.len()), 2);
}

#[tokio::test]
async fn opens_that_do_not_come_back_are_not_piled_up() {
    let ports = Arc::new(FakePorts::default());
    ports.set(|s| s.hanging = usize::MAX);
    let app = hurried(&ports);
    let to = com3(json!({"open_timeout_ms": 500}));
    for _ in 0..OPENS_IN_FLIGHT {
        failed(&app, &to, "device_connect").await;
    }
    let said = failed(&app, &to, "device_connect").await;
    assert!(said.contains("have not come back"), "{said}");
    ports.set(|s| {
        s.hanging = 0;
        s.let_go = true;
    });
    let until = Instant::now() + SOON;
    while ports.opens() != (OPENS_IN_FLIGHT, 0) {
        assert!(Instant::now() < until, "{:?}", ports.opens());
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    printed(&app, &to).await;
}

/// The open's time is its own: a job is not short of time to be written after a slow one.
#[tokio::test]
async fn a_slow_open_takes_nothing_from_the_time_of_the_writing() {
    let ports = Arc::new(FakePorts::default());
    ports.set(|s| s.hanging = 1);
    let app = hurried(&ports);
    let to = com3(json!({}));
    let (_, ()) = tokio::join!(printed(&app, &to), async {
        tokio::time::sleep(SHORT * 3).await;
        ports.set(|s| s.let_go = true);
    });
    assert_eq!(ports.opens(), (1, 0));
}

#[tokio::test]
async fn a_link_that_dropped_is_made_anew_once_when_nothing_of_the_job_was_taken() {
    let ports = Arc::new(FakePorts::default());
    let app = service(&ports);
    printed(&app, &kept()).await;
    ports.fall_asleep(0);
    printed(&app, &kept()).await;
    assert_eq!(ports.opens(), (2, 1));
    // The whole job, from its first byte.
    let written = ports.get(|s| s.written.clone());
    assert_eq!((written.len(), &written[0]), (2, &written[1]));
}

#[tokio::test]
async fn a_job_taken_in_part_when_the_link_dropped_is_failed_and_not_sent_again() {
    let ports = Arc::new(FakePorts::default());
    let app = service(&ports);
    printed(&app, &kept()).await;
    ports.fall_asleep(1);
    let said = failed(&app, &kept(), "device_write").await;
    assert!(said.contains("a part of it may be on paper"), "{said}");
    assert_eq!(ports.opens(), (1, 0));
    assert_eq!(ports.get(|s| s.written.len()), 1);
    printed(&app, &kept()).await;
    assert_eq!(ports.opens(), (2, 1));
}

#[tokio::test]
async fn nothing_is_said_from_the_lines_of_a_bluetooth_port() {
    let ports = Arc::new(FakePorts::default());
    ports.set(|s| {
        s.lines = Lines {
            cts: Some(false),
            dsr: Some(false),
        }
    });
    let app = hurried(&ports);
    for hold in ["per_job", "keep_open"] {
        let mut to = com3(json!({"flow": "rts_cts", "hold": hold}));
        to["port"] = json!("com5");
        printed(&app, &to).await;
        let (state, said) = looked(&app, &to).await;
        assert_eq!(state, "ready", "{said}");
        assert!(said.contains("com5 opens"), "{said}");
        assert!(said.contains("is not known without asking"), "{said}");
        assert!(!said.contains("CTS") && !said.contains("low"), "{said}");
    }
    ports.set(|s| s.taking = Taking::Nothing);
    let mut to = com3(json!({"flow": "rts_cts"}));
    to["port"] = json!("COM5");
    let said = failed(&app, &to, "device_timeout").await;
    assert!(!said.contains("low"), "{said}");
}

#[tokio::test]
async fn a_kept_port_is_closed_when_its_printer_is_dropped_displaced_or_stopped() {
    let ports = Arc::new(FakePorts::default());
    let idle = Settings {
        idle_printer: Duration::from_millis(200),
        ..Settings::default()
    };
    let (app, _reg) = on(&ports, &idle);
    printed(&app, &kept()).await;
    assert_eq!(ports.opens(), (1, 1));
    ports.closed().await;
    printed(&app, &kept()).await;
    assert_eq!(ports.opens().0, 2);
    ports.closed().await;

    let one = Settings {
        max_described_printers: 1,
        ..Settings::default()
    };
    let (app, reg) = on(&ports, &one);
    printed(&app, &kept()).await;
    let mut other = com3(json!({}));
    other["port"] = json!("COM4");
    printed(&app, &other).await;
    ports.closed().await;

    printed(&app, &kept()).await;
    assert_eq!(ports.opens().1, 1);
    reg.begin_stop();
    ports.closed().await;
}

// ── a port that is held, a printer that takes nothing ────────────────────────

#[tokio::test]
async fn a_port_held_by_another_program_is_tried_until_the_time_is_out() {
    let ports = Arc::new(FakePorts::default());
    ports.set(|s| s.held = true);
    let app = hurried(&ports);
    let t = Instant::now();
    let said = failed(&app, &com3(json!({})), "device_busy").await;
    assert!(said.contains("COM3 is held by another program"), "{said}");
    assert!(t.elapsed() >= SHORT, "{:?}", t.elapsed());
    assert!(ports.get(|s| s.refused) > 1);
    assert_eq!(ports.opens(), (0, 0));
}

#[tokio::test]
async fn a_port_given_back_in_time_prints() {
    let ports = Arc::new(FakePorts::default());
    ports.set(|s| s.held = true);
    let app = service(&ports);
    let to = com3(json!({}));
    let (_, ()) = tokio::join!(printed(&app, &to), async {
        tokio::time::sleep(Duration::from_millis(400)).await;
        ports.set(|s| s.held = false);
    });
    assert_eq!(ports.opens(), (1, 0));
    assert!(ports.get(|s| s.refused) > 1);
}

#[tokio::test]
async fn a_printer_that_takes_nothing_ends_the_job_naming_the_line_it_holds_low() {
    let ports = Arc::new(FakePorts::default());
    ports.set(|s| s.taking = Taking::Nothing);
    let app = hurried(&ports);
    let lines = |cts, dsr| Lines {
        cts: Some(cts),
        dsr: Some(dsr),
    };
    for (flow, shown, named, silent) in [
        ("rts_cts", lines(false, false), "CTS low", "DSR"),
        ("dtr_dsr", lines(false, false), "DSR low", "CTS"),
        ("none", lines(true, false), "DSR low", "CTS"),
        ("rts_cts", lines(true, true), "did not take the job", "low"),
    ] {
        ports.set(|s| s.lines = shown);
        let to = com3(json!({"flow": flow, "hold": "keep_open"}));
        let said = failed(&app, &to, "device_timeout").await;
        assert!(said.contains(named), "{flow}: {said}");
        assert!(!said.contains(silent), "{flow}: {said}");
        assert_eq!(ports.opens().1, 0);
    }
}

/// A call the system does not answer: the job is given up, its queue goes on, and nothing else is
/// done on the port until the call is back.
#[tokio::test]
async fn a_call_that_does_not_come_back_does_not_hold_the_queue_for_ever() {
    let ports = Arc::new(FakePorts::default());
    ports.set(|s| s.taking = Taking::Hangs);
    let app = hurried(&ports);
    let to = com3(json!({"open_timeout_ms": 500}));
    failed(&app, &to, "device_timeout").await;
    let said = failed(&app, &to, "device_timeout").await;
    assert!(said.contains("was not begun"), "{said}");
    assert_eq!(ports.opens(), (1, 1));
    // It is back: what it did is its own, and the next job goes.
    ports.set(|s| s.taking = Taking::Everything);
    ports.closed().await;
    printed(&app, &to).await;
    assert_eq!(ports.opens(), (2, 0));
    assert_eq!(ports.get(|s| s.most_at_once), 1);
}

// ── a look ───────────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_look_opens_the_port_and_says_no_more_than_it_knows() {
    let ports = Arc::new(FakePorts::default());
    let app = service(&ports);
    let plain = com3(json!({}));
    let controlled = com3(json!({"flow": "rts_cts"}));
    let lines = |cts| Lines {
        cts,
        dsr: Some(false),
    };
    ports.set(|s| s.lines = lines(Some(false)));
    let (state, said) = looked(&app, &plain).await;
    assert_eq!(state, "ready");
    assert!(said.contains("COM3 opens"), "{said}");
    assert!(said.contains("cannot be told from a port"), "{said}");
    // A line nothing obeys is no fault, and no news.
    assert!(!said.contains("CTS") && !said.contains("DSR"), "{said}");
    let (state, said) = looked(&app, &controlled).await;
    assert_eq!(state, "not_ready");
    assert!(said.contains("CTS is low"), "{said}");
    let (state, said) = looked(&app, &com3(json!({"flow": "dtr_dsr"}))).await;
    assert_eq!(state, "not_ready");
    assert!(said.contains("DSR is low"), "{said}");
    ports.set(|s| s.lines = lines(Some(true)));
    let (state, said) = looked(&app, &controlled).await;
    assert_eq!(state, "ready");
    assert!(said.contains("CTS is up"), "{said}");
    ports.set(|s| s.lines = lines(None));
    let (state, said) = looked(&app, &controlled).await;
    assert_eq!(state, "ready");
    assert!(said.contains("does not tell whether CTS is up"), "{said}");
    assert_eq!(ports.opens(), (5, 0));
    assert_eq!(ports.get(|s| s.written.len()), 0);

    // Held by another program: not waited for, and not called unreachable.
    ports.set(|s| s.held = true);
    let (state, said) = looked(&app, &plain).await;
    assert_eq!(state, "unknown");
    assert!(said.contains("held by another program"), "{said}");
    assert_eq!(ports.get(|s| s.refused), 1);
}

// ── the key, the list, what the service says of itself ───────────────────────

#[tokio::test]
async fn a_port_in_capitals_or_small_letters_is_one_queue() {
    let ports = Arc::new(FakePorts::default());
    let app = service(&ports);
    for (port, again) in [("com3", false), ("COM3", true), ("Com3", true)] {
        let mut to = com3(json!({}));
        to["port"] = json!(port);
        let mut body = job(&to);
        body["job_id"] = json!("one");
        let (_, a) = post(&app, "/v2/print", &body).await;
        assert_eq!(a["outcome"], "printed", "{a}");
        assert_eq!(a["duplicate"] == true, again, "{a}");
        let (_, st) = post(&app, "/v2/look", &look(&to)).await;
        assert_eq!(st["name"], "serial:COM3", "{st}");
        assert_eq!(st["method"], "serial", "{st}");
    }
}

#[tokio::test]
async fn the_ports_of_the_computer_are_listed() {
    let ports = Arc::new(FakePorts::default());
    let app = service(&ports);
    let (code, v) = get(&app, "/v2/system/serial?wait_ms=2000").await;
    assert_eq!(code, 200, "{v}");
    // Only a Bluetooth port says what it is.
    let com3 = json!({"port": "COM3", "description": "\\Device\\VCP0"});
    assert_eq!(
        (&v["ports"][0], &v["ports"][1]),
        (&com3, &json!({"port": "COM1"}))
    );
    let radio = &v["ports"][2];
    assert_eq!(
        (&radio["port"], &radio["bluetooth"]),
        (&json!("COM5"), &json!(true))
    );
    let what = radio["description"].as_str().unwrap();
    assert!(
        what.contains("BthModem0") && what.contains("the outgoing one prints"),
        "{what}"
    );
    let list: v2::SerialPortList = serde_json::from_value(v).unwrap();
    assert_eq!((list.schema_version, list.supported), (2, true));
    let (code, v) = get(&app, "/v2/system/serial?wait=1").await;
    assert_eq!((code, v["schema_version"].as_u64()), (400, Some(2)), "{v}");
    let (_, about) = get(&app, "/v2/about").await;
    assert_eq!(about["connections"], json!(["tcp", "serial"]), "{about}");
}

#[tokio::test]
async fn a_build_without_serial_ports_says_so() {
    let systems = Systems {
        platform: Platform::Windows,
        spooler: None,
        drawer: None,
        serial: None,
        ..Systems::this()
    };
    let reg = Registry::start_on(&Settings::default(), systems);
    let app = print_service::api::router(reg);
    let (code, a) = post(&app, "/v2/print", &job(&com3(json!({})))).await;
    assert_eq!(
        (code, a["reason_code"].as_str()),
        (400, Some("connection_not_supported")),
        "{a}"
    );
    let (code, v) = get(&app, "/v2/system/serial").await;
    assert_eq!(code, 200, "{v}");
    assert_eq!((&v["supported"], &v["ports"]), (&json!(false), &json!([])));
}
