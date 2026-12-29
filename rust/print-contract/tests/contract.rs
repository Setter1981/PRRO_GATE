//! The JSON shapes of the contract, as another program sees them.

use print_contract::{
    reason, Align, Base, DriverPage, Item, JobAnswer, Method, Mode, Outcome, PrintRequest,
    PrinterList, PrinterRef, PrinterStatus, Size, SkippedItem, SystemPrinter, SystemPrinterList,
    ITEM_KINDS, SCHEMA_VERSION,
};
use serde_json::json;

#[test]
fn the_methods_are_escpos_tcp_file_windows_raw_and_windows_driver() {
    let all = [
        Method::EscposTcp,
        Method::File,
        Method::WindowsRaw,
        Method::WindowsDriver,
    ];
    let names: Vec<&str> = all.iter().map(|m| m.name()).collect();
    assert_eq!(
        names,
        ["escpos_tcp", "file", "windows_raw", "windows_driver"]
    );
    for m in all {
        assert_eq!(serde_json::to_value(m).unwrap(), json!(m.name()));
        assert_eq!(
            serde_json::from_value::<Method>(json!(m.name())).unwrap(),
            m
        );
    }
    // The unreleased single "windows" of the first version is gone: two ways, two names.
    assert!(serde_json::from_value::<Method>(json!("windows")).is_err());
}

#[test]
fn the_system_printer_list_has_its_printers_or_says_it_is_not_supported() {
    let list: SystemPrinterList = serde_json::from_value(json!({
        "schema_version": 1,
        "supported": true,
        "printers": [
            {"name": "POS-80", "driver": "Generic / Text Only", "port": "IP_192.0.2.10", "default": true}
        ]
    }))
    .unwrap();
    assert!(list.supported);
    assert_eq!(
        list.printers,
        vec![SystemPrinter {
            name: "POS-80".into(),
            driver: "Generic / Text Only".into(),
            port: "IP_192.0.2.10".into(),
            default: true,
        }]
    );
    let none = SystemPrinterList {
        schema_version: SCHEMA_VERSION,
        supported: false,
        printers: vec![],
    };
    assert_eq!(
        serde_json::to_value(&none).unwrap(),
        json!({"schema_version": 1, "supported": false, "printers": []})
    );
    let err = serde_json::from_value::<SystemPrinter>(
        json!({"name": "a", "driver": "b", "port": "c", "default": false, "shared": true}),
    )
    .unwrap_err();
    assert!(err.to_string().contains("unknown field"), "{err}");
}

#[test]
fn the_documented_request_parses() {
    let req: PrintRequest = serde_json::from_value(json!({
        "schema_version": 1,
        "printer": "front",
        "mode": "wait",
        "wait_ms": 3000,
        "job_id": "order-1042",
        "items": [
            {"kind": "text", "text": "SHOP", "align": "center", "bold": true, "size": "double"},
            {"kind": "rule", "ch": "="},
            {"kind": "pair", "left": "Bread", "right": "25.00"},
            {"kind": "qr", "data": "https://example.com/r/1042"},
            {"kind": "feed", "lines": 3},
            {"kind": "cut"},
            {"kind": "drawer"}
        ]
    }))
    .unwrap();
    assert_eq!(req.schema_version, SCHEMA_VERSION);
    assert_eq!(req.printer, PrinterRef::Name("front".into()));
    assert_eq!(req.mode, Mode::Wait);
    assert_eq!(req.wait_ms, Some(3000));
    assert_eq!(
        req.items[0],
        Item::Text {
            text: "SHOP".into(),
            align: Align::Center,
            bold: true,
            size: Size::Double
        }
    );
    assert_eq!(req.items[1], Item::Rule { ch: "=".into() });
    assert_eq!(req.items[5], Item::Cut {});
    assert_eq!(req.items[6], Item::Drawer {});
}

#[test]
fn text_defaults_are_left_normal_not_bold_and_rule_defaults_to_dash() {
    let t: Item = serde_json::from_value(json!({"kind": "text", "text": "x"})).unwrap();
    assert_eq!(
        t,
        Item::Text {
            text: "x".into(),
            align: Align::Left,
            bold: false,
            size: Size::Normal
        }
    );
    let r: Item = serde_json::from_value(json!({"kind": "rule"})).unwrap();
    assert_eq!(r, Item::Rule { ch: "-".into() });
}

