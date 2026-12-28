//! Version 2 of the contract against network printers: the printer is described in the request.
//! The bytes, the profile, the queue of a physical printer and its life, the refusals.

mod support;

use std::time::{Duration, Instant};

use print_contract::{v2, Base, Cut, Item};
use print_service::caps::{Capabilities, Overrides};
use print_service::render::{esc, render};
use print_service::Settings;
use serde_json::{json, Value};
use support::{big_items, job, refusing_address, tcp, Service, StubPrinter};

const SOON: Duration = Duration::from_secs(10);

fn at(address: &str) -> Value {
    json!({"kind": "tcp", "address": address})
}

/// A version 2 job.
fn print(connection: Value, profile: Value, mode: &str, items: Value) -> Value {
    json!({
        "schema_version": 2,
        "printer": {"connection": connection, "profile": profile},
        "mode": mode,
        "items": items,
    })
}

/// The body of `POST /v2/look` and `POST /v2/test`.
fn look(connection: Value, profile: Value) -> Value {
    json!({
        "schema_version": 2,
        "printer": {"connection": connection, "profile": profile},
    })
}

fn mm58() -> Value {
    json!({"base": "58mm"})
}

async fn post(svc: &Service, path: &str, body: &Value) -> (u16, Value) {
    svc.post_raw(path, &body.to_string()).await
}

/// Print and wait: the job's bytes as the printer got them.
async fn printed(svc: &Service, stub: &StubPrinter, body: &Value) -> Vec<u8> {
    let before = stub.jobs().len();
    let (code, a) = post(svc, "/v2/print", body).await;
    assert_eq!((code, a["outcome"].as_str()), (200, Some("printed")), "{a}");
    let jobs = stub.wait_jobs(before + 1, SOON).await;
    assert_eq!(jobs.len(), before + 1);
    jobs.last().unwrap().clone()
}

fn text(t: &str) -> Value {
    json!([{"kind": "text", "text": t}])
}

/// One of every kind the capabilities matter for.
fn every_kind() -> Value {
    json!([
        {"kind": "text", "text": "Чай", "align": "center", "bold": true, "size": "double"},
        {"kind": "pair", "left": "Разом", "right": "12,50"},
        {"kind": "rule"},
        {"kind": "qr", "data": "https://example.test/1"},
        {"kind": "qr", "data": "https://example.test/2", "size": 4},
        {"kind": "feed", "lines": 2},
        {"kind": "cut"},
        {"kind": "drawer"},
    ])
}

fn bytes_of(items: &Value, caps: &Capabilities) -> Vec<u8> {
    let items: Vec<Item> = serde_json::from_value(items.clone()).unwrap();
    render(&items, caps).unwrap().bytes
}

// ── the bytes ────────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_described_printer_gets_the_same_bytes_as_a_named_one_with_the_same_capabilities() {
    let stub = StubPrinter::recording().await;
    // The same overrides as the settings' keys and as the profile's.
    let kinds = [
        ("base = \"58mm\"", mm58()),
        ("base = \"80mm\"", json!({"base": "80mm"})),
        (
            "base = \"80mm\"\nchars_per_line = 42\ncode_page = \"cp1251\"\ncode_page_number = 17\ncut = \"full\"\ndrawer = false",
            json!({"base": "80mm", "chars_per_line": 42, "code_page": "cp1251",
                   "code_page_number": 17, "cut": "full", "drawer": false}),
        ),
        (
            "base = \"58mm\"\ncut = \"partial\"\ndrawer = true\nqr = \"native\"",
            json!({"base": "58mm", "cut": "partial", "drawer": true, "qr": "native"}),
        ),
    ];
    let settings: String = kinds
        .iter()
        .enumerate()
        .map(|(i, (keys, _))| tcp(&format!("p{i}"), &stub.address(), keys))
        .collect();
    let svc = Service::start(&settings).await;
    for (i, (_, profile)) in kinds.into_iter().enumerate() {
        let (code, a1) = svc
            .print(job(&format!("p{i}"), "wait", every_kind()))
            .await;
        assert_eq!(code, 200, "{a1}");
        stub.wait_jobs(2 * i + 1, SOON).await;
        let body = print(at(&stub.address()), profile, "wait", every_kind());
        let (code, a2) = post(&svc, "/v2/print", &body).await;
        assert_eq!(code, 200, "{a2}");
        let jobs = stub.wait_jobs(2 * i + 2, SOON).await;
        assert_eq!(jobs[2 * i], jobs[2 * i + 1], "p{i}");
        assert_eq!(a1["skipped"], a2["skipped"], "p{i}");
        assert_eq!((&a1["schema_version"], &a2["schema_version"]), (&json!(1), &json!(2)));
    }
    // The named printers are version 1's: a described one is not among them.
    let (_, list) = svc.get("/v1/printers").await;
    assert_eq!(list["printers"].as_array().unwrap().len(), 4, "{list}");
}

