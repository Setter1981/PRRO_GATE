//! The JSON shapes of version 2, as another program sees them: requests strict, answers open.

use print_contract::v2::{
    reason, About, Capabilities, Connection, Cutter, ErrorAnswer, Flow, Hold, Item, JobAnswer,
    LookRequest, Outcome, PaperBase, Parity, PrintRequest, Printer, PrinterStatus, Profile, Qr,
    QrDrawing, RawRequest, Ready, Serial, SerialPortList, State, Status, StatusReason,
    StatusSource, SystemPrinterList, Tcp, Usb, UsbPrinterList, CONNECTION_KINDS, SCHEMA_VERSION,
};
use print_contract::{Base, Cut, Mode};
use serde_json::{json, Value};

fn connections() -> Vec<Value> {
    vec![
        json!({"kind": "tcp", "address": "192.0.2.10:9100"}),
        json!({"kind": "windows_raw", "printer": "@default"}),
        json!({"kind": "windows_driver", "printer": "P", "font": "Consolas",
               "margin_left_mm": 2.5, "margin_right_mm": 1.0}),
        json!({"kind": "serial", "port": "COM3", "baud": 9600, "data_bits": 7, "parity": "even",
               "stop_bits": 2, "flow": "rts_cts", "hold": "keep_open", "open_timeout_ms": 12000}),
        json!({"kind": "usb", "vendor_id": 1208, "product_id": 514, "serial": "A1",
               "port_path": "1-2.3", "hold": "keep_open"}),
        json!({"kind": "file", "dir": "/tmp/out"}),
    ]
}

#[test]
fn the_documented_request_parses() {
    let req: PrintRequest = serde_json::from_value(json!({
        "schema_version": 2,
        "printer": {
            "connection": {"kind": "tcp", "address": "192.0.2.10:9100"},
            "profile": {"base": "80mm", "code_page": "cp1251", "feed_after": 3, "cut_after": true}
        },
        "mode": "wait",
        "wait_ms": 3000,
        "job_id": "order-1042",
        "items": [
            {"kind": "text", "text": "SHOP", "align": "center", "bold": true, "size": "double"},
            {"kind": "pair", "left": "Bread", "right": "25.00"}
        ]
    }))
    .unwrap();
    assert_eq!(req.schema_version, SCHEMA_VERSION);
    assert_eq!(SCHEMA_VERSION, 2);
    assert_eq!(req.mode, Mode::Wait);
    assert_eq!(req.items.len(), 2);
    let want = Profile {
        code_page: Some("cp1251".into()),
        feed_after: Some(3),
        cut_after: Some(true),
        ..Profile::of(Base::Mm80)
    };
    assert_eq!(req.printer.profile, want);
    let tcp = Tcp {
        address: "192.0.2.10:9100".into(),
    };
    assert_eq!(req.printer.connection, Connection::Tcp(tcp));
}

#[test]
fn every_connection_kind_is_written_as_it_is_read() {
    let mut kinds = Vec::new();
    for v in connections() {
        let c: Connection = serde_json::from_value(v.clone()).unwrap();
        assert_eq!(serde_json::to_value(&c).unwrap(), v);
        assert_eq!(v["kind"], c.kind());
        kinds.push(c.kind());
    }
    assert_eq!(kinds, CONNECTION_KINDS);
}

#[test]
fn what_a_serial_or_usb_connection_leaves_out_is_left_out() {
    let v = json!({"kind": "serial", "port": "/dev/ttyS0", "baud": 115200});
    let c: Connection = serde_json::from_value(v.clone()).unwrap();
    let serial = Serial {
        port: "/dev/ttyS0".into(),
        baud: 115_200,
        data_bits: None,
        parity: None,
        stop_bits: None,
        flow: None,
        hold: None,
        open_timeout_ms: None,
    };
    assert_eq!(c, Connection::Serial(serial));
    assert_eq!(serde_json::to_value(&c).unwrap(), v);
    // The documented defaults.
    assert_eq!(Parity::default(), Parity::None);
    assert_eq!(Flow::default(), Flow::None);
    assert_eq!(Hold::default(), Hold::PerJob);
    let v = json!({"kind": "usb", "vendor_id": 1208, "product_id": 514});
    let c: Connection = serde_json::from_value(v).unwrap();
    let usb = Usb {
        vendor_id: 1208,
        product_id: 514,
        serial: None,
        port_path: None,
        hold: None,
    };
    assert_eq!(c, Connection::Usb(usb));
}

