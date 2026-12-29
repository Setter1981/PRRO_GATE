//! The label printers of the settings file: what an entry may be, the requests that name one, and what
//! of its stock they have.

mod support;

use std::time::Duration;

use print_contract::v2::PrinterList;
use print_service::config::Platform;
use print_service::Settings;
use serde_json::{json, Value};
use support::{Service, StubPrinter};

const SOON: Duration = Duration::from_secs(5);

/// The example of docs/operations/print-service.md, kept in step with it.
const DOC_EXAMPLE: &str = r#"
[[label_printer]]
name = "shelf"
connection = { kind = "tcp", address = "192.0.2.12:9100" }
label_profile = { language = "tspl", dpi = 203, code_page = "cp1251" }
width_mm = 58
height_mm = 40
media = "gap"
gap_mm = 2
"#;

/// What is not needed is left out.
const BARE: &str = r#"
[[label_printer]]
name = "box"
connection = { kind = "serial", port = "/dev/ttyS0", baud = 9600 }
label_profile = { language = "zpl" }
"#;

/// [`BARE`] with a port as the computer this test runs on names them.
fn bare_here() -> String {
    let port = if cfg!(windows) { "COM3" } else { "/dev/ttyS0" };
    BARE.replace("/dev/ttyS0", port)
}

fn on_linux(toml: &str) -> Result<Settings, String> {
    let read = Settings::from_toml_on(toml, Platform::Other("linux"));
    read.map_err(|e| e.0)
}

#[test]
fn the_documented_example_is_accepted() {
    let s = on_linux(&format!("{DOC_EXAMPLE}{BARE}")).unwrap();
    assert!(s.ignored.is_empty(), "{:?}", s.ignored);
    let [shelf, the_box] = &s.label_printers[..] else {
        panic!("{:?}", s.label_printers)
    };
    assert_eq!((&*shelf.name, &*the_box.name), ("shelf", "box"));
    let stock = json!({"width_mm": 58.0, "height_mm": 40.0, "media": "gap", "gap_mm": 2.0});
    assert_eq!(serde_json::to_value(&shelf.stock).unwrap(), stock);
    assert_eq!(serde_json::to_value(&the_box.stock).unwrap(), json!({}));
    // With one of them something can be printed.
    assert_eq!(s.no_named_printer(), None);
}

#[test]
fn a_wrong_entry_is_refused_by_its_number_and_its_key() {
    #[rustfmt::skip]
    let wrong = [
        ("name = \"shelf\"\n", "", "name is missing"),
        ("\"shelf\"", "\"she lf\"", "name \"she lf\": use 1 to 64 letters"),
        ("\"shelf\"", "5", "name must be a string"),
        ("connection =", "connect_by =", "connection is missing (and keys not known here: connect_by)"),
        ("connection =", "conection =", "conection: did you mean connection?"),
        ("\"tcp\"", "\"ipp\"", "connection.kind: unknown variant `ipp`"),
        ("address = ", "addres = ", "connection.addres: did you mean address?"),
        ("192.0.2.12:9100", "192.0.2.12", "connection: address \"192.0.2.12\" is not host:port"),
        ("kind = \"tcp\", address = \"192.0.2.12:9100\"", "kind = \"serial\", port = \"COM3\", baud = 9600",
            "connection: port \"COM3\" is not a serial port of the computer"),
        ("kind = \"tcp\", address = \"192.0.2.12:9100\"", "kind = \"windows_driver\", printer = \"A\"",
            "a label needs a connection that takes bytes"),
        ("kind = \"tcp\", address = \"192.0.2.12:9100\"", "kind = \"windows_raw\", printer = \"A\"",
            "works only on Windows"),
        ("label_profile =", "label_profile = 1 #", "label_profile must be a table: label_profile = {"),
        ("language = \"tspl\", ", "","label_profile: missing field `language`"),
        ("\"tspl\"", "\"epl\"", "label_profile.language: unknown variant `epl`"),
        ("dpi = 203", "dpi = 200", "label_profile: dpi 200 is not one of 203, 300, 600"),
        ("dpi = 203", "dpy = 203", "label_profile.dpy: did you mean dpi?"),
        ("width_mm = 58", "width_mm = 5", "width_mm 5 is outside 10..=300"),
        ("width_mm = 58", "widht_mm = 58", "widht_mm: did you mean width_mm?"),
        ("width_mm = 58", "width_mm = nan", "width_mm NaN is outside"),
        ("width_mm = 58", "width_mm = \"58\"", "invalid type"),
        ("gap_mm = 2", "gap_mm = 30", "gap_mm 30 is outside 0..=20"),
        ("\"gap\"", "\"continuous\"", "gap_mm is not for continuous media"),
        ("gap_mm = 2", "cut_every = 2", "cut_every is for \"after_print\": \"cut\" only"),
    ];
    for (right, instead, part) in wrong {
        assert!(DOC_EXAMPLE.contains(right), "{right}");
        let toml = format!("{BARE}{}", DOC_EXAMPLE.replacen(right, instead, 1));
        let e = on_linux(&toml).unwrap_err();
        assert!(e.starts_with("label_printer #2"), "{e}");
        assert!(e.contains(part), "{e}, not {part}");
    }
    let e = on_linux("label_printer = [1]").unwrap_err();
    assert_eq!(e, "label_printer #1: it must be a table");
}

