//! `windows_driver` without Windows: the device through the routes against a fake driver (the
//! `Drawer` seam) and a fake print system (the `Spooler` seam, for the printer's state and the
//! `wait` follow-up) — the plan it draws, the pages it answers, the length it asks, its bounds,
//! its failures, the printer's state and test sheet — and the pure tables. The drawing calls
//! themselves are tested on the Windows CI leg (`src/wingdi.rs`, `tests/windows_driver.rs`).

use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::Request;
use axum::Router;
use print_contract::{reason, Base, DriverPage, Item, SystemPrinter};
use print_service::caps::Capabilities;
use print_service::config::Platform;
use print_service::driver::{
    driver_page, nominal_page, prompting_port, reason_for_draw_step, wanted_length, DrawError,
    DrawStep, Drawer, Measured, LONGEST_PAPER,
};
use print_service::plan::{plan, Cmd, Grid, Metrics, PageInfo, Plan};
use print_service::printers::Registry;
use print_service::render::drawing_layout;
use print_service::spooler::{
    HandOverError, JobView, PrinterView, SpoolError, Spooler, READS_IN_FLIGHT,
};
use print_service::Settings;
use serde_json::{json, Value};
use tower::ServiceExt;

// ── the fakes ────────────────────────────────────────────────────────────────

/// One drawing the fake driver took.
#[derive(Debug, Clone)]
struct Drawn {
    printer: String,
    document: String,
    wanted: Option<u32>,
    plan: Plan,
    face: String,
}

struct DrawerState {
    /// The driver's page: printable width and height, the paper's height, the resolution.
    width: u32,
    height: u32,
    physical: u32,
    dpi: u32,
    /// Whether a length asked is given (else the driver keeps its own page).
    grants: bool,
    face: String,
    /// Every measure: (printer, the length asked, the font asked).
    measures: Vec<(String, Option<u32>, Option<String>)>,
    drawn: Vec<Drawn>,
    /// `draw` calls that began.
    draws: usize,
    /// While true, a measure hangs (as if the driver never answered).
    hold: bool,
    fail_measure: Option<DrawError>,
    fail_draw: Option<DrawError>,
    next_job: u32,
}

struct FakeDrawer {
    state: Mutex<DrawerState>,
    changed: Condvar,
}

/// No hold lasts longer than this, so that a failing test cannot hang the runtime's exit.
const HOLD_AT_MOST: Duration = Duration::from_secs(20);

impl FakeDrawer {
    /// An 80 mm driver page: 576 × 1000 px printable at 203 dpi, 20 px kept above and below.
    fn new() -> Arc<FakeDrawer> {
        Arc::new(FakeDrawer {
            state: Mutex::new(DrawerState {
                width: 576,
                height: 1000,
                physical: 1040,
                dpi: 203,
                grants: true,
                face: "Consolas".into(),
                measures: Vec::new(),
                drawn: Vec::new(),
                draws: 0,
                hold: false,
                fail_measure: None,
                fail_draw: None,
                next_job: 40,
            }),
            changed: Condvar::new(),
        })
    }

    fn set(&self, f: impl FnOnce(&mut DrawerState)) {
        f(&mut self.state.lock().unwrap());
        self.changed.notify_all();
    }

    fn get<T>(&self, f: impl FnOnce(&DrawerState) -> T) -> T {
        f(&self.state.lock().unwrap())
    }

    fn held<'a>(&'a self, mut s: MutexGuard<'a, DrawerState>) -> MutexGuard<'a, DrawerState> {
        let until = Instant::now() + HOLD_AT_MOST;
        while s.hold && Instant::now() < until {
            s = self
                .changed
                .wait_timeout(s, Duration::from_millis(50))
                .unwrap()
                .0;
        }
        s
    }
}

impl Drawer for FakeDrawer {
    fn measure(
        &self,
        printer: &str,
        wanted_length: Option<u32>,
        font: Option<&str>,
    ) -> Result<Measured, DrawError> {
        let mut s = self.state.lock().unwrap();
        s.measures
            .push((printer.into(), wanted_length, font.map(String::from)));
        let mut s = self.held(s);
        if let Some(e) = s.fail_measure.take() {
            return Err(e);
        }
        let margins = s.physical - s.height;
        let height = match wanted_length {
            Some(tenths) if s.grants => tenths * s.dpi / 254 - margins,
            _ => s.height,
        };
        Ok(Measured {
            page: PageInfo {
                printable_w: s.width,
                printable_h: height,
                dpi_x: s.dpi,
                dpi_y: s.dpi,
                custom_length: false,
            },
            physical_h: height + margins,
            face: font.map_or_else(|| s.face.clone(), String::from),
        })
    }