#[test]
fn an_unknown_field_anywhere_in_a_request_is_refused_by_its_name() {
    let refused = |e: serde_json::Error| {
        let e = e.to_string();
        assert!(e.contains("unknown field `extra`"), "{e}");
    };
    for mut v in connections() {
        v["extra"] = json!(1);
        refused(serde_json::from_value::<Connection>(v).unwrap_err());
    }
    let good = json!({
        "schema_version": 2,
        "printer": {"connection": connections()[0], "profile": {"base": "58mm"}}
    });
    serde_json::from_value::<LookRequest>(good.clone()).unwrap();
    for at in ["", "/printer", "/printer/profile", "/printer/connection"] {
        let mut v = good.clone();
        v.pointer_mut(at).unwrap()["extra"] = json!(1);
        refused(serde_json::from_value::<LookRequest>(v.clone()).unwrap_err());
        v["mode"] = json!("queue");
        v["items"] = json!([{"kind": "cut"}]);
        refused(serde_json::from_value::<PrintRequest>(v).unwrap_err());
    }
    let raw = json!({"schema_version": 2, "connection": connections()[0], "mode": "wait",
        "wait_ms": 3000, "job_id": "j", "data": "G0A="});
    let read: RawRequest = serde_json::from_value(raw.clone()).unwrap();
    assert_eq!(serde_json::to_value(&read).unwrap(), raw);
    for at in ["", "/connection"] {
        let mut v = raw.clone();
        v.pointer_mut(at).unwrap()["extra"] = json!(1);
        refused(serde_json::from_value::<RawRequest>(v).unwrap_err());
    }
}

#[test]
fn a_profile_has_every_difference_and_the_raster_qr() {
    let v = json!({
        "base": "58mm", "chars_per_line": 30, "chars_per_line_condensed": 40, "dots_per_line": 360,
        "code_page": "cp1125", "code_page_number": 7, "cut": "full", "qr": "raster", "qr_size": 4,
        "barcode": "none", "drawer": true, "beep": "esc_b", "density_command": "gs_paren_k",
        "density": -6, "max_text_scale": 2, "image": "none", "stored_logo": "gs_paren_l",
        "feed_before": 1, "feed_after": 2, "cut_after": false, "unencodable": "refuse",
        "status": "dle_eot", "check_before_print": true, "print_area_dots": 0,
        "text": "service", "text_font": "Till.ttf", "text_font_bold": "mono-bold",
        "queue_stuck_job": "cancel"
    });
    let p: Profile = serde_json::from_value(v.clone()).unwrap();
    assert_eq!((p.cut, p.qr), (Some(Cut::Full), Some(Qr::Raster)));
    assert_eq!(serde_json::to_value(&p).unwrap(), v);
    let bare = serde_json::to_value(Profile::of(Base::Mm58)).unwrap();
    assert_eq!(bare, json!({"base": "58mm"}));
    let e = serde_json::from_value::<Printer>(json!({"profile": bare})).unwrap_err();
    assert!(e.to_string().contains("missing field `connection`"), "{e}");
}

