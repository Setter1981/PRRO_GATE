//! Version 2 of the contract against Windows printers, without Windows: `windows_raw` and
//! `windows_driver` described in the request, through a fake print system and a fake driver (the
//! seams of `tests/windows_queue.rs` and `tests/driver.rs`, where the devices themselves are
//! tested) — and the service of a person's Windows session with no settings file.

use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::Request;
use axum::Router;
use print_contract::{v2, Base, Item, SystemPrinter};
use print_service::caps::{Capabilities, Overrides};
use print_service::config::Platform;
use print_service::driver::{DrawError, Drawer, Measured};
use print_service::plan::{plan, Grid, PageInfo, Plan};
use print_service::printers::{Registry, Systems};
use print_service::render::{drawing_layout, render};
use print_service::spooler::{HandOverError, JobView, PrinterView, SpoolError, Spooler};
use print_service::{session, Settings};
use serde_json::{json, Value};
use tower::ServiceExt;

/// A driver's page: 80 mm paper, 576 × 1000 px printable at 203 dpi.
const PAGE: PageInfo = PageInfo {
    printable_w: 576,
    printable_h: 1000,
    dpi_x: 203,
    dpi_y: 203,
    custom_length: false,
};

#[derive(Default)]
struct Seen {
    /// The account's default printer.
    default: Option<String>,
    /// Hand-overs to the queue: (printer, document, bytes).
    raw: Vec<(String, String, Vec<u8>)>,
    /// Drawings: (printer, document, plan, face).
    drawn: Vec<(String, String, Plan, String)>,
}

/// Windows as far as these tests need it: every printer is ready and takes every job at once.
#[derive(Default)]
struct FakeWindows(Mutex<Seen>);

impl FakeWindows {
    fn get<T>(&self, f: impl FnOnce(&Seen) -> T) -> T {
        f(&self.0.lock().unwrap())
    }

    fn default_is(&self, name: Option<&str>) {
        self.0.lock().unwrap().default = name.map(String::from);
    }
}

impl Spooler for FakeWindows {
    fn print_raw(
        &self,
        printer: &str,
        document: &str,
        bytes: &[u8],
        _go_on: &dyn Fn() -> bool,
    ) -> Result<u32, HandOverError> {
        let mut seen = self.0.lock().unwrap();
        seen.raw
            .push((printer.into(), document.into(), bytes.to_vec()));
        Ok(7)
    }

    fn printer(&self, _printer: &str) -> Result<PrinterView, SpoolError> {
        Ok(PrinterView {
            status: 0,
            attributes: 0,
        })
    }

    fn job(&self, _printer: &str, _job: u32) -> Result<Option<JobView>, SpoolError> {
        Ok(None)
    }

    fn printers(&self) -> Result<Vec<SystemPrinter>, SpoolError> {
        Ok(vec![SystemPrinter {
            name: "POS-80".into(),
            driver: "Generic / Text Only".into(),
            port: "USB001".into(),
            default: true,
        }])
    }

    fn default_printer(&self) -> Result<Option<String>, SpoolError> {
        Ok(self.0.lock().unwrap().default.clone())
    }
}

impl Drawer for FakeWindows {
    fn measure(
        &self,
        _printer: &str,
        _wanted_length: Option<u32>,
        font: Option<&str>,
    ) -> Result<Measured, DrawError> {
        Ok(Measured {
            page: PAGE,
            physical_h: 1040,
            face: font.unwrap_or("Consolas").into(),
        })
    }

    fn draw(
        &self,
        printer: &str,
        document: &str,
        _wanted_length: Option<u32>,
        plan: &Plan,
        face: &str,
        _go_on: &dyn Fn() -> bool,
    ) -> Result<u32, DrawError> {
        let mut seen = self.0.lock().unwrap();
        seen.drawn
            .push((printer.into(), document.into(), plan.clone(), face.into()));
        Ok(8)
    }
}