    fn draw(
        &self,
        printer: &str,
        document: &str,
        wanted_length: Option<u32>,
        plan: &Plan,
        face: &str,
        go_on: &dyn Fn() -> bool,
    ) -> Result<u32, DrawError> {
        let mut s = self.state.lock().unwrap();
        s.draws += 1;
        if !go_on() {
            return Err(DrawError::Abandoned);
        }
        if let Some(e) = s.fail_draw.take() {
            return Err(e);
        }
        s.drawn.push(Drawn {
            printer: printer.into(),
            document: document.into(),
            wanted: wanted_length,
            plan: plan.clone(),
            face: face.into(),
        });
        s.next_job += 1;
        Ok(s.next_job)
    }
}

/// The print system: a printer that is ready, a queue the job has left.
struct FakeSpooler {
    job_reads: Mutex<usize>,
    /// The account's default printer.
    default: Mutex<Option<String>>,
}

impl Spooler for FakeSpooler {
    fn print_raw(
        &self,
        _printer: &str,
        _document: &str,
        _bytes: &[u8],
        _go_on: &dyn Fn() -> bool,
    ) -> Result<u32, HandOverError> {
        panic!("a windows_driver printer never hands over printer commands")
    }

    fn printer(&self, _printer: &str) -> Result<PrinterView, SpoolError> {
        Ok(PrinterView {
            status: 0,
            attributes: 0,
        })
    }

    fn job(&self, _printer: &str, _job: u32) -> Result<Option<JobView>, SpoolError> {
        *self.job_reads.lock().unwrap() += 1;
        Ok(None)
    }

    fn printers(&self) -> Result<Vec<SystemPrinter>, SpoolError> {
        Ok(Vec::new())
    }

    fn default_printer(&self) -> Result<Option<String>, SpoolError> {
        Ok(self.default.lock().unwrap().clone())
    }
}

/// Lets every held call go when the test ends, passed or failed.
struct ReleaseAtEnd(Arc<FakeDrawer>);

impl Drop for ReleaseAtEnd {
    fn drop(&mut self) {
        self.0.set(|s| s.hold = false);
    }
}

// ── the service with the fakes ───────────────────────────────────────────────

fn driver_entry(extra: &str) -> String {
    let base = if extra.contains("base") {
        String::new()
    } else {
        "base = \"80mm\"\n".to_string()
    };
    format!(
        "[[printer]]\nname = \"front\"\nmethod = \"windows_driver\"\nprinter = \"Receipt printer\"\n{base}{extra}\n"
    )
}

struct Fixture {
    drawer: Arc<FakeDrawer>,
    spooler: Arc<FakeSpooler>,
    app: Router,
    _release: ReleaseAtEnd,
}