/// Read and written again they are the same: what is left out keeps being left out.
#[test]
fn the_items_beyond_a_receipt_keep_their_words() {
    let items = json!([
        {"kind": "text", "text": "17", "align": "center", "bold": false, "width": 8, "height": 6,
         "underline": true, "inverse": true},
        {"kind": "text", "text": "x", "align": "left", "bold": true, "size": "double"},
        {"kind": "table", "columns": [{"share": 2, "align": "left"}, {"share": 1, "align": "right"}],
         "rows": [[{"text": "a"}, {"text": "1.00", "bold": true, "nowrap": true}]],
         "condensed": true},
        {"kind": "image", "data": "iVBORw0=", "align": "right", "width_dots": 200},
        {"kind": "logo", "number": 2},
        {"kind": "logo"},
    ]);
    let read: Vec<Item> = serde_json::from_value(items.clone()).unwrap();
    assert_eq!(serde_json::to_value(&read).unwrap(), items);
    for wrong in [
        json!({"kind": "image"}),
        json!({"kind": "table", "columns": [{"width": 5}]}),
        json!({"kind": "table", "columns": [{"width": 5, "extra": 1}], "rows": []}),
        json!({"kind": "table", "columns": [], "rows": [[{"text": "a", "extra": 1}]]}),
    ] {
        serde_json::from_value::<Item>(wrong).unwrap_err();
    }
}

/// A label's request is read and written again the same, with everything there is in one; what is left
/// out keeps being left out.
#[test]
fn a_font_of_a_label_printer_keeps_its_words() {
    use print_contract::v2::label::{FontMemory, FontRequest};
    let printer = json!({"connection": connections()[0], "label_profile": {"language": "zpl"}});
    for font in [
        json!({"action": "load", "name": "SANS.TTF", "memory": "ram", "data": "AAEAAA=="}),
        json!({"action": "delete", "name": "SANS.TTF", "memory": "flash"}),
        json!({"action": "delete", "name": "SANS.TTF"}),
    ] {
        let mut good = json!({"schema_version": 2, "printer": printer, "mode": "queue",
                              "wait_ms": 60000, "job_id": "font-1", "font": font});
        let read: FontRequest = serde_json::from_value(good.clone()).unwrap();
        assert_eq!(serde_json::to_value(&read).unwrap(), good);
        good["font"]["size"] = json!(1);
        assert!(serde_json::from_value::<FontRequest>(good).is_err());
    }
    assert_eq!(FontMemory::default(), FontMemory::Flash);
}

