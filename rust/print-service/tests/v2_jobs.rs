//! Version 2 of the contract against network printers: the printer is described in the request.
//! The bytes, the profile, the queue of a physical printer and its life, the refusals.

mod support;

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use print_contract::{v2, Base, Cut, Item};
use print_service::caps::{Capabilities, Overrides};
use print_service::device::connect_any;
use print_service::render::{esc, render};
use print_service::Settings;
use serde_json::{json, Value};
use support::{big_items, job, refusing_address, tcp, Service, StubPrinter, Unanswering};
use tokio::net::TcpStream;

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

/// What [`mm58`] comes to: version 1's, and the printer is told the width of its paper.
fn caps_mm58() -> Capabilities {
    Capabilities {
        print_area_dots: Some(384),
        ..Capabilities::base_defaults(Base::Mm58)
    }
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
        // Version 1 never tells a printer the width of its paper, as version 2 does for 58 mm.
        (
            "base = \"58mm\"",
            json!({"base": "58mm", "print_area_dots": 0}),
        ),
        ("base = \"80mm\"", json!({"base": "80mm"})),
        (
            "base = \"80mm\"\nchars_per_line = 42\ncode_page = \"cp1251\"\ncode_page_number = 17\ncut = \"full\"\ndrawer = false",
            json!({"base": "80mm", "chars_per_line": 42, "code_page": "cp1251",
                   "code_page_number": 17, "cut": "full", "drawer": false}),
        ),
        (
            "base = \"58mm\"\ncut = \"partial\"\ndrawer = true\nqr = \"native\"",
            json!({"base": "58mm", "cut": "partial", "drawer": true, "qr": "native",
                   "print_area_dots": 0}),
        ),
    ];
    let settings: String = kinds
        .iter()
        .enumerate()
        .map(|(i, (keys, _))| tcp(&format!("p{i}"), &stub.address(), keys))
        .collect();
    let svc = Service::start(&settings).await;
    for (i, (_, profile)) in kinds.into_iter().enumerate() {
        let (code, a1) = svc.print(job(&format!("p{i}"), "wait", every_kind())).await;
        assert_eq!(code, 200, "{a1}");
        stub.wait_jobs(2 * i + 1, SOON).await;
        let body = print(at(&stub.address()), profile, "wait", every_kind());
        let (code, a2) = post(&svc, "/v2/print", &body).await;
        assert_eq!(code, 200, "{a2}");
        let jobs = stub.wait_jobs(2 * i + 2, SOON).await;
        assert_eq!(jobs[2 * i], jobs[2 * i + 1], "p{i}");
        assert_eq!(a1["skipped"], a2["skipped"], "p{i}");
        assert_eq!(a1["schema_version"], 1);
        assert_eq!(a2["schema_version"], 2);
    }
    // The named printers are version 1's: a described one is not among them.
    let (_, list) = svc.get("/v1/printers").await;
    assert_eq!(list["printers"].as_array().unwrap().len(), 4, "{list}");
}