/// The routes of a service with these settings on the fake Windows.
fn on(windows: &Arc<FakeWindows>, settings: &Settings) -> Router {
    let spooler: Arc<dyn Spooler> = windows.clone();
    let drawer: Arc<dyn Drawer> = windows.clone();
    let reg = Registry::start_with_drawer(settings, Some(spooler), Some(drawer));
    print_service::api::router(reg)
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
        .body(Body::from(serde_json::to_vec(body).unwrap()))
        .unwrap();
    send(app, req).await
}

fn look(connection: &Value, profile: &Value) -> Value {
    json!({"schema_version": 2, "printer": {"connection": connection, "profile": profile}})
}

fn job(connection: &Value, profile: &Value, job_id: &str, items: &Value) -> Value {
    let mut body = look(connection, profile);
    body["mode"] = json!("wait");
    body["job_id"] = json!(job_id);
    body["items"] = items.clone();
    body
}

fn items_of(items: &Value) -> Vec<Item> {
    serde_json::from_value(items.clone()).unwrap()
}

/// The plan of `items` with this many characters a line and these margins, in tenths of a
/// millimetre.
fn want_plan(items: &Value, chars_per_line: u16, margins: (u16, u16)) -> Plan {
    let caps = Capabilities::for_driver(Base::Mm80, Some(chars_per_line)).unwrap();
    let grid = Grid {
        chars_per_line,
        margin_left: margins.0,
        margin_right: margins.1,
    };
    plan(
        &drawing_layout(&items_of(items), &caps).unwrap(),
        &PAGE,
        &grid,
    )
    .unwrap()
}

#[tokio::test]
async fn a_described_windows_raw_printer_gets_the_bytes_by_its_name_or_as_the_default_one() {
    let windows = Arc::new(FakeWindows::default());
    windows.default_is(Some("POS (redirected 3)"));
    let app = on(&windows, &Settings::default());
    let items = json!([{"kind": "text", "text": "Хліб"}, {"kind": "cut"}]);
    let profile = json!({"base": "80mm", "code_page": "cp1251"});

    let named = json!({"kind": "windows_raw", "printer": "POS-80"});
    let (code, a) = post(&app, "/v2/print", &job(&named, &profile, "one", &items)).await;
    assert_eq!((code, a["outcome"].as_str()), (200, Some("printed")), "{a}");
    assert!(a["system_printer"].is_null(), "{a}");
    let default = json!({"kind": "windows_raw", "printer": "@default"});
    let (code, a) = post(&app, "/v2/print", &job(&default, &profile, "two", &items)).await;
    assert_eq!((code, a["outcome"].as_str()), (200, Some("printed")), "{a}");
    assert_eq!(a["system_printer"], "POS (redirected 3)", "{a}");

    let over = Overrides {
        code_page: Some("cp1251".into()),
        ..Overrides::default()
    };
    let caps = Capabilities::build(Base::Mm80, &over).unwrap();
    let bytes = render(&items_of(&items), &caps).unwrap().bytes;
    assert_eq!(
        windows.get(|s| s.raw.clone()),
        [
            ("POS-80".to_string(), "one".to_string(), bytes.clone()),
            ("POS (redirected 3)".to_string(), "two".to_string(), bytes)
        ]
    );

    // One name in any letters is one printer; `@default` is a printer of its own.
    let small = json!({"kind": "windows_raw", "printer": "pos-80"});
    let (_, a) = post(&app, "/v2/print", &job(&small, &profile, "one", &items)).await;
    assert_eq!(a["duplicate"], true, "{a}");
    for (connection, key) in [
        (&named, "windows_raw:pos-80"),
        (&default, "windows_raw:@default"),
    ] {
        let (code, st) = post(&app, "/v2/look", &look(connection, &profile)).await;
        assert_eq!(code, 200, "{st}");
        assert_eq!(st["name"], key, "{st}");
        assert_eq!(
            (st["method"].as_str(), st["state"].as_str()),
            (Some("windows_raw"), Some("ready")),
            "{st}"
        );
    }
}