/// A file for a newer version does not stop this one.
#[test]
fn a_key_of_a_newer_version_is_passed_over() {
    let toml = DOC_EXAMPLE.replace("name = ", "colour = \"red\"\nname = ");
    let toml = toml.replace("kind = ", "relay = 1, kind = ");
    let toml = toml.replace("dpi = ", "ribbon = 1, dpi = ");
    let s = on_linux(&toml).unwrap();
    assert_eq!(
        s.label_printers,
        on_linux(DOC_EXAMPLE).unwrap().label_printers
    );
    let entry = "label_printer #1 (\"shelf\")";
    let want = ["colour", "connection.relay", "label_profile.ribbon"];
    assert_eq!(s.ignored, want.map(|key| format!("{entry}: {key}")));
}

#[test]
fn a_name_is_one_printers() {
    let receipts = support::tcp("Shelf", "192.0.2.10:9100", "");
    let e = on_linux(&format!("{receipts}{DOC_EXAMPLE}")).unwrap_err();
    let taken = "label_printer #1 (\"shelf\"): the name is taken by printer #1 (\"Shelf\")";
    assert_eq!(e, taken);
    let e = on_linux(&format!("{BARE}{DOC_EXAMPLE}{DOC_EXAMPLE}")).unwrap_err();
    let taken = "label_printer #3 (\"shelf\"): the name is taken by label_printer #2 (\"shelf\")";
    assert_eq!(e, taken);
}

#[test]
fn the_default_printer_is_not_for_a_service() {
    let tcp = "kind = \"tcp\", address = \"192.0.2.12:9100\"";
    let named = |name: &str| {
        let raw = format!("kind = \"windows_raw\", printer = \"{name}\"");
        let toml = DOC_EXAMPLE.replace(tcp, &raw);
        Settings::from_toml_on(&toml, Platform::Windows).unwrap()
    };
    let e = named("@default").for_a_service().unwrap_err().0;
    let part = "label_printer #1 (\"shelf\"): printer = \"@default\" is the default printer";
    assert!(e.starts_with(part), "{e}");
    assert!(named("Labels").for_a_service().is_ok());
}

// ── the requests ─────────────────────────────────────────────────────────────

/// A service with one label printer, `shelf`, and these keys in its entry.
async fn service(printer: &StubPrinter, language: &str, stock: &str, top: &str) -> Service {
    let address = printer.address();
    let entry = format!(
        "{top}\n[[label_printer]]\nname = \"shelf\"\n\
         connection = {{ kind = \"tcp\", address = \"{address}\" }}\n\
         label_profile = {{ language = \"{language}\", density = 5 }}\n{stock}\n"
    );
    Service::start(&entry).await
}

async fn post(svc: &Service, path: &str, body: &Value) -> (u16, Value) {
    svc.post_raw(path, &body.to_string()).await
}

fn request(label: &Value) -> Value {
    let mut label = label.clone();
    label["items"] = json!([{"kind": "text", "x_mm": 1, "y_mm": 1, "text": "a"}]);
    json!({"schema_version": 2, "mode": "wait", "printer": "shelf", "label": label})
}

/// What a label that says only this is printed as, and the same for one that says `whole` to the
/// printer described in the request.
async fn both(svc: &Service, printer: &StubPrinter, said: &Value, whole: &Value) -> [String; 2] {
    let profile = json!({"language": "tspl", "density": 5});
    let connection = json!({"kind": "tcp", "address": printer.address()});
    let mut described = request(whole);
    described["printer"] = json!({"connection": connection, "label_profile": profile});
    let mut all = [String::new(), String::new()];
    for (body, commands) in [request(said), described].iter().zip(&mut all) {
        let (code, shown) = post(svc, "/v2/label/preview", body).await;
        assert_eq!(code, 200, "{shown}");
        *commands = shown["commands"].as_str().unwrap().to_string();
    }
    all
}