#[tokio::test]
async fn the_profiles_feed_and_cut_go_around_the_jobs_own_items() {
    let stub = StubPrinter::recording().await;
    let svc = Service::start("").await;
    let items = json!([{"kind": "feed", "lines": 1}, {"kind": "text", "text": "x"}, {"kind": "cut"}]);
    let profile = json!({"base": "80mm", "cut": "full", "feed_before": 3, "feed_after": 255,
                         "cut_after": true});
    let body = print(at(&stub.address()), profile, "wait", items.clone());
    let got = printed(&svc, &stub, &body).await;

    let caps = Capabilities {
        cut: Cut::Full,
        ..Capabilities::base_defaults(Base::Mm80)
    };
    let plain = bytes_of(&items, &caps);
    // The job begins with the reset and the code page: the feed comes after them.
    let head = esc::INIT.len() + esc::code_page(0).len();
    let want = [
        &plain[..head],
        &esc::feed(3),
        &plain[head..],
        &esc::feed(255),
        &esc::cut(Cut::Full).unwrap(),
    ]
    .concat();
    assert_eq!(got, want);

    // Without them, and with zeros, nothing is added.
    for profile in [
        json!({"base": "80mm", "cut": "full"}),
        json!({"base": "80mm", "cut": "full", "feed_before": 0, "feed_after": 0,
               "cut_after": false}),
    ] {
        let body = print(at(&stub.address()), profile, "wait", items.clone());
        assert_eq!(printed(&svc, &stub, &body).await, plain);
    }
}

#[tokio::test]
async fn a_cut_after_the_job_on_a_printer_without_a_cutter_is_skipped_and_said() {
    let stub = StubPrinter::recording().await;
    let svc = Service::start("").await;
    let items = json!([{"kind": "cut"}, {"kind": "text", "text": "x"}]);
    let profile = json!({"base": "80mm", "cut": "none", "feed_after": 2, "cut_after": true});
    let body = print(at(&stub.address()), profile, "wait", items.clone());
    let (code, a) = post(&svc, "/v2/print", &body).await;
    assert_eq!(code, 200, "{a}");
    assert_eq!(
        a["skipped"],
        json!([{"index": 0, "kind": "cut"}, {"index": 2, "kind": "cut"}])
    );
    let caps = Capabilities {
        cut: Cut::None,
        ..Capabilities::base_defaults(Base::Mm80)
    };
    let want = [&bytes_of(&items, &caps)[..], &esc::feed(2)].concat();
    assert_eq!(stub.wait_jobs(1, SOON).await, [want]);
}