fn start(toml: &str) -> Fixture {
    let drawer = FakeDrawer::new();
    let spooler = Arc::new(FakeSpooler {
        job_reads: Mutex::new(0),
        default: Mutex::new(None),
    });
    let settings = Settings::from_toml_on(toml, Platform::Windows).expect("test settings");
    let s: Arc<dyn Spooler> = spooler.clone();
    let d: Arc<dyn Drawer> = drawer.clone();
    let reg = Registry::start_with_drawer(&settings, Some(s), Some(d));
    Fixture {
        _release: ReleaseAtEnd(drawer.clone()),
        drawer,
        spooler,
        app: print_service::api::router(reg),
    }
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

async fn post(app: &Router, path: &str) -> (u16, Value) {
    send(app, Request::post(path).body(Body::empty()).unwrap()).await
}

async fn print(app: &Router, body: &Value) -> (u16, Value) {
    let req = Request::post("/v1/print")
        .header("content-type", "application/json")
        .body(Body::from(serde_json::to_vec(body).unwrap()))
        .unwrap();
    send(app, req).await
}

fn job(mode: &str, job_id: &str, items: Value) -> Value {
    json!({"schema_version": 1, "printer": "front", "mode": mode, "job_id": job_id, "items": items})
}

fn lines(n: usize) -> Value {
    Value::Array(
        (0..n)
            .map(|i| json!({"kind": "text", "text": format!("line {i}")}))
            .collect(),
    )
}

/// The plan the service must draw for `items` on `page` (80 mm, 48 a line, no margins).
fn want_plan(items: &Value, page: PageInfo) -> Plan {
    let items: Vec<Item> = serde_json::from_value(items.clone()).unwrap();
    let caps = Capabilities::for_driver(Base::Mm80, None).unwrap();
    let grid = Grid {
        chars_per_line: 48,
        margin_left: 0,
        margin_right: 0,
    };
    plan(&drawing_layout(&items, &caps).unwrap(), &page, &grid).unwrap()
}

fn page(height: u32, custom: bool) -> PageInfo {
    PageInfo {
        printable_w: 576,
        printable_h: height,
        dpi_x: 203,
        dpi_y: 203,
        custom_length: custom,
    }
}

async fn until(what: &str, mut done: impl FnMut() -> bool) {
    let until = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < until, "never happened: {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn texts(plan: &Plan) -> Vec<String> {
    plan.cmds
        .iter()
        .filter_map(|c| match c {
            Cmd::Text { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

// ── through the routes ───────────────────────────────────────────────────────

#[tokio::test]
async fn a_job_is_drawn_under_its_job_id_and_the_answer_says_its_pages_and_what_was_skipped() {
    let f = start(&driver_entry(""));
    let items = json!([
        {"kind": "text", "text": "Чек", "align": "center", "bold": true, "size": "double"},
        {"kind": "pair", "left": "Хліб", "right": "25.00"},
        {"kind": "qr", "data": "https://example.com/r/7"},
        {"kind": "cut"},
        {"kind": "drawer"}
    ]);
    let (code, a) = print(&f.app, &job("wait", "order-7", items.clone())).await;
    assert_eq!(code, 200, "{a}");
    assert_eq!(a["outcome"], "printed", "{a}");
    assert_eq!(a["pages"], 1, "{a}");
    assert_eq!(
        a["skipped"],
        json!([{"index": 3, "kind": "cut"}, {"index": 4, "kind": "drawer"}]),
        "{a}"
    );
    let drawn = f.drawer.get(|s| s.drawn.clone());
    assert_eq!(drawn.len(), 1);
    let d = &drawn[0];
    assert_eq!(d.printer, "Receipt printer");
    assert_eq!(d.document, "order-7", "the queue's document is the job id");
    // The job fits the driver's own page: no length asked, the plan of that page.
    assert_eq!(d.wanted, None);
    assert_eq!(d.plan, want_plan(&items, page(1000, false)));
    assert_eq!(d.face, "Consolas");
    // Followed in the Windows queue (the fake's has let it go): printed.
    assert_eq!(*f.spooler.job_reads.lock().unwrap(), 1);
    assert_eq!(
        f.drawer.get(|s| s.measures.clone()),
        [("Receipt printer".to_string(), None, None)]
    );
}

#[tokio::test]
async fn a_long_job_asks_for_a_page_as_long_as_itself_and_is_one_page_when_the_driver_grants_it() {
    let f = start(&driver_entry("font = \"Lucida Console\""));
    let items = lines(100);
    let (code, a) = print(&f.app, &job("wait", "long", items.clone())).await;
    assert_eq!(code, 200, "{a}");
    assert_eq!(a["pages"], 1, "{a}");
    let d = f.drawer.get(|s| s.drawn[0].clone());
    // 100 lines of 24 px: 2400 px, longer than the driver's 1000. Asked: 2400 px and the
    // driver's 40 px of margins, in tenths of a millimetre at 203 dpi, and 2 mm.
    let first = Measured {
        page: page(1000, false),
        physical_h: 1040,
        face: "Lucida Console".into(),
    };
    assert_eq!(wanted_length(2400, &first), 3074);
    assert_eq!(d.wanted, Some(3074));
    let measures = f.drawer.get(|s| s.measures.clone());
    let font = Some("Lucida Console".to_string());
    assert_eq!(
        measures,
        [
            ("Receipt printer".to_string(), None, font.clone()),
            ("Receipt printer".to_string(), Some(3074), font)
        ]
    );
    assert!(!d.plan.cmds.contains(&Cmd::PageBreak));
    assert_eq!(d.plan.pages, 1);
    assert_eq!(texts(&d.plan).len(), 100);
    assert_eq!(d.face, "Lucida Console");
}

#[tokio::test]
async fn a_long_job_on_a_driver_that_keeps_its_page_goes_on_its_pages_and_the_answer_says_how_many()
{
    let f = start(&driver_entry(""));
    f.drawer.set(|s| s.grants = false);
    let items = lines(100);
    let (code, a) = print(&f.app, &job("wait", "long", items.clone())).await;
    assert_eq!(code, 200, "{a}");
    // 1000 px hold 41 lines of 24: 41 + 41 + 18.
    assert_eq!(a["pages"], 3, "{a}");
    let d = f.drawer.get(|s| s.drawn[0].clone());
    assert_eq!(d.wanted, Some(3074), "the length was asked");
    assert_eq!(d.plan, want_plan(&items, page(1000, false)));
    assert_eq!(d.plan.pages, 3);
    let want: Vec<String> = (0..100).map(|i| format!("line {i}")).collect();
    assert_eq!(texts(&d.plan), want, "every line once, in order");
}

#[tokio::test]
async fn queue_mode_answers_at_once_and_a_repeat_tells_the_pages_of_the_first() {
    let f = start(&driver_entry(""));
    let body = job("queue", "q-1", lines(3));
    let (code, a) = print(&f.app, &body).await;
    assert_eq!((code, &a["outcome"]), (200, &json!("queued")), "{a}");
    assert!(a.get("pages").is_none(), "{a}");
    until("the drawing", || f.drawer.get(|s| s.drawn.len()) == 1).await;
    let (_, a) = print(&f.app, &body).await;
    assert_eq!(a["outcome"], "printed", "{a}");
    assert_eq!(a["duplicate"], true, "{a}");
    assert_eq!(a["pages"], 1, "{a}");
    assert_eq!(
        *f.spooler.job_reads.lock().unwrap(),
        0,
        "queue mode never looks"
    );
    assert_eq!(f.drawer.get(|s| s.drawn.len()), 1, "drawn twice");
}

#[tokio::test]
async fn text_is_not_held_to_a_code_page_but_a_control_character_is_refused_at_once() {
    let f = start(&driver_entry("base = \"58mm\""));
    let (code, a) = print(
        &f.app,
        &job(
            "wait",
            "uk",
            json!([{"kind": "text", "text": "Ґудзик і їжак, ЄС"}]),
        ),
    )
    .await;
    assert_eq!(code, 200, "{a}");
    let (code, a) = print(
        &f.app,
        &job(
            "wait",
            "bell",
            json!([{"kind": "text", "text": "ok"}, {"kind": "text", "text": "a\u{7}"}]),
        ),
    )
    .await;
    assert_eq!(code, 400, "{a}");
    assert_eq!(a["reason_code"], "char_not_in_code_page", "{a}");
    assert_eq!(a["item_index"], 1, "{a}");
    assert_eq!(f.drawer.get(|s| s.drawn.len()), 1);
}

#[tokio::test]
async fn a_driver_that_hangs_times_the_job_out_the_next_is_not_drawn_and_nothing_starts_late() {
    let f = start(&format!("write_timeout_ms = 300\n{}", driver_entry("")));
    f.drawer.set(|s| s.hold = true);
    let t = Instant::now();
    let (code, a) = print(&f.app, &job("wait", "hung", lines(1))).await;
    assert!(t.elapsed() < Duration::from_secs(3), "{:?}", t.elapsed());
    assert_eq!(code, 502, "{a}");
    assert_eq!(a["reason_code"], "device_timeout", "{a}");
    // The blocked call still holds the printer's one job in flight: the next is not drawn at
    // all, and says why at once.
    let t = Instant::now();
    let (_, a) = print(&f.app, &job("wait", "next", lines(1))).await;
    assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
    assert_eq!(a["reason_code"], "device_timeout", "{a}");
    assert!(
        a["reason_text"].as_str().unwrap().contains("earlier job"),
        "{a}"
    );
    assert_eq!(f.drawer.get(|s| s.measures.len()), 1);
    // The driver answers at last: the job the service gave up on is not started then.
    f.drawer.set(|s| s.hold = false);
    let mut n = 0;
    let a = loop {
        n += 1;
        let (_, a) = print(&f.app, &job("wait", &format!("after-{n}"), lines(1))).await;
        if a["outcome"] == "printed" || n >= 100 {
            break a;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(a["outcome"], "printed", "{a}");
    let documents: Vec<String> = f
        .drawer
        .get(|s| s.drawn.iter().map(|d| d.document.clone()).collect());
    assert_eq!(
        documents,
        [format!("after-{n}")],
        "the abandoned job was drawn"
    );
    assert_eq!(
        f.drawer.get(|s| s.draws),
        2,
        "the abandoned job asked to go on once, and stopped"
    );
}

#[tokio::test]
async fn a_failure_names_the_windows_call_and_its_step_decides_the_reason() {
    let f = start(&driver_entry(""));
    let rows: Vec<(DrawError, bool, u16, &str, &str)> = vec![
        (
            DrawError::Failed {
                step: DrawStep::Open,
                error: SpoolError::new("OpenPrinterW", 1801, "The printer name is invalid."),
            },
            true,
            502,
            "device_connect",
            "OpenPrinterW failed (Windows error 1801): The printer name is invalid.",
        ),
        (
            DrawError::Refused(prompting_port("FILE:").unwrap()),
            true,
            502,
            "device_connect",
            "is not printed to: its port FILE: asks for a file name",
        ),
        (
            DrawError::Failed {
                step: DrawStep::Draw,
                error: SpoolError::new("ExtTextOutW", 8, "Not enough memory."),
            },
            false,
            502,
            "device_write",
            "ExtTextOutW failed (Windows error 8)",
        ),
        (
            DrawError::Failed {
                step: DrawStep::StartDoc,
                error: SpoolError::new("StartDocW", 5, "Access is denied."),
            },
            false,
            502,
            "device_connect",
            "StartDocW failed (Windows error 5)",
        ),
    ];
    for (i, (e, at_measure, code, reason, text)) in rows.into_iter().enumerate() {
        f.drawer.set(|s| {
            if at_measure {
                s.fail_measure = Some(e);
            } else {
                s.fail_draw = Some(e);
            }
        });
        let (c, a) = print(&f.app, &job("wait", &format!("f{i}"), lines(1))).await;
        assert_eq!(c, code, "{a}");
        assert_eq!(a["outcome"], "failed", "{a}");
        assert_eq!(a["reason_code"], reason, "{a}");
        let t = a["reason_text"].as_str().unwrap();
        assert!(t.starts_with("Windows printer \"Receipt printer\""), "{t}");
        assert!(t.contains(text), "want {text:?} in {t:?}");
        let (_, st) = get(&f.app, "/v1/printers").await;
        assert_eq!(st["printers"][0]["state"], "unreachable", "{st}");
    }
    // Not retried; the next job goes on.
    let (_, a) = print(&f.app, &job("wait", "ok", lines(1))).await;
    assert_eq!(a["outcome"], "printed", "{a}");
    let documents: Vec<String> = f
        .drawer
        .get(|s| s.drawn.iter().map(|d| d.document.clone()).collect());
    assert_eq!(documents, ["ok"]);
}

#[tokio::test]
async fn the_printers_state_shows_the_drivers_page_the_grid_and_the_font_windows_gave() {
    let f = start(&driver_entry(""));
    let (_, v) = get(&f.app, "/v1/printers").await;
    let st = &v["printers"][0];
    assert_eq!(st["method"], "windows_driver");
    assert!(st.get("page").is_none(), "not asked yet: {st}");
    assert_eq!(
        st["capabilities"],
        json!({"base": "80mm", "chars_per_line": 48, "code_page": "unicode",
               "code_page_number": 0, "cut": "none", "qr": "native", "drawer": false})
    );
    f.drawer.set(|s| s.face = "Courier New".into());
    let (code, v) = get(&f.app, "/v1/printers/front/status?wait_ms=2000").await;
    assert_eq!(code, 200);
    assert_eq!(v["state"], "ready", "{v}");
    let page: DriverPage = serde_json::from_value(v["page"].clone()).unwrap();
    assert_eq!(
        page,
        DriverPage {
            printable_width_px: 576,
            printable_height_px: 1000,
            printable_width_mm: 72.1,
            dpi_x: 203,
            dpi_y: 203,
            cell_width_px: 12,
            cell_height_px: 24,
            font: "Courier New".into(),
            font_height_px: 22,
        }
    );
    // A driver that cannot be asked: unreachable, saying why.
    f.drawer.set(|s| {
        s.fail_measure = Some(DrawError::Failed {
            step: DrawStep::Context,
            error: SpoolError::new("CreateDCW", 1801, "The printer name is invalid."),
        })
    });
    let (_, v) = get(&f.app, "/v1/printers/front/status?wait_ms=2000").await;
    assert_eq!(v["state"], "unreachable", "{v}");
    assert!(
        v["last_error"]
            .as_str()
            .unwrap()
            .contains("CreateDCW failed"),
        "{v}"
    );
    // A page too narrow for the grid: unreachable, saying so.
    f.drawer.set(|s| s.width = 100);
    let (_, v) = get(&f.app, "/v1/printers/front/status?wait_ms=2000").await;
    assert_eq!(v["state"], "unreachable", "{v}");
    assert!(
        v["last_error"]
            .as_str()
            .unwrap()
            .contains("cannot hold the grid"),
        "{v}"
    );
}

#[tokio::test]
async fn looks_at_a_driver_that_hangs_are_bounded() {
    let f = start(&driver_entry(""));
    f.drawer.set(|s| s.hold = true);
    for _ in 0..READS_IN_FLIGHT {
        let (_, v) = get(&f.app, "/v1/printers/front/status?wait_ms=100").await;
        assert_eq!(v["state"], "unknown", "{v}");
    }
    let t = Instant::now();
    let (_, v) = get(&f.app, "/v1/printers/front/status?wait_ms=5000").await;
    assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
    assert_eq!(v["state"], "unknown", "{v}");
    assert!(
        v["last_error"].as_str().unwrap().contains("earlier looks"),
        "{v}"
    );
}

#[tokio::test]
async fn the_test_sheet_tells_what_the_driver_said_and_has_every_ukrainian_letter_and_a_qr() {
    let f = start(&driver_entry("margin_right_mm = 1.5"));
    let (code, a) = post(&f.app, "/v1/printers/front/test?wait_ms=5000").await;
    assert_eq!(code, 200, "{a}");
    assert_eq!(a["outcome"], "printed", "{a}");
    assert_eq!(a["skipped"][0]["kind"], "cut", "{a}");
    let d = f.drawer.get(|s| s.drawn[0].clone());
    let t = texts(&d.plan);
    // The grid is narrower by the 1.5 mm margin (12 px): 564 / 48 = 11 px a character.
    for want in [
        "method: windows_driver",
        "printer: Receipt printer",
        "chars per line: 48",
        "printable width: 72.1 mm, 576 px",
        "page height: 1000 px; resolution 203 x 203 dpi",
        "cell: 11 x 22 px",
        "font: Consolas, 21 px",
        "font asked:",
        "Consolas, Lucida Console, Courier New",
        "margins: left 0.0 mm, right 1.5 mm",
        "АБВГҐДЕЄЖЗИІЇЙКЛМНОПРСТУФХЦЧШЩЬЮЯ",
        "абвгґдеєжзиіїйклмнопрстуфхцчшщьюя",
        "123456789012345678901234567890123456789012345678",
    ] {
        assert!(
            t.iter().any(|l| l == want),
            "{want:?} is not on the sheet: {t:#?}"
        );
    }
    assert!(
        d.plan
            .cmds
            .iter()
            .filter(|c| matches!(c, Cmd::Rect { .. }))
            .count()
            > 20,
        "the QR's modules and the rules"
    );
    // A driver that could not be asked (this once): the sheet says why.
    f.drawer.set(|s| {
        s.fail_measure = Some(DrawError::Failed {
            step: DrawStep::Open,
            error: SpoolError::new("OpenPrinterW", 1801, "The printer name is invalid."),
        })
    });
    let (_, a) = post(&f.app, "/v1/printers/front/test?wait_ms=5000").await;
    assert_eq!(a["outcome"], "printed", "{a}");
    let d = f.drawer.get(|s| s.drawn[1].clone());
    assert!(
        texts(&d.plan)
            .iter()
            .any(|l| l.starts_with("page: not measured (device_connect:")),
        "{:#?}",
        texts(&d.plan)
    );
}

#[tokio::test]
async fn a_qr_too_big_for_the_drivers_page_is_refused_at_once_or_fails_when_found_at_print_time() {
    let longest = "x".repeat(print_contract::MAX_QR_DATA_BYTES);
    let qr = json!([{"kind": "qr", "data": longest}]);
    // 58 mm, never asked: the usual 384 px hold 177 modules of 2 px — accepted; the driver's
    // page is 300 px (9 px a character, a 288 px grid): found at print time, failed.
    let f = start(&driver_entry("base = \"58mm\""));
    f.drawer.set(|s| s.width = 300);
    let (code, a) = print(&f.app, &job("wait", "q1", qr.clone())).await;
    assert_eq!(code, 502, "{a}");
    assert_eq!(a["outcome"], "failed", "{a}");
    assert_eq!(a["reason_code"], "bad_item", "{a}");
    assert!(
        a["reason_text"].as_str().unwrap().contains("177 modules"),
        "{a}"
    );
    // Now the page is known: refused before it is queued, naming the item.
    let (code, a) = print(&f.app, &job("wait", "q2", qr)).await;
    assert_eq!(code, 400, "{a}");
    assert_eq!(a["outcome"], "refused", "{a}");
    assert_eq!(a["reason_code"], "bad_item", "{a}");
    assert_eq!(a["item_index"], 0, "{a}");
    assert_eq!(f.drawer.get(|s| s.draws), 0);
}

/// `printer = "@default"`: the printer is asked of Windows at every job and every look, and
/// nothing learned of one is held for the next.
#[tokio::test]
async fn a_default_printer_is_drawn_measured_and_shown_as_windows_names_it_each_time() {
    let (first, then) = ("POS (redirected 3)", "POS (redirected 7)");
    let entry = driver_entry("base = \"58mm\"").replace("Receipt printer", "@default");
    let f = start(&entry);
    let default = |name: Option<&str>| *f.spooler.default.lock().unwrap() = name.map(String::from);

    default(Some(first));
    f.drawer.set(|s| s.width = 300);
    let (_, v) = get(&f.app, "/v1/printers/front/status?wait_ms=2000").await;
    assert_eq!(v["state"], "ready", "{v}");
    assert_eq!(v["system_printer"], first, "{v}");
    assert_eq!(v["page"]["printable_width_px"], 300, "{v}");

    // Another printer, with a wider page: a QR the first one's page cannot hold is not refused
    // because of it.
    default(Some(then));
    f.drawer.set(|s| s.width = 384);
    let longest = "x".repeat(print_contract::MAX_QR_DATA_BYTES);
    let qr = json!([{"kind": "qr", "data": longest}]);
    let (code, a) = print(&f.app, &job("wait", "j", qr)).await;
    assert_eq!(code, 200, "{a}");
    assert_eq!(a["system_printer"], then, "{a}");
    assert_eq!(f.drawer.get(|s| s.drawn[0].printer.clone()), then);
    let measured: Vec<String> = f
        .drawer
        .get(|s| s.measures.iter().map(|m| m.0.clone()).collect());
    assert_eq!(measured[0], first);
    assert!(measured[1..].iter().all(|m| m == then), "{measured:?}");
    let (_, v) = get(&f.app, "/v1/printers").await;
    assert_eq!(v["printers"][0]["system_printer"], then, "{v}");
    assert_eq!(v["printers"][0]["page"]["printable_width_px"], 384, "{v}");

    // The test page says which printer it is.
    let (_, a) = post(&f.app, "/v1/printers/front/test?wait_ms=5000").await;
    assert_eq!(a["system_printer"], then, "{a}");
    let sheet = texts(&f.drawer.get(|s| s.drawn[1].plan.clone())).join(" ");
    assert!(sheet.contains("printer: @default = POS"), "{sheet}");
    assert!(sheet.contains("(redirected 7)"), "{sheet}");

    // None at all: failed, and the page of the last one is not shown as anybody's.
    default(None);
    let draws = f.drawer.get(|s| s.draws);
    let (code, a) = print(&f.app, &job("wait", "none", lines(1))).await;
    assert_eq!(code, 502, "{a}");
    assert_eq!(a["reason_code"], "device_connect", "{a}");
    let t = a["reason_text"].as_str().unwrap();
    assert!(t.contains("there is no default printer"), "{t}");
    let (_, v) = get(&f.app, "/v1/printers/front/status?wait_ms=2000").await;
    assert_eq!(v["state"], "unreachable", "{v}");
    assert!(v.get("system_printer").is_none(), "{v}");
    assert!(v.get("page").is_none(), "{v}");
    assert_eq!(f.drawer.get(|s| s.draws), draws);
}

/// This build has no print system: a `windows_driver` printer (one only a Windows build
/// accepts) fails every job saying why.
#[cfg(not(windows))]
#[tokio::test]
async fn a_build_without_windows_says_so() {
    let settings = Settings::from_toml_on(&driver_entry(""), Platform::Windows).unwrap();
    let app = print_service::api::router(Registry::start(&settings));
    let (code, a) = print(&app, &job("wait", "j", lines(1))).await;
    assert_eq!(code, 502, "{a}");
    assert_eq!(a["reason_code"], "device_connect");
    assert!(
        a["reason_text"]
            .as_str()
            .unwrap()
            .contains("\"windows_driver\" works only on Windows"),
        "{a}"
    );
}

// ── the pure tables ──────────────────────────────────────────────────────────

#[test]
fn the_failing_step_decides_the_reason_code() {
    let rows = [
        (DrawStep::Open, "device_connect"),
        (DrawStep::Settings, "device_connect"),
        (DrawStep::Context, "device_connect"),
        (DrawStep::Font, "device_connect"),
        (DrawStep::StartDoc, "device_connect"),
        (DrawStep::StartPage(1), "device_connect"),
        (DrawStep::StartPage(2), "device_write"),
        (DrawStep::Draw, "device_write"),
        (DrawStep::EndPage, "device_write"),
        (DrawStep::EndDoc, "device_write"),
    ];
    for (step, code) in rows {
        assert_eq!(reason_for_draw_step(step), code, "{step:?}");
    }
    assert_eq!(reason::DEVICE_WRITE, "device_write");
}

#[test]
fn a_port_that_asks_for_a_file_name_is_refused() {
    for port in ["FILE:", "file:", " PORTPROMPT: ", "portprompt:"] {
        let why = prompting_port(port).unwrap_or_else(|| panic!("{port:?} was taken"));
        assert!(why.contains("asks for a file name"), "{why}");
    }
    for port in [
        "USB001",
        "IP_192.0.2.10",
        "COM1:",
        "LPT1:",
        "nul:",
        "print-service-test-port",
        "",
    ] {
        assert_eq!(prompting_port(port), None, "{port:?}");
    }
}

#[test]
fn the_length_asked_holds_the_job_and_the_drivers_margins_and_is_at_most_the_longest_paper() {
    let m = Measured {
        page: page(1000, false),
        physical_h: 1040,
        face: "Consolas".into(),
    };
    // (2400 + 40) px at 203 dpi = 3053.005 tenths of a millimetre → 3054, and 2 mm.
    assert_eq!(wanted_length(2400, &m), 3074);
    assert_eq!(wanted_length(0, &m), 51 + 20);
    assert_eq!(wanted_length(1_000_000, &m), LONGEST_PAPER);
    assert_eq!(LONGEST_PAPER, 32767);
    let m300 = Measured {
        page: PageInfo {
            dpi_y: 300,
            ..page(1000, false)
        },
        physical_h: 1000,
        face: "Consolas".into(),
    };
    // 3000 px at 300 dpi = 254 mm exactly.
    assert_eq!(wanted_length(3000, &m300), 2540 + 20);
}

#[test]
fn before_the_driver_is_asked_the_base_is_planned_on_its_usual_page() {
    assert_eq!(nominal_page(Base::Mm58).printable_w, 384);
    assert_eq!(nominal_page(Base::Mm80).printable_w, 576);
    assert!(nominal_page(Base::Mm80).custom_length);
    let m = Measured {
        page: page(3200, false),
        physical_h: 3240,
        face: "Consolas".into(),
    };
    let grid = Metrics {
        grid_x: 0,
        grid_w: 576,
        cell_w: 12,
        cell_h: 24,
    };
    assert_eq!(
        driver_page(&m, &grid),
        DriverPage {
            printable_width_px: 576,
            printable_height_px: 3200,
            printable_width_mm: 72.1,
            dpi_x: 203,
            dpi_y: 203,
            cell_width_px: 12,
            cell_height_px: 24,
            font: "Consolas".into(),
            font_height_px: 22,
        }
    );
}