/// `\\server\printer`: Windows would sign in to that computer as the service, for whoever asked. Only
/// the settings may name such a printer.
#[tokio::test]
async fn a_request_may_not_describe_a_windows_printer_of_another_computer() {
    let windows = Arc::new(FakeWindows::default());
    let app = on(&windows, &Settings::default());
    let items = json!([{"kind": "text", "text": "x"}]);
    let profile = json!({"base": "80mm"});
    for name in [
        r"\\server\POS-80",
        r"\\192.0.2.10\x",
        r" \\server\x",
        "//server/x",
    ] {
        for kind in ["windows_raw", "windows_driver"] {
            let connection = json!({"kind": kind, "printer": name});
            let label = json!({"connection": connection, "label_profile": {"language": "zpl"}});
            let mut asked = vec![
                ("/v2/print", job(&connection, &profile, "one", &items)),
                ("/v2/look", look(&connection, &profile)),
                ("/v2/test", look(&connection, &profile)),
            ];
            if kind == "windows_raw" {
                let raw = json!({"schema_version": 2, "connection": connection, "mode": "wait",
                                 "data": "G0BYCg=="});
                asked.push(("/v2/raw", raw));
                let test = json!({"schema_version": 2, "printer": label, "mode": "wait",
                                  "label": {"width_mm": 58, "height_mm": 40}});
                asked.push(("/v2/label/test", test));
            }
            for (path, body) in asked {
                let (code, a) = post(&app, path, &body).await;
                assert_eq!(code, 400, "{path} {kind} {name}: {a}");
                assert_eq!(a["reason_code"], "bad_printer", "{path} {name}: {a}");
            }
        }
    }
    assert!(windows.get(|s| s.raw.is_empty() && s.drawn.is_empty()));

    // Named in the settings it is printed to, by its name and described alike.
    let toml = "[[printer]]\nname = \"far\"\nmethod = \"windows_raw\"\n\
                printer = '\\\\server\\POS-80'\nbase = \"80mm\"\n";
    let settings = Settings::from_toml_on(toml, Platform::Windows).unwrap();
    let app = on(&windows, &settings);
    let by_name = json!({"schema_version": 1, "printer": "far", "mode": "wait", "items": items});
    let far = json!({"kind": "windows_raw", "printer": r"\\server\POS-80"});
    for (path, body) in [
        ("/v1/print", by_name),
        ("/v2/print", job(&far, &profile, "two", &items)),
    ] {
        let (code, a) = post(&app, path, &body).await;
        assert_eq!(
            (code, a["outcome"].as_str()),
            (200, Some("printed")),
            "{path}: {a}"
        );
    }
    let printers = windows.get(|s| s.raw.iter().map(|r| r.0.clone()).collect::<Vec<_>>());
    assert_eq!(printers, [r"\\server\POS-80", r"\\server\POS-80"]);
}