/// The same of a label.
#[test]
fn a_label_keeps_its_words() {
    use print_contract::v2::label::{
        LabelItem, LabelLanguage, LabelPrinter, LabelProfile, LabelRequest, Symbology,
        TestLabelRequest,
    };
    let at = json!({"x_mm": 1.5, "y_mm": 2.0});
    let item = |more: Value| {
        let mut item = at.clone();
        let more = more.as_object().unwrap().clone();
        item.as_object_mut().unwrap().extend(more);
        item
    };
    let items = json!([
        item(
            json!({"kind": "text", "text": "a", "font": "3", "scale_x": 2, "scale_y": 1, "rotate": 90})
        ),
        item(
            json!({"kind": "text", "text": "a", "height_mm": 3.5, "width_mm": 40.0, "lines": 2,
                    "align": "right"})
        ),
        item(json!({"kind": "text", "text": "a", "font": "SANS.TTF", "size_pt": 12})),
        item(
            json!({"kind": "barcode", "symbology": "code128", "data": "a", "height_mm": 8.0,
                    "text": "none", "module": 3, "rotate": 180})
        ),
        item(json!({"kind": "qr", "data": "a", "cell": 6, "ecc": "Q", "rotate": 0})),
        item(json!({"kind": "datamatrix", "data": "\u{1D}01a", "module": 5, "rotate": 90})),
        item(json!({"kind": "pdf417", "data": "a", "module": 3, "height_mm": 12.0, "rotate": 0})),
        item(json!({"kind": "image", "data": "iVBORw0=", "width_mm": 20.0, "rotate": 270})),
        item(json!({"kind": "line", "width_mm": 5.0, "height_mm": 0.5})),
        item(json!({"kind": "box", "width_mm": 5.0, "height_mm": 9.5, "thickness_mm": 0.4})),
        item(json!({"kind": "box", "width_mm": 5.0, "height_mm": 9.5})),
    ]);
    let good = json!({
        "schema_version": 2,
        "printer": {"connection": connections()[0],
            "label_profile": {"language": "tspl", "dpi": 300, "code_page": "utf8", "density": 8,
                              "speed": 4, "unencodable": "refuse", "check_before_print": true,
                              "queue_stuck_job": "leave"}},
        "mode": "wait", "wait_ms": 3000, "job_id": "label-7",
        "label": {"width_mm": 58.0, "height_mm": 40.0, "media": "black_mark", "gap_mm": 2.5,
                  "feed_mm": 1.0, "copies": 3, "offset_x_mm": -1.5, "offset_y_mm": 2.0,
                  "direction": 1, "after_print": "cut", "cut": "partial", "cut_every": 3,
                  "print_mode": "thermal_transfer", "items": items}
    });
    let of = |name: &str| serde_json::from_value::<Symbology>(json!(name)).unwrap();
    let names = [("gs1_128", Symbology::Gs1128), ("itf14", Symbology::Itf14)];
    assert!(names.iter().all(|(name, code)| of(name) == *code));
    let read: LabelRequest = serde_json::from_value(good.clone()).unwrap();
    assert_eq!(serde_json::to_value(&read).unwrap(), good);
    let kinds: Vec<&str> = read.label.items.iter().map(LabelItem::kind).collect();
    let mut known = kinds.clone();
    known.dedup();
    assert_eq!(known, print_contract::v2::label::ITEM_KINDS);
    let bare = serde_json::to_value(LabelProfile::of(LabelLanguage::Zpl)).unwrap();
    assert_eq!(bare, json!({"language": "zpl"}));

    // A batch: every item but the last three has its content by a name, and a record brings it.
    let mut batch = good.clone();
    batch["label"].as_object_mut().unwrap().remove("copies");
    for item in batch["label"]["items"].as_array_mut().unwrap() {
        let item = item.as_object_mut().unwrap();
        let own = if item["kind"] == "text" {
            "text"
        } else {
            "data"
        };
        if item.remove(own).is_some() {
            item.insert("field".into(), json!("name"));
        }
    }
    let values = json!({"name": "a", "unused": ""});
    batch["label"]["records"] = json!([{"copies": 3, "values": values}, {"values": {}}]);
    let read: LabelRequest = serde_json::from_value(batch.clone()).unwrap();
    assert_eq!(serde_json::to_value(&read).unwrap(), batch);
    for (field, value, part) in [
        ("extra", json!(1), "unknown field `extra`"),
        ("values", json!({"name": 5}), "invalid type"),
    ] {
        let mut v = batch.clone();
        v["label"]["records"][1][field] = value;
        let e = serde_json::from_value::<LabelRequest>(v).unwrap_err();
        assert!(e.to_string().contains(part), "{e}");
    }

    for at in ["", "/printer", "/printer/label_profile", "/label"] {
        let mut v = good.clone();
        v.pointer_mut(at).unwrap()["extra"] = json!(1);
        assert!(serde_json::from_value::<LabelRequest>(v.clone()).is_err());
        // Of a printer, that may be a name too, the words are its own.
        let e = match at.starts_with("/printer") {
            true => serde_json::from_value::<LabelPrinter>(v["printer"].take()).unwrap_err(),
            false => serde_json::from_value::<LabelRequest>(v).unwrap_err(),
        };
        assert!(e.to_string().contains("unknown field `extra`"), "{e}");
    }

    // A test label: the stock, with no items, or none of it.
    let printer = &good["printer"];
    for test in [
        json!({"schema_version": 2, "printer": printer, "mode": "wait", "job_id": "a",
               "label": {"width_mm": 58.0, "height_mm": 40.0, "after_print": "tear"},
               "fonts": ["SANS.TTF"]}),
        json!({"schema_version": 2, "printer": "shelf", "mode": "queue"}),
    ] {
        let read: TestLabelRequest = serde_json::from_value(test.clone()).unwrap();
        assert_eq!(serde_json::to_value(&read).unwrap(), test);
    }

    // A printer by its name, with its size in the settings.
    let mut named = good.clone();
    named["printer"] = json!("shelf");
    let label = named["label"].as_object_mut().unwrap();
    label.retain(|key, _| !["width_mm", "height_mm"].contains(&key.as_str()));
    let read: LabelRequest = serde_json::from_value(named.clone()).unwrap();
    assert_eq!(serde_json::to_value(&read).unwrap(), named);
    for n in 0..kinds.len() {
        let mut v = good["label"]["items"][n].clone();
        v["extra"] = json!(1);
        let e = serde_json::from_value::<LabelItem>(v).unwrap_err();
        assert!(e.to_string().contains("unknown field `extra`"), "{e}");
    }
}