/// Of the stock a request says what is other than the settings', key by key.
#[tokio::test]
async fn the_requests_own_keys_go_before_the_settings() {
    let printer = StubPrinter::recording().await;
    let stock = "width_mm = 58\nheight_mm = 40\ngap_mm = 3\noffset_x_mm = 1\noffset_y_mm = 2\n\
                 direction = 1\nafter_print = \"cut\"\ncut = \"partial\"\ncut_every = 5\n\
                 print_mode = \"thermal_transfer\"";
    let svc = service(&printer, "tspl", stock, "").await;
    let all = json!({"width_mm": 58, "height_mm": 40, "gap_mm": 3, "offset_x_mm": 1,
        "offset_y_mm": 2, "direction": 1, "after_print": "cut", "cut": "partial", "cut_every": 5,
        "print_mode": "thermal_transfer"});
    // Nothing said, and nothing said in so many words.
    for none in [json!({}), json!({"width_mm": null, "cut": null})] {
        let [named, described] = both(&svc, &printer, &none, &all).await;
        assert_eq!(named, described);
    }
    #[rustfmt::skip]
    let other = [
        ("width_mm", json!(30)), ("height_mm", json!(20.5)), ("gap_mm", json!(0)),
        ("offset_x_mm", json!(-1)), ("offset_y_mm", json!(0)), ("direction", json!(0)),
        ("cut", json!("full")), ("cut_every", json!(1)), ("print_mode", json!("direct_thermal")),
        ("copies", json!(7)), ("media", json!("gap")),
    ];
    for (key, value) in other {
        let mut whole = all.clone();
        whole[key] = value.clone();
        let [named, described] = both(&svc, &printer, &json!({key: value}), &whole).await;
        assert_eq!(named, described, "{key}");
        let [_, usual] = both(&svc, &printer, &json!({}), &all).await;
        assert_eq!(named == usual, key == "media", "{key}");
    }
    // What belongs to a default goes with it.
    for (key, value, with_it) in [
        ("after_print", "tear", &["cut", "cut_every"][..]),
        ("media", "continuous", &["gap_mm"]),
        ("media", "black_mark", &["gap_mm"]),
    ] {
        let mut whole = all.clone();
        whole[key] = json!(value);
        whole
            .as_object_mut()
            .unwrap()
            .retain(|key, _| !with_it.contains(&&**key));
        let [named, described] = both(&svc, &printer, &json!({key: value}), &whole).await;
        assert_eq!(named, described, "{key}");
    }
}

#[tokio::test]
async fn a_label_on_a_named_printer_is_a_job_as_any() {
    let printer = StubPrinter::recording().await;
    let size = "width_mm = 58\nheight_mm = 40";
    // Those that the settings name are printed to when no other is.
    let svc = service(&printer, "zpl", size, "allow_described_printer = false").await;
    let mut body = request(&json!({}));
    body["job_id"] = json!("a");
    let (_, shown) = post(&svc, "/v2/label/preview", &body).await;
    let (code, a) = post(&svc, "/v2/label", &body).await;
    assert_eq!((code, &a["outcome"]), (200, &json!("printed")), "{a}");
    let (_, a) = post(&svc, "/v2/label", &body).await;
    assert_eq!(a["duplicate"], true, "{a}");
    let jobs = printer.wait_jobs(1, SOON).await;
    assert_eq!(jobs, [shown["commands"].as_str().unwrap().as_bytes()]);

    body["printer"] = json!({"connection": {"kind": "tcp", "address": printer.address()},
        "label_profile": {"language": "zpl"}});
    let (code, a) = post(&svc, "/v2/label", &body).await;
    let said = (code, a["reason_code"].as_str());
    assert_eq!(said, (403, Some("described_printer_off")), "{a}");

    // A font goes to it too.
    let font = json!({"schema_version": 2, "mode": "wait", "printer": "shelf",
        "font": {"action": "delete", "name": "SANS.TTF"}});
    let (code, a) = post(&svc, "/v2/label/font", &font).await;
    assert_eq!((code, &a["outcome"]), (200, &json!("printed")), "{a}");
    let jobs = printer.wait_jobs(2, SOON).await;
    assert_eq!(jobs[1], b"^XA^IDE:SANS.TTF^FS^XZ");
}