/// Two registers on one Windows printer, each with a profile, a font and margins of its own.
#[tokio::test]
async fn each_job_of_a_described_windows_driver_printer_is_drawn_with_its_own_profile_and_font() {
    let windows = Arc::new(FakeWindows::default());
    let app = on(&windows, &Settings::default());
    let items = json!([{"kind": "pair", "left": "Чай", "right": "1,00"}]);
    let first = json!({"kind": "windows_driver", "printer": "POS-80"});
    let second = json!({"kind": "windows_driver", "printer": "pos-80", "font": "Lucida Console",
                        "margin_left_mm": 2.5, "margin_right_mm": 1});
    let narrow = json!({"base": "80mm", "chars_per_line": 32});

    for (connection, profile, id) in [
        (&first, json!({"base": "80mm"}), "a"),
        (&second, narrow.clone(), "b"),
    ] {
        let (code, a) = post(&app, "/v2/print", &job(connection, &profile, id, &items)).await;
        assert_eq!((code, a["outcome"].as_str()), (200, Some("printed")), "{a}");
        assert_eq!(a["pages"], 1, "{a}");
    }
    // The queue is the first one's, and so is the printer's name.
    assert_eq!(
        windows.get(|s| s.drawn.clone()),
        [
            (
                "POS-80".to_string(),
                "a".to_string(),
                want_plan(&items, 48, (0, 0)),
                "Consolas".to_string()
            ),
            (
                "POS-80".to_string(),
                "b".to_string(),
                want_plan(&items, 32, (25, 10)),
                "Lucida Console".to_string()
            )
        ]
    );

    // A look answers the grid and the font of the one who asks.
    let mut cells = Vec::new();
    for (connection, profile, face) in [
        (&first, json!({"base": "80mm"}), "Consolas"),
        (&second, narrow, "Lucida Console"),
    ] {
        let (code, st) = post(&app, "/v2/look", &look(connection, &profile)).await;
        assert_eq!(code, 200, "{st}");
        let st: v2::PrinterStatus = serde_json::from_value(st).unwrap();
        assert_eq!(st.name, "windows_driver:pos-80");
        assert_eq!(st.capabilities.code_page, "unicode");
        let page = st.page.unwrap();
        assert_eq!(page.font, face);
        cells.push(page.cell_width_px);
    }
    assert!(cells[0] < cells[1], "{cells:?}");
}

#[tokio::test]
async fn the_feeds_of_a_profile_are_drawn_and_a_cut_after_is_not_for_a_driver() {
    let windows = Arc::new(FakeWindows::default());
    let app = on(&windows, &Settings::default());
    let connection = json!({"kind": "windows_driver", "printer": "POS-80"});
    let items = json!([{"kind": "text", "text": "x"}]);
    let profile = json!({"base": "80mm", "feed_before": 2, "feed_after": 3});
    let (code, a) = post(&app, "/v2/print", &job(&connection, &profile, "a", &items)).await;
    assert_eq!(code, 200, "{a}");
    let with_feeds = json!([
        {"kind": "feed", "lines": 2},
        {"kind": "text", "text": "x"},
        {"kind": "feed", "lines": 3}
    ]);
    assert_eq!(
        windows.get(|s| s.drawn[0].2.clone()),
        want_plan(&with_feeds, 48, (0, 0))
    );
    let profile = json!({"base": "80mm", "cut_after": true});
    let (code, a) = post(&app, "/v2/print", &job(&connection, &profile, "b", &items)).await;
    assert_eq!(
        (code, a["reason_code"].as_str()),
        (400, Some("bad_printer")),
        "{a}"
    );
}

/// A driver draws every letter; only what its grid does not hold (an emoji) is replaced.
#[tokio::test]
async fn a_driver_draws_every_letter_and_an_emoji_as_a_question_mark() {
    let windows = Arc::new(FakeWindows::default());
    let app = on(&windows, &Settings::default());
    let connection = json!({"kind": "windows_driver", "printer": "POS-80"});
    let items = |t: &str| json!([{"kind": "text", "text": t}]);
    let issued = items("Їжа «і» 5 ₴ 😀");
    let profile = json!({"base": "80mm"});
    let (code, a) = post(&app, "/v2/print", &job(&connection, &profile, "a", &issued)).await;
    assert_eq!((code, a["outcome"].as_str()), (200, Some("printed")), "{a}");
    assert_eq!(a["substituted"], json!({"count": 1, "characters": "😀"}));
    let want = want_plan(&items("Їжа «і» 5 ₴ ?"), 48, (0, 0));
    assert_eq!(windows.get(|s| s.drawn[0].2.clone()), want);

    let profile = json!({"base": "80mm", "unencodable": "refuse"});
    let (code, a) = post(&app, "/v2/print", &job(&connection, &profile, "b", &issued)).await;
    assert_eq!(code, 400, "{a}");
    assert_eq!(a["reason_code"], "char_not_in_code_page", "{a}");
}