#[tokio::test]
async fn the_profiles_qr_size_is_for_the_qr_that_gives_none() {
    let stub = StubPrinter::recording().await;
    let svc = Service::start("").await;
    let items = json!([
        {"kind": "qr", "data": "first"},
        {"kind": "qr", "data": "second", "size": 3},
    ]);
    for size in [1, 9, 16] {
        let profile = json!({"base": "80mm", "qr_size": size});
        let got = printed(
            &svc,
            &stub,
            &print(at(&stub.address()), profile, "wait", items.clone()),
        )
        .await;
        for want in [esc::qr(b"first", size), esc::qr(b"second", 3)] {
            assert!(got.windows(want.len()).any(|w| w == want), "size {size}");
        }
    }
}

// ── one queue per physical printer ───────────────────────────────────────────

#[tokio::test]
async fn two_profiles_on_one_address_share_a_queue_and_each_job_has_its_own_layout() {
    let stub = StubPrinter::paused().await;
    let svc = Service::start("").await;
    let first = print(at(&stub.address()), mm58(), "queue", big_items(400_000));
    let (_, a) = post(&svc, "/v2/print", &first).await;
    assert_eq!(a["outcome"], "queued", "{a}");

    let profile = json!({"base": "80mm", "chars_per_line": 64, "code_page": "cp1251"});
    let items = json!([{"kind": "pair","left": "Чай", "right": "1,00"}]);
    let mut second = print(at(&stub.address()), profile, "wait", items.clone());
    second["wait_ms"] = json!(300);
    let (code, a) = post(&svc, "/v2/print", &second).await;
    assert_eq!(
        (code, a["outcome"].as_str()),
        (202, Some("accepted_not_finished")),
        "{a}"
    );
    // The first is still in hand: nobody else has connected.
    assert_eq!(stub.connections(), 1);
    let (_, st) = post(&svc, "/v2/look", &look(at(&stub.address()), mm58())).await;
    assert_eq!(st["queued"], 2, "{st}");

    stub.release();
    // The look connected too, and sent nothing.
    let mut sent = stub.wait_jobs(3, SOON).await;
    sent.retain(|j| !j.is_empty());
    assert_eq!(sent.len(), 2);
    // The stub notes a job when it has read it to its end, a big one maybe after the next.
    sent.sort_by_key(|j| std::cmp::Reverse(j.len()));
    assert_eq!(
        sent[0],
        bytes_of(&big_items(400_000), &Capabilities::base_defaults(Base::Mm58))
    );
    let caps = Capabilities::build(
        Base::Mm80,
        &Overrides {
            chars_per_line: Some(64),
            code_page: Some("cp1251".into()),
            ..Overrides::default()
        },
    )
    .unwrap();
    assert_eq!(sent[1], bytes_of(&items, &caps));
}

#[tokio::test]
async fn one_address_in_any_letters_is_one_printer() {
    // Room for one printer only: a second key would be refused. Whether the job prints does not
    // matter here (`localhost` may be the IPv6 one first).
    let svc = Service::start("max_described_printers = 1").await;
    let port = StubPrinter::recording().await.addr.port();
    let mut keys = Vec::new();
    for host in ["LOCALHOST", "localhost", "LocalHost"] {
        let to = at(&format!("{host}:{port}"));
        let mut body = print(to.clone(), mm58(), "queue", text("x"));
        body["job_id"] = json!("same");
        let (_, a) = post(&svc, "/v2/print", &body).await;
        assert_ne!(a["outcome"], "refused", "{a}");
        keys.push((a["duplicate"] == true, {
            let (_, st) = post(&svc, "/v2/look", &look(to, mm58())).await;
            st["name"].clone()
        }));
    }
    let key = json!(format!("tcp:localhost:{port}"));
    assert_eq!(
        keys,
        [(false, key.clone()), (true, key.clone()), (true, key)]
    );
}

/// A service whose described printers are dropped soon: `max` of them at once.
async fn forgetful(max: usize, idle: Duration) -> Service {
    let mut settings = Settings::default();
    settings.max_described_printers = max;
    settings.idle_printer = idle;
    Service::start_with(settings).await
}