/// An older caller reads a newer service: fields it does not know are passed over, an outcome or a
/// state it does not know is `Unknown`.
#[test]
fn answers_are_open_to_what_a_newer_service_adds() {
    let a: JobAnswer = serde_json::from_value(json!({
        "schema_version": 2, "outcome": "printed_in_part", "job_id": "j1", "paper_left_mm": 1200,
        "skipped": [{"index": 1, "kind": "cut", "why": "no cutter"}]
    }))
    .unwrap();
    assert_eq!(a.outcome, Outcome::Unknown);
    assert_eq!(a.skipped[0].index, 1);

    let caps = json!({"base": "80mm", "chars_per_line": 48, "code_page": "cp866",
        "code_page_number": 17, "cut": "partial", "qr": "raster", "drawer": false, "logo": true});
    let page = json!({"printable_width_px": 576, "printable_height_px": 3200,
        "printable_width_mm": 72.1, "dpi_x": 203, "dpi_y": 203, "cell_width_px": 12,
        "cell_height_px": 24, "font": "Consolas", "font_height_px": 22, "scale": 100});
    let st: PrinterStatus = serde_json::from_value(json!({
        "schema_version": 2, "name": "tcp:h:9100", "method": "tcp", "state": "out_of_paper",
        "queued": 0, "capabilities": caps, "page": page, "cover": "closed"
    }))
    .unwrap();
    assert_eq!((st.state, st.state_text), (State::Unknown, None));
    assert_eq!(st.capabilities.qr, QrDrawing::Raster);

    let about: About = serde_json::from_value(json!({
        "schema_version": 2, "service_version": "9.0.0", "platform": "linux", "schemas": [1, 2, 3],
        "described_printers": true, "connections": ["tcp", "bluetooth"], "features": ["pictures"], "listen": "127.0.0.1:9120",
        "since": "2027-01-01T00:00:00Z"
    }))
    .unwrap();
    assert_eq!((about.schemas.len(), about.session), (3, None));
    // The other way round: a service from before these fields.
    assert_eq!((about.build, about.ignored_settings.len()), (None, 0));
    assert_eq!(about.target, None);
    assert_eq!(about.browser_origins, 0);

    let list: SystemPrinterList = serde_json::from_value(json!({
        "schema_version": 2, "supported": true, "more": false, "printers": [
            {"name": "a", "driver": "b", "port": "c", "default": false, "shared": true}]
    }))
    .unwrap();
    assert_eq!(list.printers[0].name, "a");
    let ports: SerialPortList = serde_json::from_value(json!({
        "schema_version": 2, "supported": true, "more": false, "ports": [
            {"port": "COM3", "in_use": true}, {"port": "/dev/ttyUSB0", "description": "FTDI"}]
    }))
    .unwrap();
    assert_eq!(ports.ports[0].description, None);
    assert_eq!(ports.ports[1].description.as_deref(), Some("FTDI"));
    let usb: UsbPrinterList = serde_json::from_value(json!({
        "schema_version": 2, "supported": true, "more": false, "printers": [
            {"vendor_id": 1208, "product_id": 514, "can_open": true, "speed": "full"}]
    }))
    .unwrap();
    assert_eq!(
        (&usb.printers[0].serial, &usb.printers[0].why_not),
        (&None, &None)
    );
    let e: ErrorAnswer = serde_json::from_value(json!({
        "schema_version": 2, "reason_code": "new_code", "reason_text": "x", "retry_after_ms": 5
    }))
    .unwrap();
    assert_eq!(e.reason_code, "new_code");
}