/// The first client's terminal server: the service of a person's session, no settings file, the
/// printer of the session described in the request.
#[tokio::test]
async fn a_session_without_a_settings_file_prints_on_the_sessions_default_printer() {
    let windows = Arc::new(FakeWindows::default());
    windows.default_is(Some("Receipts (redirected 12)"));
    let port = session::port(9200, 12).unwrap();
    let settings = session::for_session(Settings::default(), 12, port);
    let app = on(&windows, &settings);

    let (_, about) = get(&app, "/v2/about").await;
    let about: v2::About = serde_json::from_value(about).unwrap();
    assert_eq!(about.session, Some(12));
    assert_eq!(about.listen, "127.0.0.1:9212");
    assert_eq!(
        about.connections,
        ["tcp", "windows_raw", "windows_driver", "serial", "usb"]
    );

    let default = json!({"kind": "windows_driver", "printer": "@default"});
    let profile = json!({"base": "80mm"});
    let items = json!([{"kind": "text", "text": "Дякуємо"}]);
    let (code, a) = post(&app, "/v2/print", &job(&default, &profile, "r1", &items)).await;
    assert_eq!((code, a["outcome"].as_str()), (200, Some("printed")), "{a}");
    assert_eq!(a["system_printer"], "Receipts (redirected 12)", "{a}");

    // The person connected again: Windows gave the printer another name.
    windows.default_is(Some("Receipts (redirected 15)"));
    let (_, a) = post(&app, "/v2/print", &job(&default, &profile, "r2", &items)).await;
    assert_eq!(a["system_printer"], "Receipts (redirected 15)", "{a}");
    let drawn = windows.get(|s| s.drawn.clone());
    let printers: Vec<&str> = drawn.iter().map(|d| d.0.as_str()).collect();
    assert_eq!(
        printers,
        ["Receipts (redirected 12)", "Receipts (redirected 15)"]
    );
    assert_eq!(drawn[0].2, want_plan(&items, 48, (0, 0)));

    let (code, st) = post(&app, "/v2/look", &look(&default, &profile)).await;
    assert_eq!((code, st["state"].as_str()), (200, Some("ready")), "{st}");
    assert_eq!(st["name"], "windows_driver:@default", "{st}");
    assert_eq!(st["system_printer"], "Receipts (redirected 15)", "{st}");

    // The test sheet says which printer Windows gave.
    let (code, a) = post(&app, "/v2/test", &look(&default, &profile)).await;
    assert_eq!((code, a["outcome"].as_str()), (200, Some("printed")), "{a}");
    let sheet = windows.get(|s| format!("{:?}", s.drawn.last().unwrap().2));
    assert!(sheet.contains("windows_driver:@default"), "{sheet}");
    assert!(sheet.contains("@default = Receipts"), "{sheet}");

    // Without a default printer the job fails, and says so.
    windows.default_is(None);
    let (code, a) = post(&app, "/v2/print", &job(&default, &profile, "r3", &items)).await;
    assert_eq!((code, a["outcome"].as_str()), (502, Some("failed")), "{a}");
}

/// The letters of a driver's page are the driver's: there is no code page to find.
#[tokio::test]
async fn the_test_sheet_of_a_windows_driver_has_no_code_pages() {
    let windows = Arc::new(FakeWindows::default());
    let app = on(&windows, &Settings::default());
    let printer = json!({"kind": "windows_driver", "printer": "POS-80"});
    for base in ["58mm", "80mm"] {
        let body = look(&printer, &json!({"base": base}));
        let (code, a) = post(&app, "/v2/test", &body).await;
        assert_eq!((code, a["outcome"].as_str()), (200, Some("printed")), "{a}");
        let sheet = windows.get(|s| format!("{:?}", s.drawn.last().unwrap().2));
        // The alphabet, which the block of code pages follows on other printers.
        assert!(sheet.contains("АБВГҐДЕЄЖЗИІЇЙ"), "{sheet}");
        for words in ["which code page", "cp866", "cp1125", "cp1251", "Її щастя"] {
            assert!(!sheet.contains(words), "{words}: {sheet}");
        }
    }
}