/// Look at a described printer until the service has room for it.
async fn until_there_is_room(svc: &Service, address: &str) {
    let until = Instant::now() + SOON;
    loop {
        let (code, a) = post(svc, "/v2/look", &look(at(address), mm58())).await;
        if code == 200 {
            break;
        }
        assert_eq!(
            (code, a["reason_code"].as_str()),
            (503, Some("too_many_printers")),
            "{a}"
        );
        assert!(Instant::now() < until, "no printer was dropped: {a}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn an_idle_printer_is_dropped_with_its_job_ids_and_made_again() {
    let stub = StubPrinter::recording().await;
    let svc = forgetful(1, Duration::from_millis(600)).await;
    let mut body = print(at(&stub.address()), mm58(), "wait", text("x"));
    body["job_id"] = json!("order-1");
    let (_, a) = post(&svc, "/v2/print", &body).await;
    assert_eq!((a["outcome"].as_str(), a["duplicate"] == true), (Some("printed"), false), "{a}");
    let (_, a) = post(&svc, "/v2/print", &body).await;
    assert_eq!((a["outcome"].as_str(), a["duplicate"] == true), (Some("printed"), true), "{a}");
    assert_eq!(stub.wait_jobs(1, SOON).await.len(), 1);

    // Another printer finds room only when the first one is gone — and the other way round.
    until_there_is_room(&svc, &refusing_address()).await;
    until_there_is_room(&svc, &stub.address()).await;
    let (_, a) = post(&svc, "/v2/print", &body).await;
    assert_eq!((a["outcome"].as_str(), a["duplicate"] == true), (Some("printed"), false), "{a}");
    let sent = |jobs: Vec<Vec<u8>>| jobs.iter().filter(|j| !j.is_empty()).count();
    // Two jobs and one look.
    assert_eq!(sent(stub.wait_jobs(3, SOON).await), 2);
}

#[tokio::test]
async fn a_printer_with_a_job_in_hand_is_not_idle() {
    let stub = StubPrinter::paused().await;
    let svc = forgetful(1, Duration::from_millis(100)).await;
    let body = print(at(&stub.address()), mm58(), "queue", big_items(400_000));
    let (_, a) = post(&svc, "/v2/print", &body).await;
    assert_eq!(a["outcome"], "queued", "{a}");
    let other = refusing_address();
    let until = Instant::now() + Duration::from_millis(700);
    while Instant::now() < until {
        let (code, a) = post(&svc, "/v2/look", &look(at(&other), mm58())).await;
        assert_eq!(code, 503, "{a}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    stub.release();
    until_there_is_room(&svc, &other).await;
    assert_eq!(stub.wait_jobs(1, SOON).await.len(), 1);
}

#[tokio::test]
async fn one_printer_too_many_is_refused_until_another_goes_idle() {
    let stubs = [
        StubPrinter::recording().await,
        StubPrinter::recording().await,
        StubPrinter::recording().await,
    ];
    let svc = forgetful(2, Duration::from_millis(1500)).await;
    let mut answers = Vec::new();
    for stub in &stubs {
        let body = print(at(&stub.address()), mm58(), "wait", text("x"));
        let (code, a) = post(&svc, "/v2/print", &body).await;
        answers.push((code, a["reason_code"].clone()));
    }
    assert_eq!(
        answers,
        [
            (200, Value::Null),
            (200, Value::Null),
            (503, json!("too_many_printers"))
        ]
    );
    assert_eq!(stubs[2].connections(), 0);
    until_there_is_room(&svc, &stubs[2].address()).await;
    let body = print(at(&stubs[2].address()), mm58(), "wait", text("x"));
    printed(&svc, &stubs[2], &body).await;
}

// ── a look and a test sheet ──────────────────────────────────────────────────

#[tokio::test]
async fn a_look_at_a_described_printer_says_what_it_is_and_how_it_is() {
    let stub = StubPrinter::recording().await;
    let svc = Service::start("").await;
    let profile = json!({"base": "80mm", "chars_per_line": 42, "code_page": "cp1251"});
    let (code, st) = post(&svc, "/v2/look", &look(at(&stub.address()), profile)).await;
    assert_eq!(code, 200, "{st}");
    let st: v2::PrinterStatus = serde_json::from_value(st).unwrap();
    assert_eq!(st.schema_version, 2);
    assert_eq!(st.name, format!("tcp:{}", stub.address()));
    assert_eq!((st.method.as_str(), st.state), ("tcp", v2::State::Ready));
    assert_eq!(
        (st.capabilities.chars_per_line, st.capabilities.code_page.as_str()),
        (42, "cp1251")
    );
    assert_eq!((st.queued, st.last_printed_at), (0, None));

    let address = refusing_address();
    let (code, st) = post(&svc, "/v2/look", &look(at(&address), mm58())).await;
    assert_eq!(code, 200, "{st}");
    assert_eq!(st["state"], "unreachable", "{st}");
    assert!(st["last_error"].is_string(), "{st}");
}

#[tokio::test]
async fn the_test_sheet_goes_to_the_described_printer_in_its_profile() {
    let stub = StubPrinter::recording().await;
    let svc = Service::start("").await;
    let profile = json!({"base": "80mm", "feed_before": 4, "feed_after": 7, "cut_after": true});
    let (code, a) = post(&svc, "/v2/test", &look(at(&stub.address()), profile)).await;
    assert_eq!((code, a["outcome"].as_str()), (200, Some("printed")), "{a}");
    let jobs = stub.wait_jobs(1, SOON).await;
    let sheet = String::from_utf8_lossy(&jobs[0]);
    assert!(sheet.contains(&format!("tcp:{}", stub.address())), "{sheet}");
    assert!(sheet.contains("PRINT TEST"), "{sheet}");
    let head = esc::INIT.len() + esc::code_page(0).len();
    assert_eq!(jobs[0][head..head + 3], esc::feed(4));
    let tail = [&esc::feed(7)[..], &esc::cut(Cut::Partial).unwrap()].concat();
    assert!(jobs[0].ends_with(&tail));
}

// ── the refusals ─────────────────────────────────────────────────────────────

/// Post a job with this printer to a printer nobody needs: the refusal's status, code and text.
async fn refusal(svc: &Service, connection: Value, profile: Value) -> (u16, String, String) {
    let body = print(connection, profile, "queue", text("x"));
    let (code, a) = post(svc, "/v2/print", &body).await;
    assert_eq!(a["outcome"], "refused", "{a}");
    assert_eq!(a["schema_version"], 2, "{a}");
    let word = |k: &str| a[k].as_str().unwrap_or_default().to_string();
    (code, word("reason_code"), word("reason_text"))
}

#[tokio::test]
async fn a_valid_serial_or_usb_printer_is_not_in_this_build_yet() {
    let svc = Service::start("").await;
    for (connection, kind) in [
        (json!({"kind": "serial", "port": "COM3", "baud": 9600}), "serial"),
        (
            json!({"kind": "serial", "port": "/dev/ttyS0", "baud": 115_200, "data_bits": 7,
                   "parity": "even", "stop_bits": 2, "flow": "rts_cts", "hold": "keep_open"}),
            "serial",
        ),
        (json!({"kind": "usb", "vendor_id": 1208, "product_id": 514}), "usb"),
        (
            json!({"kind": "usb", "vendor_id": 1208, "product_id": 514, "serial": "J2",
                   "port_path": "1-4.2"}),
            "usb",
        ),
    ] {
        let (code, reason, said) = refusal(&svc, connection, mm58()).await;
        assert_eq!((code, reason.as_str()), (400, "connection_not_supported"));
        assert_eq!(
            said,
            format!("this build of the print service has no {kind} connection yet")
        );
    }
}

#[tokio::test]
async fn a_description_that_is_not_valid_is_refused_naming_the_field() {
    let svc = Service::start("allow_file_connection = true").await;
    let serial = |key: &str, value: Value| {
        let mut c = json!({"kind": "serial", "port": "COM3", "baud": 9600});
        c[key] = value;
        c
    };
    let usb = |key: &str, value: Value| {
        let mut c = json!({"kind": "usb", "vendor_id": 1208, "product_id": 514});
        c[key] = value;
        c
    };
    let connections = [
        (serial("baud", json!(1000)), "printer.connection: baud 1000"),
        (serial("baud", json!("9600")), "printer.connection.baud: "),
        (serial("port", json!("")), "printer.connection: port"),
        (serial("port", json!("LPT1")), "printer.connection: port \"LPT1\""),
        (serial("port", json!("COM")), "printer.connection: port \"COM\""),
        (serial("port", json!("/dev/")), "printer.connection: port"),
        (serial("data_bits", json!(9)), "printer.connection: data_bits 9"),
        (serial("stop_bits", json!(0)), "printer.connection: stop_bits 0"),
        (serial("parity", json!("mark")), "printer.connection.parity: "),
        (serial("flow", json!("yes")), "printer.connection.flow: "),
        (serial("hold", json!(true)), "printer.connection.hold: "),
        (
            json!({"kind": "serial", "baud": 9600}),
            "missing field `port`",
        ),
        (
            json!({"kind": "serial", "port": "COM3"}),
            "missing field `baud`",
        ),
        (usb("vendor_id", json!(65536)), "printer.connection.vendor_id: "),
        (usb("serial", json!(" ")), "printer.connection: serial"),
        (usb("port_path", json!("a\u{7}")), "printer.connection: port_path"),
        (
            json!({"kind": "usb", "vendor_id": 1208}),
            "missing field `product_id`",
        ),
        (at("printer.shop"), "printer.connection: address"),
        (at("printer.shop:0"), "printer.connection: address"),
        (at("printer.shop:99999"), "printer.connection: address"),
        (at("a\nb:9100"), "printer.connection: address"),
        (json!({"kind": "tcp"}), "missing field `address`"),
        (json!({"kind": "bluetooth"}), "printer.connection.kind: "),
        (json!({"address": "h:1"}), "missing field `kind`"),
        (json!("tcp:h:1"), "printer.connection: "),
        (
            json!({"kind": "windows_raw", "printer": ""}),
            "printer.connection: printer",
        ),
        (
            json!({"kind": "windows_driver", "printer": "P", "margin_left_mm": -1}),
            "margin_left_mm",
        ),
        (
            json!({"kind": "windows_driver", "printer": "P", "font": ""}),
            "printer.connection: font",
        ),
        (json!({"kind": "file", "dir": ""}), "printer.connection: dir"),
    ];
    for (connection, want) in connections {
        let shown = connection.to_string();
        let (code, reason, said) = refusal(&svc, connection, mm58()).await;
        assert_eq!((code, reason.as_str()), (400, "bad_printer"), "{shown}: {said}");
        assert!(said.contains(want), "{shown}: want {want:?} in {said:?}");
    }

    let tcp = at("192.0.2.10:9100");
    let drawn = json!({"kind": "windows_driver", "printer": "P"});
    let profiles = [
        (&tcp, json!({}), "printer.profile: missing field `base`"),
        (&tcp, json!({"base": "57mm"}), "printer.profile.base: "),
        (&tcp, json!({"base": "80mm", "chars_per_line": 15}), "chars_per_line"),
        (&tcp, json!({"base": "80mm", "chars_per_line": 129}), "chars_per_line"),
        (&tcp, json!({"base": "80mm", "code_page": "cp437"}), "code_page"),
        (&tcp, json!({"base": "80mm", "cut": "half"}), "printer.profile.cut: "),
        (&tcp, json!({"base": "80mm", "qr": "raster"}), "qr raster is not in this build yet"),
        (&tcp, json!({"base": "80mm", "qr_size": 0}), "printer.profile: qr_size 0"),
        (&tcp, json!({"base": "80mm", "qr_size": 17}), "printer.profile: qr_size 17"),
        (&tcp, json!({"base": "80mm", "feed_before": 256}), "printer.profile.feed_before: "),
        (&tcp, json!({"base": "80mm", "feed_after": -1}), "printer.profile.feed_after: "),
        (&tcp, json!({"base": "80mm", "cut_after": 1}), "printer.profile.cut_after: "),
        (&drawn, json!({"base": "80mm", "code_page": "cp1251"}), "code_page is not for"),
        (&drawn, json!({"base": "80mm", "code_page_number": 46}), "code_page_number is not for"),
        (&drawn, json!({"base": "80mm", "cut": "none"}), "cut is not for"),
        (&drawn, json!({"base": "80mm", "qr": "native"}), "qr is not for"),
        (&drawn, json!({"base": "80mm", "qr_size": 5}), "qr_size is not for"),
        (&drawn, json!({"base": "80mm", "drawer": false}), "drawer is not for"),
        (&drawn, json!({"base": "80mm", "cut_after": false}), "cut_after is not for"),
    ];
    for (connection, profile, want) in profiles {
        let shown = profile.to_string();
        let (code, reason, said) = refusal(&svc, connection.clone(), profile).await;
        assert_eq!((code, reason.as_str()), (400, "bad_printer"), "{shown}: {said}");
        assert!(said.contains(want), "{shown}: want {want:?} in {said:?}");
    }
    // Nothing of these became a printer: a look at one still finds room.
    let (code, a) = post(&svc, "/v2/look", &look(json!({"kind": "serial"}), mm58())).await;
    assert_eq!((code, a["reason_code"].as_str()), (400, Some("bad_printer")), "{a}");
}

#[tokio::test]
async fn a_file_connection_is_refused_unless_the_settings_allow_it() {
    let dir = tempfile::tempdir().unwrap();
    let folder = json!({"kind": "file", "dir": dir.path()});
    let svc = Service::start("").await;
    let (code, reason, said) = refusal(&svc, folder.clone(), mm58()).await;
    assert_eq!((code, reason.as_str()), (400, "connection_not_supported"));
    assert!(said.contains("allow_file_connection"), "{said}");
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);

    let svc = Service::start("allow_file_connection = true").await;
    let body = print(folder, mm58(), "wait", text("x"));
    let (code, a) = post(&svc, "/v2/print", &body).await;
    assert_eq!((code, a["outcome"].as_str()), (200, Some("printed")), "{a}");
    let file = std::fs::read_dir(dir.path()).unwrap().next().unwrap();
    assert_eq!(
        std::fs::read(file.unwrap().path()).unwrap(),
        bytes_of(&text("x"), &Capabilities::base_defaults(Base::Mm58))
    );
}

#[tokio::test]
async fn an_unknown_field_anywhere_is_a_bad_request_that_names_it() {
    let svc = Service::start("").await;
    let good = || print(at("192.0.2.10:9100"), mm58(), "queue", text("x"));
    let with = |change: fn(&mut Value)| {
        let mut body = good();
        change(&mut body);
        body
    };
    let cases = [
        (with(|b| b["colour"] = json!(1)), "unknown field `colour`", None),
        (
            with(|b| b["printer"]["colour"] = json!(1)),
            "printer: unknown field `colour`",
            None,
        ),
        (
            with(|b| b["printer"]["connection"]["colour"] = json!(1)),
            "printer.connection: unknown field `colour`",
            None,
        ),
        (
            with(|b| b["printer"]["profile"]["colour"] = json!(1)),
            "printer.profile: unknown field `colour`",
            None,
        ),
        (
            with(|b| {
                b["items"] = json!([{"kind": "cut"}, {"kind": "text", "text": "x", "colour": 1}])
            }),
            "unknown field `colour`",
            Some(1),
        ),
    ];
    for (body, want, item) in cases {
        let (code, a) = post(&svc, "/v2/print", &body).await;
        assert_eq!(
            (code, a["reason_code"].as_str()),
            (400, Some("bad_request")),
            "{a}"
        );
        assert!(a["reason_text"].as_str().unwrap().contains(want), "{a}");
        assert_eq!(a["item_index"].as_u64(), item, "{a}");
    }
    for path in ["/v2/look", "/v2/test"] {
        let mut body = look(at("192.0.2.10:9100"), mm58());
        body["mode"] = json!("wait");
        let (code, a) = post(&svc, path, &body).await;
        assert_eq!(
            (code, a["reason_code"].as_str()),
            (400, Some("bad_request")),
            "{path}: {a}"
        );
        assert!(
            a["reason_text"].as_str().unwrap().contains("unknown field `mode`"),
            "{path}: {a}"
        );
    }
    // In version 1 the same field of an item keeps its own reason.
    let v1 = job("front", "queue", json!([{"kind": "text", "text": "x", "colour": 1}]));
    let (_, a) = svc.print(v1).await;
    assert_eq!(a["reason_code"], "bad_item", "{a}");
}

#[tokio::test]
async fn the_rest_of_a_bad_request_is_refused_as_in_version_1() {
    let svc = Service::start("").await;
    let good = || print(at("192.0.2.10:9100"), mm58(), "queue", text("x"));
    let with = |change: fn(&mut Value)| {
        let mut body = good();
        change(&mut body);
        body
    };
    for (body, reason) in [
        (with(|b| b["schema_version"] = json!(1)), "bad_schema_version"),
        (with(|b| b["schema_version"] = json!(3)), "bad_schema_version"),
        // Version 2 has no printers by name.
        (with(|b| b["printer"] = json!("front")), "bad_request"),
        (with(|b| b["printer"] = json!(null)), "bad_request"),
        (with(|b| b["mode"] = json!("later")), "bad_request"),
        (with(|b| b["job_id"] = json!("")), "bad_request"),
        (with(|b| b["job_id"] = json!("a\nb")), "bad_request"),
        (with(|b| b["items"] = json!([])), "bad_request"),
        (with(|b| b["items"] = json!([{"kind": "photo"}])), "unknown_item"),
        (with(|b| b["items"] = json!([{"kind": "text"}])), "bad_item"),
        (with(|b| b["items"] = json!([{"kind": "text", "text": "☃"}])), "char_not_in_code_page"),
    ] {
        let (code, a) = post(&svc, "/v2/print", &body).await;
        assert_eq!((code, a["reason_code"].as_str()), (400, Some(reason)), "{a}");
        assert_eq!(a["schema_version"], 2, "{a}");
    }
    let (code, a) = svc.post_raw("/v2/print", "{").await;
    assert_eq!((code, a["reason_code"].as_str()), (400, Some("bad_request")), "{a}");
    let (code, a) = svc.post_raw("/v2/look", "{").await;
    assert_eq!((code, a["reason_code"].as_str()), (400, Some("bad_request")), "{a}");
    // The field is named: a mode that is not one is the mode's trouble.
    let (_, a) = post(&svc, "/v2/print", &with(|b| b["mode"] = json!("later"))).await;
    assert!(a["reason_text"].as_str().unwrap().starts_with("mode: "), "{a}");
}

#[tokio::test]
async fn a_failed_job_fails_as_in_version_1() {
    let svc = Service::start("").await;
    let body = print(at(&refusing_address()), mm58(), "wait", text("x"));
    let (code, a) = post(&svc, "/v2/print", &body).await;
    assert_eq!(
        (code, a["outcome"].as_str(), a["reason_code"].as_str()),
        (502, Some("failed"), Some("device_connect")),
        "{a}"
    );
}