#[test]
fn the_known_outcomes_and_states_keep_their_words() {
    for (outcome, word) in [
        (Outcome::Printed, "printed"),
        (Outcome::Queued, "queued"),
        (Outcome::AcceptedNotFinished, "accepted_not_finished"),
        (Outcome::Refused, "refused"),
        (Outcome::Failed, "failed"),
        (Outcome::NotReady, "not_ready"),
    ] {
        assert_eq!(serde_json::to_value(outcome).unwrap(), json!(word));
        let read: Outcome = serde_json::from_value(json!(word)).unwrap();
        assert_eq!(read, outcome);
    }
    for (state, word) in [
        (State::Ready, "ready"),
        (State::NotReady, "not_ready"),
        (State::Unreachable, "unreachable"),
        (State::Unknown, "unknown"),
    ] {
        assert_eq!(serde_json::to_value(state).unwrap(), json!(word));
        let read: State = serde_json::from_value(json!(word)).unwrap();
        assert_eq!(read, state);
    }
}

#[test]
fn whether_a_printer_is_ready_is_said_in_these_words_and_open_to_new_ones() {
    let read = |v: &Value| serde_json::from_value::<Status>(v.clone()).unwrap();
    let words = ["paper_out", "paper_low", "cover_open", "offline"];
    let more = ["error", "cutter_error", "no_answer", "not_connected"];
    #[rustfmt::skip]
    let of_a_queue = [
        "queue_paused", "queue_offline", "queue_paper_out", "queue_paper_jam", "queue_door_open",
        "queue_user_intervention", "queue_error",
    ];
    let words = [&words[..], &more, &of_a_queue].concat();
    let v = json!({"ready": "no", "reasons": words, "source": "printer_answer"});
    let status = read(&v);
    let want = [
        StatusReason::PaperOut,
        StatusReason::PaperLow,
        StatusReason::CoverOpen,
        StatusReason::Offline,
        StatusReason::Error,
        StatusReason::CutterError,
        StatusReason::NoAnswer,
        StatusReason::NotConnected,
        StatusReason::QueuePaused,
        StatusReason::QueueOffline,
        StatusReason::QueuePaperOut,
        StatusReason::QueuePaperJam,
        StatusReason::QueueDoorOpen,
        StatusReason::QueueUserIntervention,
        StatusReason::QueueError,
    ];
    assert_eq!((status.ready, &status.reasons[..]), (Ready::No, &want[..]));
    assert_eq!(serde_json::to_value(&status).unwrap(), v);
    for (ready, source) in [
        ("yes", "usb_port_status"),
        ("unknown", "none"),
        ("unknown", "windows_queue"),
        ("no", "port_signal"),
    ] {
        let v = json!({"ready": ready, "reasons": [], "source": source});
        assert_eq!(serde_json::to_value(read(&v)).unwrap(), v);
    }
    let v = json!({"ready": "soon", "reasons": ["hot"], "source": "smoke", "since": 5});
    let want = Status {
        ready: Ready::Unknown,
        reasons: vec![StatusReason::Unknown],
        source: StatusSource::Unknown,
    };
    assert_eq!(read(&v), want);
}