#[tokio::test]
async fn the_system_printers_are_listed_under_version_2() {
    let windows = Arc::new(FakeWindows::default());
    let app = on(&windows, &Settings::default());
    let (code, v) = get(&app, "/v2/system/printers?wait_ms=2000").await;
    assert_eq!(code, 200, "{v}");
    let list: v2::SystemPrinterList = serde_json::from_value(v).unwrap();
    assert_eq!((list.schema_version, list.supported), (2, true));
    assert_eq!(list.printers.len(), 1);
    assert_eq!(list.printers[0].name, "POS-80");
    assert!(list.printers[0].default);
    let (code, v) = get(&app, "/v2/system/printers?wait=1").await;
    assert_eq!((code, v["schema_version"].as_u64()), (400, Some(2)), "{v}");
}

/// The service of the computer runs under an account that has no default printer (the settings
/// file's own check is `tests/settings.rs`).
#[tokio::test]
async fn a_windows_service_refuses_a_described_default_printer() {
    let windows = Arc::new(FakeWindows::default());
    windows.default_is(Some("POS-80"));
    let app = on(&windows, &Settings::default().for_a_service().unwrap());
    let items = json!([{"kind": "text", "text": "x"}]);
    let profile = json!({"base": "80mm"});
    for kind in ["windows_raw", "windows_driver"] {
        let default = json!({"kind": kind, "printer": "@default"});
        for (path, body) in [
            ("/v2/print", job(&default, &profile, "a", &items)),
            ("/v2/look", look(&default, &profile)),
            ("/v2/test", look(&default, &profile)),
        ] {
            let (code, a) = post(&app, path, &body).await;
            assert_eq!(
                (code, a["reason_code"].as_str()),
                (400, Some("bad_printer")),
                "{path}: {a}"
            );
            let text = a["reason_text"].as_str().unwrap();
            for part in ["printer = \"@default\"", "system account", "session mode"] {
                assert!(text.contains(part), "{path}: {part:?} is not in {text}");
            }
        }
        // A printer by its name is a service's too.
        let named = json!({"kind": kind, "printer": "POS-80"});
        let (code, a) = post(&app, "/v2/print", &job(&named, &profile, "b", &items)).await;
        assert_eq!((code, a["outcome"].as_str()), (200, Some("printed")), "{a}");
    }
    assert_eq!(windows.get(|s| (s.raw.len(), s.drawn.len())), (1, 1));
}

/// A build without a print system (any system but Windows), here one without serial ports and USB
/// printers too.
#[tokio::test]
async fn a_build_without_windows_refuses_its_connections_and_does_not_name_them() {
    let none = Systems {
        spooler: None,
        drawer: None,
        serial: None,
        usb: None,
        ..Systems::this()
    };
    let reg = Registry::start_on(&Settings::default(), none);
    let app = print_service::api::router(reg);
    for kind in ["windows_raw", "windows_driver"] {
        let connection = json!({"kind": kind, "printer": "POS-80"});
        let body = look(&connection, &json!({"base": "80mm"}));
        let (code, a) = post(&app, "/v2/look", &body).await;
        assert_eq!(
            (code, a["reason_code"].as_str()),
            (400, Some("connection_not_supported")),
            "{a}"
        );
        assert!(
            a["reason_text"]
                .as_str()
                .unwrap()
                .contains("only on Windows"),
            "{a}"
        );
    }
    let (_, about) = get(&app, "/v2/about").await;
    assert_eq!(about["connections"], json!(["tcp"]), "{about}");
    let (_, list) = get(&app, "/v2/system/printers").await;
    assert_eq!(list["supported"], false, "{list}");
}