#[tokio::test]
async fn an_unknown_name_and_a_label_of_no_size_are_refused() {
    let printer = StubPrinter::recording().await;
    let receipts = support::tcp("front", &printer.address(), "");
    let svc = service(&printer, "tspl", "width_mm = 58", &receipts).await;
    let label = json!({"width_mm": 58, "height_mm": 40});
    let font = json!({"schema_version": 2, "mode": "wait",
        "font": {"action": "delete", "name": "SANS.TTF"}});
    // Names are taken as they are written, and a receipt printer is no label printer.
    for name in ["bar", "Shelf", "", "front"] {
        for (path, body) in [("/v2/label", &request(&label)), ("/v2/label/font", &font)] {
            for path in [path.to_string(), format!("{path}/preview")] {
                let mut body = body.clone();
                body["printer"] = json!(name);
                let (code, a) = post(&svc, &path, &body).await;
                let said = (code, a["reason_code"].as_str());
                assert_eq!(said, (404, Some("unknown_printer")), "{path}: {a}");
                let text = format!("no label printer named {name:?}");
                assert_eq!(a["reason_text"], json!(text));
            }
        }
    }
    for label in [json!({}), json!({"gap_mm": 1})] {
        let (code, a) = post(&svc, "/v2/label", &request(&label)).await;
        let said = (code, a["reason_code"].as_str());
        assert_eq!(said, (400, Some("bad_request")), "{a}");
        let text = a["reason_text"].as_str().unwrap();
        let part = "label.height_mm is missing: neither the request";
        assert!(text.starts_with(part), "{text}");
    }
    // What of the settings and the request together cannot be is refused as in one label.
    let label = json!({"width_mm": 5, "height_mm": 40});
    let (_, a) = post(&svc, "/v2/label", &request(&label)).await;
    let text = a["reason_text"].as_str().unwrap();
    assert!(text.contains("label.width_mm 5 is outside"), "{text}");
    assert_eq!(printer.connections(), 0);
}

/// The folder is the owner's own, whatever a caller may describe.
#[tokio::test]
async fn a_named_printer_may_be_a_folder() {
    let dir = tempfile::tempdir().unwrap();
    let toml = DOC_EXAMPLE.replace(
        "kind = \"tcp\", address = \"192.0.2.12:9100\"",
        &format!("kind = \"file\", dir = {:?}", dir.path().to_str().unwrap()),
    );
    let svc = Service::start(&toml).await;
    let mut body = request(&json!({}));
    let (code, a) = post(&svc, "/v2/label", &body).await;
    assert_eq!((code, &a["outcome"]), (200, &json!("printed")), "{a}");
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    body["printer"] = json!({"connection": {"kind": "file", "dir": dir.path()},
        "label_profile": {"language": "tspl"}});
    body["label"]["width_mm"] = json!(58);
    body["label"]["height_mm"] = json!(40);
    let (_, a) = post(&svc, "/v2/label", &body).await;
    assert_eq!(a["reason_code"], "connection_not_supported", "{a}");
}

#[tokio::test]
async fn the_list_of_the_printers_has_them() {
    let receipts = support::tcp("front", "192.0.2.10:9100", "");
    let svc = Service::start(&format!("{receipts}{DOC_EXAMPLE}{}", bare_here())).await;
    let (code, list) = svc.get("/v2/printers").await;
    assert_eq!((code, &list["schema_version"]), (200, &json!(2)));
    let want = json!([
        {"name": "shelf", "language": "tspl", "connection": "tcp", "width_mm": 58.0,
         "height_mm": 40.0},
        {"name": "box", "language": "zpl", "connection": "serial"},
    ]);
    assert_eq!(list["label_printers"], want);
    // The printers of receipts are as version 1 has them.
    let (_, mut first) = svc.get("/v1/printers").await;
    assert_eq!(first["printers"].as_array().unwrap().len(), 1);
    first["printers"][0]["schema_version"] = json!(2);
    assert_eq!(list["printers"], first["printers"]);
    let _: PrinterList = serde_json::from_value(list).unwrap();
    // A label printer is none of them.
    assert_eq!(svc.get("/v1/printers/shelf/status").await.0, 404);
}

/// The lists are there also where they have nothing.
#[tokio::test]
async fn a_service_without_them_says_so() {
    let receipts = support::tcp("front", "192.0.2.10:9100", "");
    let (_, list) = Service::start(&receipts).await.get("/v2/printers").await;
    assert_eq!(list["label_printers"], json!([]), "{list}");
    let own = json!(["sans", "sans-bold", "mono", "mono-bold"]);
    assert_eq!(list["fonts"], own, "{list}");
    let (_, list) = Service::start(&bare_here()).await.get("/v2/printers").await;
    assert_eq!(list["printers"], json!([]), "{list}");
}

/// A caller built from an older contract refuses a list with a key it does not know.
#[tokio::test]
async fn the_list_of_version_1_knows_nothing_of_them() {
    let receipts = support::tcp("front", "192.0.2.10:9100", "");
    let without = Service::start(&receipts).await;
    let with = Service::start(&format!("{receipts}{DOC_EXAMPLE}{}", bare_here())).await;
    let list = with.text("/v1/printers").await;
    assert_eq!(list, without.text("/v1/printers").await);
    let begins = r#"{"schema_version":1,"printers":[{"#;
    assert!(list.starts_with(begins), "{list}");
}