#[tokio::test]
async fn the_profiles_feed_and_cut_go_around_the_jobs_own_items() {
    let stub = StubPrinter::recording().await;
    let svc = Service::start("").await;
    let items =
        json!([{"kind": "feed", "lines": 1}, {"kind": "text", "text": "x"}, {"kind": "cut"}]);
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

// ── a character the code page lacks ──────────────────────────────────────────

#[tokio::test]
async fn a_character_the_page_lacks_is_replaced_and_the_answer_says_which() {
    let stub = StubPrinter::recording().await;
    let svc = Service::start("").await;
    let caps = caps_mm58();
    let issued = json!([
        {"kind": "text", "text": "Кава «Зірка» № 5, їжа", "bold": true},
        {"kind": "pair", "left": "Ґанок", "right": "12 ₴"},
        {"kind": "rule", "ch": "—"},
        {"kind": "qr", "data": "ід"},
        // The width is counted with what is printed: 3 lines of dots.
        {"kind": "text", "text": "…".repeat(32)},
    ]);
    // The page has № and ї.
    let on_paper = json!([
        {"kind": "text", "text": "Кава \"Зiрка\" № 5, їжа", "bold": true},
        {"kind": "pair", "left": "Ганок", "right": "12 грн"},
        {"kind": "rule", "ch": "-"},
        {"kind": "qr", "data": "ід"},
        {"kind": "text", "text": ".".repeat(96)},
    ]);
    let mut body = print(at(&stub.address()), mm58(), "wait", issued.clone());
    body["job_id"] = json!("receipt");
    let (code, a) = post(&svc, "/v2/print", &body).await;
    assert_eq!((code, a["outcome"].as_str()), (200, Some("printed")), "{a}");
    let said = json!({"count": 38, "characters": "« і » Ґ ₴ — …"});
    assert_eq!(a["substituted"], said, "{a}");
    assert_eq!(stub.wait_jobs(1, SOON).await, [bytes_of(&on_paper, &caps)]);

    // A repeat, though nothing of it is printed, tells of the job that was. (`"` for the other
    // quotes: on paper it is the same job.)
    body["items"][0]["text"] = json!("Кава \"Зірка\" № 5, їжа");
    let (_, a) = post(&svc, "/v2/print", &body).await;
    assert_eq!((&a["duplicate"], &a["substituted"]), (&json!(true), &said));

    // Nothing to replace: not a word of it.
    let body = print(at(&stub.address()), mm58(), "wait", on_paper);
    let (_, a) = post(&svc, "/v2/print", &body).await;
    assert_eq!(
        (&a["outcome"], &a["substituted"]),
        (&json!("printed"), &json!(null))
    );

    let profile = json!({"base": "58mm", "unencodable": "refuse"});
    let body = print(at(&stub.address()), profile, "wait", issued);
    let (code, a) = post(&svc, "/v2/print", &body).await;
    assert_refused(code, &a, "char_not_in_code_page", "cp866");
    assert_eq!(
        (&a["item_index"], &a["character"]),
        (&json!(0), &json!("«"))
    );
    assert!(a["substituted"].is_null(), "{a}");
    assert_eq!(stub.jobs().len(), 2);
}

/// Never "printed" about a job that was not: a used id with something else in it is another job.
#[tokio::test]
async fn a_used_job_id_with_something_else_to_print_is_a_new_job() {
    let stub = StubPrinter::recording().await;
    let svc = Service::start("").await;
    let sent = async |items: Value| {
        let mut body = print(at(&stub.address()), mm58(), "wait", items);
        body["job_id"] = json!("order-7");
        let (code, a) = post(&svc, "/v2/print", &body).await;
        assert_eq!((code, a["outcome"].as_str()), (200, Some("printed")), "{a}");
        (a["duplicate"] == true, a["job_id_reused"] == true)
    };
    assert_eq!(sent(text("one")).await, (false, false));
    assert_eq!(sent(text("two")).await, (false, true));
    assert_eq!(sent(text("two")).await, (true, false));
    // The id is the last job's: the first is not known by it any more.
    assert_eq!(sent(text("one")).await, (false, true));
    assert_eq!(stub.wait_jobs(3, SOON).await.len(), 3);
}

/// Both versions remember one printer's ids together; whether a job is a repeat is judged by the
/// rule of the version it comes through now.
#[tokio::test]
async fn an_id_of_the_other_version_is_judged_by_the_rule_of_this_one() {
    let (named, described) = (
        StubPrinter::recording().await,
        StubPrinter::recording().await,
    );
    let settings = "allow_inline_printer = true\n".to_string();
    let svc = Service::start(&(settings + &tcp("front", &named.address(), ""))).await;
    // A printer of the settings, and one that both versions describe.
    let inline = json!({"method": "escpos_tcp", "address": described.address(), "base": "80mm"});
    for (stub, name) in [(&named, json!("front")), (&described, inline)] {
        let sent = async |v: u32, id: &str, t: &str| {
            let mut body = if v == 1 {
                let mut body = job("front", "wait", text(t));
                body["printer"] = name.clone();
                body
            } else {
                let profile = json!({"base": "80mm"});
                print(at(&stub.address()), profile, "wait", text(t))
            };
            body["job_id"] = json!(id);
            let (code, a) = post(&svc, &format!("/v{v}/print"), &body).await;
            assert_eq!((code, a["outcome"].as_str()), (200, Some("printed")), "{a}");
            assert!(v == 2 || a.get("job_id_reused").is_none(), "{a}");
            (a["duplicate"] == true, a["job_id_reused"] == true)
        };
        let (new, repeat, reused) = ((false, false), (true, false), (false, true));
        // First through version 1.
        assert_eq!(sent(1, "a", "one").await, new);
        assert_eq!(sent(2, "a", "two").await, reused);
        assert_eq!(sent(2, "a", "two").await, repeat);
        // First through version 2. What version 1 called a repeat did not take the id.
        assert_eq!(sent(2, "b", "three").await, new);
        assert_eq!(sent(1, "b", "four").await, repeat);
        assert_eq!(sent(2, "b", "three").await, repeat);
        // Within version 1, as it always was.
        assert_eq!(sent(1, "b", "five").await, repeat);
        let jobs = stub.wait_jobs(3, SOON).await;
        assert_eq!(jobs.len(), 3);
        for (job, t) in jobs.iter().zip(["one", "two", "three"]) {
            assert!(job.windows(t.len()).any(|w| w == t.as_bytes()), "{t}");
        }
    }
}

/// The sheet of version 2 has the whole alphabet on it and is printed on every code page.
#[tokio::test]
async fn the_test_sheet_shows_what_the_code_page_lacks() {
    let stub = StubPrinter::recording().await;
    let svc = Service::start("").await;
    for (page, lacks) in [
        (
            "cp866",
            json!({"count": 17, "characters": "Ґ І ґ і ₴ € « »"}),
        ),
        (
            "cp1125",
            json!({"count": 13, "characters": "₴ € « » „ “ ” ‘"}),
        ),
        ("cp1251", json!({"count": 2, "characters": "₴ ʼ"})),
    ] {
        for unencodable in ["substitute", "refuse"] {
            let profile = json!({"base": "80mm", "code_page": page, "unencodable": unencodable});
            let (_, a) = post(&svc, "/v2/test", &look(at(&stub.address()), profile)).await;
            assert_eq!(a["outcome"], "printed", "{a}");
            assert_eq!(a["substituted"], lacks, "{a}");
        }
    }
    let sheet = &stub.wait_jobs(6, SOON).await[5];
    let line = encoding_rs::WINDOWS_1251
        .encode("АБВГҐДЕЄЖЗИІЇЙКЛМНОПРСТУФХЦЧШЩЬЮЯ\n")
        .0;
    // Once by itself as in version 1, once in the line of version 2.
    let found = sheet.windows(line.len()).filter(|w| *w == &line[..]);
    assert_eq!(found.count(), 2);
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
    let caps = caps_mm58();
    assert_eq!(sent[0], bytes_of(&big_items(400_000), &caps));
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
    // A second key would not know the job id. Whether the job prints does not matter here
    // (`localhost` may be the IPv6 one first).
    let svc = Service::start("").await;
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
    let settings = Settings {
        max_described_printers: max,
        idle_printer: idle,
        ..Settings::default()
    };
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
    let caps = &st.capabilities;
    assert_eq!(
        (caps.chars_per_line, caps.code_page.as_str()),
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
    let key = format!("tcp:{}", stub.address());
    assert!(sheet.contains(&key), "{sheet}");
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
async fn a_description_that_is_not_valid_is_refused_naming_the_field() {
    let svc = Service::start("allow_file_connection = true").await;
    // A port's right name here, and one that is right on the other system.
    let (port, foreign) = if cfg!(windows) {
        ("COM3", "/dev/ttyS0")
    } else {
        ("/dev/ttyS0", "COM3")
    };
    let serial = |key: &str, value: Value| {
        let mut c = json!({"kind": "serial", "port": port, "baud": 9600});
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
        (
            serial("port", json!("LPT1")),
            "port \"LPT1\" is not a serial",
        ),
        (serial("port", json!("COM")), "port \"COM\" is not a serial"),
        (
            serial("port", json!(foreign)),
            "is not a serial port of the computer this service runs on",
        ),
        (serial("port", json!("/dev/")), "printer.connection: port"),
        (serial("data_bits", json!(9)), "connection: data_bits 9"),
        (serial("stop_bits", json!(0)), "connection: stop_bits 0"),
        (
            serial("open_timeout_ms", json!(499)),
            "connection: open_timeout_ms 499",
        ),
        (
            serial("open_timeout_ms", json!(30_001)),
            "connection: open_timeout_ms 30001",
        ),
        (serial("parity", json!("mark")), "connection.parity: "),
        (serial("flow", json!("yes")), "printer.connection.flow: "),
        (serial("hold", json!(true)), "printer.connection.hold: "),
        (
            json!({"kind": "serial", "baud": 9600}),
            "missing field `port`",
        ),
        (
            json!({"kind": "serial", "port": port}),
            "missing field `baud`",
        ),
        (usb("vendor_id", json!(65536)), "connection.vendor_id: "),
        (usb("serial", json!(" ")), "printer.connection: serial"),
        (usb("port_path", json!("a\u{7}")), "connection: port_path"),
        (usb("hold", json!(1)), "printer.connection.hold: "),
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
        (
            json!({"kind": "file", "dir": ""}),
            "connection: dir is empty",
        ),
    ];
    for (connection, want) in connections {
        bad_printer(&svc, connection, mm58(), want).await;
    }
    // What becomes a printer's key has a longest length.
    let a = |n: usize| "a".repeat(n);
    let host = format!("{}:9100", a(254));
    let port = format!("/dev/{}", a(251));
    for (connection, want) in [
        (at(&host), "address is longer than 253 characters"),
        (at(&a(1000)), "address is longer than 253 characters"),
        (
            json!({"kind": "windows_raw", "printer": a(261)}),
            "printer is longer than 260 characters",
        ),
        (
            json!({"kind": "windows_driver", "printer": a(261)}),
            "printer is longer than 260 characters",
        ),
        (
            json!({"kind": "file", "dir": a(1025)}),
            "dir is longer than 1024 characters",
        ),
        (
            serial("port", json!(port)),
            "port is longer than 255 characters",
        ),
        (
            usb("serial", json!(a(256))),
            "serial is longer than 255 characters",
        ),
        (
            usb("port_path", json!(a(256))),
            "port_path is longer than 255 characters",
        ),
    ] {
        bad_printer(&svc, connection, mm58(), want).await;
    }

    let tcp = at("192.0.2.10:9100");
    bad_printer(&svc, tcp.clone(), json!({}), "missing field `base`").await;
    for (key, value, want) in [
        ("base", json!("57mm"), "printer.profile.base: "),
        ("chars_per_line", json!(15), "chars_per_line"),
        ("chars_per_line", json!(129), "chars_per_line"),
        ("code_page", json!("cp437"), "code_page"),
        ("cut", json!("half"), "printer.profile.cut: "),
        ("qr", json!("picture"), "printer.profile.qr: "),
        ("dots_per_line", json!(199), "dots_per_line 199"),
        ("dots_per_line", json!(1201), "dots_per_line 1201"),
        ("print_area_dots", json!(1), "print_area_dots 1 "),
        ("print_area_dots", json!(199), "print_area_dots 199"),
        ("print_area_dots", json!(1201), "print_area_dots 1201"),
        (
            "print_area_dots",
            json!("no"),
            "printer.profile.print_area_dots: ",
        ),
        ("chars_per_line_condensed", json!(15), "_condensed 15"),
        ("chars_per_line_condensed", json!(129), "_condensed 129"),
        ("barcode", json!("bit_image"), "printer.profile.barcode: "),
        ("beep", json!([7]), "printer.profile.beep: "),
        ("density", json!(0), "needs a density_command"),
        ("density_command", json!("dc2_hash"), "density is missing"),
        ("max_text_scale", json!(0), "max_text_scale 0"),
        ("max_text_scale", json!(9), "max_text_scale 9"),
        ("image", json!("raster"), "printer.profile.image: "),
        ("stored_logo", json!("esc"), "printer.profile.stored_logo: "),
        ("qr_size", json!(0), "printer.profile: qr_size 0"),
        ("qr_size", json!(17), "printer.profile: qr_size 17"),
        ("feed_before", json!(256), "printer.profile.feed_before: "),
        ("feed_after", json!(-1), "printer.profile.feed_after: "),
        ("cut_after", json!(1), "printer.profile.cut_after: "),
        ("text", json!("nobody"), "printer.profile.text: "),
        ("text_font", json!(1), "printer.profile.text_font: "),
        ("text_font_bold", json!(1), "printer.profile.text_font_bold: "),
    ] {
        let mut profile = mm58();
        profile[key] = value;
        bad_printer(&svc, tcp.clone(), profile, want).await;
    }
    // What a driver does by its own settings is not for the profile, whatever its value.
    for (key, value) in [
        ("code_page", json!("cp1251")),
        ("code_page_number", json!(46)),
        ("dots_per_line", json!(384)),
        ("print_area_dots", json!(0)),
        ("cut", json!("none")),
        ("qr", json!("native")),
        ("qr_size", json!(5)),
        ("barcode", json!("none")),
        ("drawer", json!(false)),
        ("beep", json!("none")),
        ("density_command", json!("none")),
        ("density", json!(0)),
        ("cut_after", json!(false)),
    ] {
        let drawn = json!({"kind": "windows_driver", "printer": "P"});
        let mut profile = mm58();
        profile[key] = value;
        let want = format!("printer.profile: {key} is not for");
        bad_printer(&svc, drawn, profile, &want).await;
    }
}

/// The description is refused `bad_printer` with `want` in the text.
async fn bad_printer(svc: &Service, connection: Value, profile: Value, want: &str) {
    let shown = format!("{connection} {profile}");
    let (code, reason, said) = refusal(svc, connection, profile).await;
    assert_eq!((code, &*reason), (400, "bad_printer"), "{shown}: {said}");
    assert!(said.contains(want), "{shown}: want {want:?} in {said:?}");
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
        bytes_of(&text("x"), &caps_mm58())
    );
}

/// A look at a folder writes into it: it must not come to that.
#[tokio::test]
async fn a_look_and_a_test_sheet_are_refused_where_a_job_is() {
    let dir = tempfile::tempdir().unwrap();
    let svc = Service::start("").await;
    let folder = json!({"kind": "file", "dir": dir.path()});
    for path in ["/v2/look", "/v2/test"] {
        let (code, a) = post(&svc, path, &look(folder.clone(), mm58())).await;
        assert_refused(code, &a, "connection_not_supported", "connection");
    }
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[tokio::test]
async fn a_service_for_its_named_printers_only_refuses_every_description() {
    let stub = StubPrinter::recording().await;
    let toml = format!(
        "allow_described_printer = false\n{}",
        tcp("front", &stub.address(), "")
    );
    let svc = Service::start(&toml).await;
    let here = || at(&stub.address());
    for (path, body) in [
        ("/v2/print", print(here(), mm58(), "queue", text("x"))),
        ("/v2/look", look(here(), mm58())),
        ("/v2/test", look(here(), mm58())),
    ] {
        let (code, a) = post(&svc, path, &body).await;
        assert_eq!(
            (code, a["reason_code"].as_str()),
            (403, Some("described_printer_off")),
            "{path}: {a}"
        );
        let said = a["reason_text"].as_str().unwrap();
        assert!(said.contains("allow_described_printer"), "{said}");
    }
    assert_eq!(stub.connections(), 0);
    let (_, a) = svc.get("/v2/about").await;
    assert_eq!(a["described_printers"], false, "{a}");
    // The named one prints.
    let (code, a) = svc.print(job("front", "wait", text("x"))).await;
    assert_eq!((code, a["outcome"].as_str()), (200, Some("printed")), "{a}");

    let (_, a) = Service::start("").await.get("/v2/about").await;
    assert_eq!(a["described_printers"], true, "{a}");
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
        (
            with(|b| b["colour"] = json!(1)),
            "unknown field `colour`",
            None,
        ),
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
        assert_refused(code, &a, "bad_request", want);
        assert_eq!(a["item_index"].as_u64(), item, "{a}");
    }
    for path in ["/v2/look", "/v2/test"] {
        let mut body = look(at("192.0.2.10:9100"), mm58());
        body["mode"] = json!("wait");
        let (code, a) = post(&svc, path, &body).await;
        assert_refused(code, &a, "bad_request", "unknown field `mode`");
    }
    // In version 1 the same field of an item keeps its own reason.
    let items = json!([{"kind": "text", "text": "x", "colour": 1}]);
    let (_, a) = svc.print(job("front", "queue", items)).await;
    assert_eq!(a["reason_code"], "bad_item", "{a}");
}

#[tokio::test]
async fn the_rest_of_a_bad_request_is_refused_as_in_version_1() {
    let svc = Service::start("").await;
    for (key, value, reason, want) in [
        ("schema_version", json!(1), "bad_schema_version", "got 1"),
        ("schema_version", json!(3), "bad_schema_version", "got 3"),
        // Version 2 has no printers by name.
        ("printer", json!("front"), "bad_request", "printer"),
        ("printer", json!(null), "bad_request", "printer"),
        ("mode", json!("later"), "bad_request", "mode: unknown"),
        ("job_id", json!(""), "bad_request", "job_id"),
        ("job_id", json!("a\nb"), "bad_request", "job_id"),
        ("items", json!([]), "bad_request", "items"),
        ("items", json!([{"kind": "photo"}]), "unknown_item", "photo"),
        ("items", json!([{"kind": "text"}]), "bad_item", "`text`"),
        (
            "items",
            json!([{"kind": "cut"}, {"kind": "pair", "left": "a", "right": 5}]),
            "bad_item",
            "item 1: pair.right: invalid type",
        ),
        (
            "items",
            json!([{"kind": "text", "text": "x", "align": "middle"}]),
            "bad_item",
            "item 0: text.align: unknown variant",
        ),
        (
            "items",
            json!([{"kind": "feed", "lines": 256}]),
            "bad_item",
            "item 0: feed.lines: ",
        ),
        // No code page's matter: refused, never replaced.
        ("items", text("\u{1B}@"), "char_not_in_code_page", "U+001B"),
    ] {
        let mut body = print(at("192.0.2.10:9100"), mm58(), "queue", text("x"));
        body[key] = value;
        let (code, a) = post(&svc, "/v2/print", &body).await;
        assert_refused(code, &a, reason, want);
    }
    for path in ["/v2/print", "/v2/look", "/v2/test"] {
        let (code, a) = svc.post_raw(path, "{").await;
        assert_refused(code, &a, "bad_request", "not JSON");
    }
}

/// An HTTP 400 of version 2 with this reason and `want` in the text.
fn assert_refused(code: u16, a: &Value, reason: &str, want: &str) {
    assert_eq!(code, 400, "{a}");
    assert_eq!(a["schema_version"], 2, "{a}");
    assert_eq!(a["reason_code"], reason, "{a}");
    let said = a["reason_text"].as_str().unwrap();
    assert!(said.contains(want), "want {want:?} in {said:?}");
}

#[tokio::test]
async fn a_failed_job_fails_as_in_version_1() {
    let svc = Service::start("").await;
    let nobody = refusing_address();
    let body = print(at(&nobody), mm58(), "wait", text("x"));
    let (code, a) = post(&svc, "/v2/print", &body).await;
    assert_eq!(
        (code, a["outcome"].as_str(), a["reason_code"].as_str()),
        (502, Some("failed"), Some("device_connect")),
        "{a}"
    );
}

/// What the tests above and those of version 1 stand on: the port is nobody else's while the
/// address is kept, and a connection to it is refused, not left without an answer.
#[tokio::test]
async fn an_address_that_refuses_is_held_and_refuses() {
    let held = refusing_address();
    let taken = std::net::TcpListener::bind(&*held);
    assert_eq!(taken.unwrap_err().kind(), std::io::ErrorKind::AddrInUse);
    for _ in 0..2 {
        let e = TcpStream::connect(&*held).await.unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::ConnectionRefused);
    }
}

// ── a name of several addresses ──────────────────────────────────────────────

/// `localhost` may be the IPv6 address first while the printer listens on the IPv4 one: every
/// address is tried within the one bound, and the last error is the one that is told.
#[tokio::test]
async fn each_address_of_a_name_is_tried_and_the_last_error_is_told() {
    let held = [refusing_address(), refusing_address()];
    let [first, second] = [&held[0], &held[1]].map(|a| a.parse::<SocketAddr>().unwrap());
    let stub = StubPrinter::recording().await;
    let whom = |c: TcpStream| c.peer_addr().unwrap();

    let c = connect_any("h:1", &[first, stub.addr], SOON).await.unwrap();
    assert_eq!(whom(c), stub.addr);
    let c = connect_any("h:1", &[stub.addr, first], SOON).await.unwrap();
    assert_eq!(whom(c), stub.addr);

    let e = connect_any("h:1", &[first, second], SOON)
        .await
        .unwrap_err();
    assert_eq!(e.code, "device_connect");
    let last = format!("cannot connect to h:1 ({second}): ");
    assert!(e.text.starts_with(&last), "{}", e.text);
    let e = connect_any("h:1", &[], SOON).await.unwrap_err();
    assert_eq!(e.code, "device_connect");
    assert!(e.text.contains("no address"), "{}", e.text);

    // One that does not answer at all leaves the next one its share of the time.
    let silent = Unanswering::new().await;
    let within = Duration::from_secs(2);
    let t = Instant::now();
    let c = connect_any("h:1", &[silent.addr, stub.addr], within)
        .await
        .unwrap();
    assert_eq!(whom(c), stub.addr);
    assert!(t.elapsed() < within, "{:?}", t.elapsed());
}