/// What was seen of a job in a Windows queue, and what the queue shows of its printer.
#[test]
fn what_a_windows_queue_says_keeps_its_words_and_is_open_to_new_ones() {
    use print_contract::v2::{QueueSeen, WindowsQueue};
    for (word, seen) in [
        ("delivered", QueueSeen::Delivered),
        ("waiting", QueueSeen::Waiting),
        ("stuck", QueueSeen::Stuck),
        ("cancelled", QueueSeen::Cancelled),
        ("deleted", QueueSeen::Deleted),
    ] {
        assert_eq!(serde_json::to_value(seen).unwrap(), json!(word));
        let answer = json!({"schema_version": 2, "outcome": "printed", "job_id": "a",
                            "queue": word});
        let read: JobAnswer = serde_json::from_value(answer).unwrap();
        assert_eq!(read.queue, Some(seen));
    }
    let new: QueueSeen = serde_json::from_value(json!("moved")).unwrap();
    assert_eq!(new, QueueSeen::Unknown);
    // An answer from before it, and one that has nothing to say of a queue.
    let old = json!({"schema_version": 2, "outcome": "printed", "job_id": "a"});
    let old: JobAnswer = serde_json::from_value(old).unwrap();
    assert_eq!(old.queue, None);
    assert!(serde_json::to_value(&old).unwrap().get("queue").is_none());

    let v = json!({"flags": ["paper out", "printing"], "jobs": 3});
    let read: WindowsQueue = serde_json::from_value(v.clone()).unwrap();
    assert_eq!((read.flags.len(), read.jobs), (2, Some(3)));
    assert_eq!(serde_json::to_value(&read).unwrap(), v);
}

/// A paper, a cutter or a way to draw QR codes that a newer service has does not break an older
/// caller's reading of the answer; the known values keep the words of a request.
#[test]
fn the_capabilities_of_an_answer_are_open_to_new_values() {
    let caps = |base: &str, cut: &str, qr: &str| {
        let v = json!({"base": base, "chars_per_line": 48, "code_page": "cp866",
            "code_page_number": 17, "cut": cut, "qr": qr, "drawer": false});
        let c: Capabilities = serde_json::from_value(v.clone()).unwrap();
        (v, c)
    };
    let (mut v, c) = caps("112mm", "wave", "colour");
    assert_eq!(c.print_area_dots, None);
    v["print_area_dots"] = json!(384);
    let told: Capabilities = serde_json::from_value(v).unwrap();
    assert_eq!(told.print_area_dots, Some(384));
    assert_eq!(
        (c.base, c.cut, c.qr),
        (PaperBase::Unknown, Cutter::Unknown, QrDrawing::Unknown)
    );
    for (base, cut, qr, want) in [
        (
            json!(Base::Mm58),
            json!(Cut::None),
            json!(Qr::None),
            (PaperBase::Mm58, Cutter::None, QrDrawing::None),
        ),
        (
            json!(Base::Mm80),
            json!(Cut::Partial),
            json!(Qr::Native),
            (PaperBase::Mm80, Cutter::Partial, QrDrawing::Native),
        ),
        (
            json!(Base::Mm80),
            json!(Cut::Full),
            json!(Qr::Raster),
            (PaperBase::Mm80, Cutter::Full, QrDrawing::Raster),
        ),
        (
            json!(Base::Mm80),
            json!(Cut::Full),
            json!(Qr::BitImage),
            (PaperBase::Mm80, Cutter::Full, QrDrawing::BitImage),
        ),
    ] {
        let word = |v: &Value| v.as_str().unwrap().to_string();
        let (v, c) = caps(&word(&base), &word(&cut), &word(&qr));
        assert_eq!((c.base, c.cut, c.qr), want);
        assert_eq!(serde_json::to_value(&c).unwrap(), v);
    }
}

#[test]
fn the_reason_codes_are_version_ones_that_still_apply_and_version_twos_own() {
    let mut want: Vec<&str> = print_contract::reason::ALL
        .iter()
        .copied()
        .filter(|c| *c != "inline_printer_off")
        .chain([
            "connection_not_supported",
            "connection_too_slow",
            "described_printer_off",
            "too_many_printers",
            "device_busy",
            "raw_disabled",
            "raw_needs_a_byte_connection",
            "usb_ambiguous",
            "usb_described_twice",
            "usb_interface_taken",
            "usb_open_failed",
            "queue_error",
            "queue_job_cancelled",
            "queue_offline",
            "queue_paper_out",
            "queue_user_intervention",
        ])
        .collect();
    let mut have = reason::ALL.to_vec();
    want.sort_unstable();
    have.sort_unstable();
    assert_eq!(have, want);
}