#[test]
fn unknown_fields_are_refused_everywhere_cut_included() {
    for v in [
        json!({"kind": "text", "text": "x", "underline": true}),
        json!({"kind": "cut", "partial": true}),
        json!({"kind": "drawer", "pin": 2}),
    ] {
        let err = serde_json::from_value::<Item>(v.clone()).unwrap_err();
        assert!(err.to_string().contains("unknown field"), "{v}: {err}");
    }
    let err = serde_json::from_value::<PrintRequest>(json!({
        "schema_version": 1, "printer": "a", "mode": "queue", "items": [], "priority": 1
    }))
    .unwrap_err();
    assert!(err.to_string().contains("unknown field"), "{err}");
}

#[test]
fn an_inline_printer_is_an_object_and_a_name_is_a_string() {
    let req: PrintRequest = serde_json::from_value(json!({
        "schema_version": 1,
        "printer": {"method": "escpos_tcp", "address": "192.0.2.10:9100", "base": "58mm", "code_page": "cp1251"},
        "mode": "queue",
        "items": [{"kind": "cut"}]
    }))
    .unwrap();
    match req.printer {
        PrinterRef::Inline(p) => {
            assert_eq!(p.method, Method::EscposTcp);
            assert_eq!(p.base, Base::Mm58);
            assert_eq!(p.code_page.as_deref(), Some("cp1251"));
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn answers_leave_out_what_is_not_there() {
    let a = JobAnswer {
        schema_version: SCHEMA_VERSION,
        outcome: Outcome::AcceptedNotFinished,
        reason_code: None,
        reason_text: None,
        job_id: "j1".into(),
        item_index: None,
        character: None,
        skipped: vec![],
        duplicate: false,
        pages: None,
        system_printer: None,
    };
    assert_eq!(
        serde_json::to_value(&a).unwrap(),
        json!({"schema_version": 1, "outcome": "accepted_not_finished", "job_id": "j1"})
    );
    let b = JobAnswer {
        skipped: vec![SkippedItem {
            index: 4,
            kind: "cut".into(),
        }],
        duplicate: true,
        outcome: Outcome::Printed,
        ..a
    };
    assert_eq!(
        serde_json::to_value(&b).unwrap(),
        json!({"schema_version": 1, "outcome": "printed", "job_id": "j1",
               "skipped": [{"index": 4, "kind": "cut"}], "duplicate": true})
    );
}

#[test]
fn a_windows_driver_answer_says_its_pages_and_its_state_the_drivers_page() {
    let a: JobAnswer = serde_json::from_value(json!({
        "schema_version": 1, "outcome": "printed", "job_id": "j1", "pages": 3
    }))
    .unwrap();
    assert_eq!(a.pages, Some(3));
    let none: JobAnswer = serde_json::from_value(json!({
        "schema_version": 1, "outcome": "printed", "job_id": "j1"
    }))
    .unwrap();
    assert_eq!(none.pages, None);
    let st: PrinterStatus = serde_json::from_value(json!({
        "schema_version": 1, "name": "front", "method": "windows_driver", "state": "ready",
        "queued": 0,
        "capabilities": {"base": "80mm", "chars_per_line": 48, "code_page": "unicode",
                         "code_page_number": 0, "cut": "none", "qr": "native", "drawer": false},
        "page": {"printable_width_px": 576, "printable_height_px": 3200, "printable_width_mm": 72.1,
                 "dpi_x": 203, "dpi_y": 203, "cell_width_px": 12, "cell_height_px": 24,
                 "font": "Consolas", "font_height_px": 22}
    }))
    .unwrap();
    let page = st.page.clone().unwrap();
    assert_eq!(
        page,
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
    // Another method's state has no page; an unknown field of the page is refused.
    let mut v = serde_json::to_value(&st).unwrap();
    v.as_object_mut().unwrap().remove("page");
    let other: PrinterStatus = serde_json::from_value(v.clone()).unwrap();
    assert_eq!(other.page, None);
    assert!(serde_json::to_value(&other).unwrap().get("page").is_none());
    v["page"] = serde_json::to_value(&page).unwrap();
    v["page"]["scale"] = json!(100);
    let err = serde_json::from_value::<PrinterStatus>(v).unwrap_err();
    assert!(err.to_string().contains("unknown field"), "{err}");
}

/// The answers of a printer that is not `@default`, exactly as the service wrote them before
/// `system_printer` existed: read and written again they are the same bytes — no key, no `null` —
/// so a caller built from the older contract (which refuses unknown fields) goes on reading them.
#[test]
fn an_answer_without_a_system_printer_is_byte_for_byte_what_it_was() {
    let status = r#"{"schema_version":1,"name":"front","method":"windows_raw","state":"ready","queued":0,"capabilities":{"base":"80mm","chars_per_line":48,"code_page":"cp1251","code_page_number":46,"cut":"partial","qr":"native","drawer":true},"last_error":"device_connect: x","last_error_at":"2026-12-20T10:15:30.123Z","last_printed_at":"2026-12-20T10:15:31.123Z"}"#;
    let parsed: PrinterStatus = serde_json::from_str(status).unwrap();
    assert_eq!(parsed.system_printer, None);
    assert_eq!(serde_json::to_string(&parsed).unwrap(), status);
    let list = format!(r#"{{"schema_version":1,"printers":[{status}]}}"#);
    let parsed: PrinterList = serde_json::from_str(&list).unwrap();
    assert_eq!(serde_json::to_string(&parsed).unwrap(), list);
    // Only where the settings name a label printer is there more.
    let list = r#"{"schema_version":1,"printers":[],"label_printers":[{"name":"shelf","language":"tspl","connection":"usb","width_mm":58.0,"height_mm":40.0},{"name":"box","language":"zpl","connection":"tcp"}]}"#;
    let parsed: PrinterList = serde_json::from_str(list).unwrap();
    assert_eq!(serde_json::to_string(&parsed).unwrap(), list);

    for job in [
        r#"{"schema_version":1,"outcome":"printed","job_id":"order-1042"}"#,
        r#"{"schema_version":1,"outcome":"printed","job_id":"order-1042","skipped":[{"index":6,"kind":"cut"}],"duplicate":true,"pages":1}"#,
        r#"{"schema_version":1,"outcome":"failed","reason_code":"device_connect","reason_text":"x","job_id":"order-1042"}"#,
    ] {
        let parsed: JobAnswer = serde_json::from_str(job).unwrap();
        assert_eq!(parsed.system_printer, None);
        assert_eq!(serde_json::to_string(&parsed).unwrap(), job);
    }
}

#[test]
fn an_answer_of_a_default_printer_names_the_windows_printer() {
    let job = r#"{"schema_version":1,"outcome":"printed","job_id":"j1","system_printer":"POS-80 (redirected 7)"}"#;
    let parsed: JobAnswer = serde_json::from_str(job).unwrap();
    assert_eq!(
        parsed.system_printer.as_deref(),
        Some("POS-80 (redirected 7)")
    );
    assert_eq!(serde_json::to_string(&parsed).unwrap(), job);
    assert_eq!(SCHEMA_VERSION, 1);
}

#[test]
fn reason_codes_are_unique_lowercase_words() {
    let mut seen = std::collections::BTreeSet::new();
    for code in reason::ALL {
        assert!(
            code.chars().all(|c| c.is_ascii_lowercase() || c == '_'),
            "{code}"
        );
        assert!(seen.insert(*code), "twice: {code}");
    }
    assert_eq!(reason::ALL.len(), 15);
}

#[test]
fn item_kinds_list_matches_the_enum() {
    let all = [
        Item::Text {
            text: String::new(),
            align: Align::Left,
            bold: false,
            size: Size::Normal,
        },
        Item::Pair {
            left: String::new(),
            right: String::new(),
            bold: false,
        },
        Item::Rule { ch: "-".into() },
        Item::Qr {
            data: "x".into(),
            size: None,
        },
        Item::Feed { lines: 1 },
        Item::Cut {},
        Item::Drawer {},
    ];
    let kinds: Vec<&str> = all.iter().map(Item::kind).collect();
    assert_eq!(kinds, ITEM_KINDS);
    for item in &all {
        let v = serde_json::to_value(item).unwrap();
        assert_eq!(v["kind"], item.kind());
    }
}
