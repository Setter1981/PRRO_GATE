//! Lane P: what comes in. A request nothing is wrong with is accepted; one damaged in any way there
//! is a name for is refused, by a reason of the contract and with the place in words, and no printer
//! hears of it. The same for the settings file: accepted, or refused with the key named.

use axum::body::Body;
use axum::http::Request;
use axum::Router;
use base64::prelude::{Engine, BASE64_STANDARD};
use print_contract::v2::{self, Connection, Flow, Hold, Parity, Printer, Serial, Tcp};
use print_contract::{InlinePrinter, Method, Mode, PrintRequest, PrinterRef};
use print_service::config::Platform;
use print_service::printers::Registry;
use print_service::{api, Settings};
use proptest::option::of;
use proptest::prelude::*;
use proptest::sample::{select, Index};
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::{json, Value};

use crate::common::{
    ask, ask_whole, check, check_met, get, ok, post, seeds, virtually, word, Tally, Verdict,
};
use crate::fake::World;
use crate::jobs::{good_items, good_items_2, items, items_2, profile, profile_2};

// ── requests nothing is wrong with ───────────────────────────────────────────

fn mode() -> impl Strategy<Value = Mode> {
    select(&[Mode::Wait, Mode::Queue][..])
}

fn hold() -> impl Strategy<Value = Hold> {
    select(&[Hold::PerJob, Hold::KeepOpen][..])
}

fn serial() -> impl Strategy<Value = Serial> {
    (
        "(COM|com)[1-9][0-9]?",
        select(v2::BAUD_RATES),
        of(7..=8u8),
        of(select(&[Parity::None, Parity::Even, Parity::Odd][..])),
        of(1..=2u8),
        of(select(
            &[Flow::None, Flow::RtsCts, Flow::DtrDsr, Flow::XonXoff][..],
        )),
        of(hold()),
        of(v2::OPEN_TIMEOUT_MS),
    )
        .prop_map(
            |(port, baud, data_bits, parity, stop_bits, flow, hold, open_timeout_ms)| Serial {
                port,
                baud,
                data_bits,
                parity,
                stop_bits,
                flow,
                hold,
                open_timeout_ms,
            },
        )
}

fn address() -> impl Strategy<Value = String> {
    let host = prop_oneof![
        "[a-z]{1,9}\\.shop",
        Just("192.0.2.9".into()),
        Just("[2001:db8::9]".into())
    ];
    (host, 1..=65535u16).prop_map(|(host, port)| format!("{host}:{port}"))
}

/// A connection this service has.
fn reachable() -> impl Strategy<Value = Connection> {
    prop_oneof![
        address().prop_map(|address| Connection::Tcp(Tcp { address })),
        serial().prop_map(Connection::Serial),
    ]
}

/// A printer this service has a connection to.
fn printer() -> impl Strategy<Value = Printer> {
    (reachable(), profile_2()).prop_map(|(connection, profile)| Printer {
        connection,
        profile: v2::Profile {
            // Whatever the job, it can be printed.
            qr: profile.qr.filter(|qr| *qr != v2::Qr::None),
            unencodable: None,
            ..profile
        },
    })
}

/// A printer of version 1: the one in the settings, or described.
fn printer_1() -> impl Strategy<Value = PrinterRef> {
    let described = (address(), profile()).prop_map(|(address, p)| {
        PrinterRef::Inline(InlinePrinter {
            method: Method::EscposTcp,
            address,
            base: p.base,
            chars_per_line: p.chars_per_line,
            code_page: p.code_page,
            code_page_number: p.code_page_number,
            cut: p.cut,
            qr: Some(print_contract::Qr::Native),
            drawer: p.drawer,
        })
    });
    prop_oneof![Just(PrinterRef::Name("front".into())), described]
}

/// A request: its route and its body.
#[derive(Debug, Clone)]
struct Asked {
    path: &'static str,
    body: Value,
}

impl Asked {
    fn schema(&self) -> u32 {
        if self.path.starts_with("/v2/") {
            2
        } else {
            1
        }
    }

    fn is_a_job(&self) -> bool {
        !["/v2/look", "/v2/preview"].contains(&self.path)
    }
}

/// A request's kind of waiting, its wait and its id.
fn head() -> impl Strategy<Value = (Mode, Option<u64>, Option<String>)> {
    (mode(), of(0..20_000u64), of("[a-z0-9]{1,64}"))
}

/// A job of version 2, printed or shown.
fn job_2() -> impl Strategy<Value = (&'static str, Value)> {
    let path = prop_oneof![3 => Just("/v2/print"), 1 => Just("/v2/preview")];
    let jobs = (path, printer(), head(), any::<bool>(), good_items_2());
    jobs.prop_map(|(path, printer, (mode, wait_ms, job_id), beep, items)| {
        let body = v2::PrintRequest {
            schema_version: 2,
            printer,
            mode,
            wait_ms,
            job_id,
            beep,
            items,
        };
        (path, serde_json::to_value(body).unwrap())
    })
}

fn asked() -> impl Strategy<Value = Asked> {
    let first = (printer_1(), head(), good_items()).prop_map(|(printer, head, items)| {
        let (mode, wait_ms, job_id) = head;
        let body = PrintRequest {
            schema_version: 1,
            printer,
            mode,
            wait_ms,
            job_id,
            items,
        };
        ("/v1/print", serde_json::to_value(body).unwrap())
    });
    let path = select(&["/v2/look", "/v2/test"][..]);
    let look = (path, printer(), of(100..20_000u64)).prop_map(|(path, printer, wait_ms)| {
        let body = v2::LookRequest {
            schema_version: 2,
            printer,
            wait_ms,
        };
        (path, serde_json::to_value(body).unwrap())
    });
    let data = proptest::collection::vec(any::<u8>(), 1..200);
    let raw =
        (reachable(), head(), data).prop_map(|(connection, (mode, wait_ms, job_id), data)| {
            let body = v2::RawRequest {
                schema_version: 2,
                connection,
                mode,
                wait_ms,
                job_id,
                data: BASE64_STANDARD.encode(data),
            };
            ("/v2/raw", serde_json::to_value(body).unwrap())
        });
    prop_oneof![3 => first, 4 => job_2(), 2 => look, 2 => raw]
        .prop_map(|(path, body)| Asked { path, body })
}

fn service() -> (std::sync::Arc<World>, Router) {
    service_for(&["https://till.example".into()])
}

/// The service, with the origins whose pages may call.
fn service_for(origins: &[String]) -> (std::sync::Arc<World>, Router) {
    let settings = Settings::from_toml(&format!(
        "allowed_origins = {origins:?}\nallow_inline_printer = true\n[[printer]]\n\
         name = \"front\"\nmethod = \"escpos_tcp\"\naddress = \"192.0.2.10:9100\"\nbase = \"80mm\"",
    ));
    let world = World::new();
    let app = api::router(Registry::start_on(&settings.unwrap(), world.systems()));
    (world, app)
}

fn accepted(asked: &Asked, code: u16, answer: &Value) -> Verdict {
    // Version 1 refuses a letter the code page lacks: its texts are not chosen by the page here.
    let letter = asked.schema() == 1 && word(answer, "reason_code") == "char_not_in_code_page";
    let done = match asked.is_a_job() {
        true if asked.body["mode"] == "queue" => word(answer, "outcome") == "queued",
        true if asked.body["wait_ms"].as_u64().is_some_and(|ms| ms < 10) => true,
        true => word(answer, "outcome") == "printed",
        false if asked.path == "/v2/preview" => answer["lines"].is_array(),
        false => word(answer, "state") == "ready",
    };
    ok((done && (200..300).contains(&code)) || letter, || {
        format!("{code}: {answer}")
    })
}

#[test]
fn a_right_request_is_accepted() {
    let kinds = select(&["application/json", "Application/JSON; charset=utf-8"][..]);
    check(seeds!("accepted"), (asked(), kinds), |(asked, kind)| {
        virtually(async {
            let (_world, app) = service();
            let request = Request::post(asked.path).header("content-type", *kind);
            let body = Body::from(asked.body.to_string());
            let (code, answer) = ask(&app, request.body(body).unwrap()).await;
            accepted(asked, code, &answer)
        })
    });
}

// ── web pages ────────────────────────────────────────────────────────────────

/// A web page's origin: scheme, host, port.
type Origin = (&'static str, &'static str, Option<u16>);

fn origin() -> impl Strategy<Value = Origin> {
    (
        select(&["http", "https"][..]),
        select(
            &[
                "till.example",
                "till.example.net",
                "ill.example",
                "192.0.2.7",
                "[::1]",
            ][..],
        ),
        select(&[None, Some(80), Some(443), Some(8080), Some(808)][..]),
    )
}

fn written((scheme, host, port): &Origin) -> String {
    let port = port.map(|p| format!(":{p}")).unwrap_or_default();
    format!("{scheme}://{host}{port}")
}

/// Two ways to write one origin: a port left out is the scheme's usual one.
fn is_one(a: &Origin, b: &Origin) -> bool {
    let port = |o: &Origin| o.2.unwrap_or(if o.0 == "http" { 80 } else { 443 });
    (a.0, a.1, port(a)) == (b.0, b.1, port(b))
}

/// How a header `Origin` is written. No browser writes any but the first and `null` (a page out of a
/// file).
fn spelling() -> impl Strategy<Value = &'static str> {
    prop_oneof![
        3 => Just("as it is"),
        1 => Just("in upper case"),
        6 => select(&[
            "null", "", "with a path", "with a slash", "with a user", "with a dot", "twice",
        ][..]),
    ]
}

/// The values of the header, and whether they may be an origin at all.
fn spelled(origin: &Origin, how: &str) -> (Vec<String>, bool) {
    let plain = written(origin);
    let (one, right) = match how {
        "as it is" => (plain, true),
        "in upper case" => (plain.to_uppercase(), true),
        "with a path" => (plain + "/till", false),
        "with a slash" => (plain + "/", false),
        "with a user" => (plain.replace("://", "://user@"), false),
        // Another name, to a browser too.
        "with a dot" => (
            plain.replacen(origin.1, &format!("{}.", origin.1), 1),
            false,
        ),
        "twice" => (plain, false),
        value => (value.to_string(), false),
    };
    (vec![one; if how == "twice" { 2 } else { 1 }], right)
}

#[test]
fn a_page_is_served_when_its_origin_is_listed_and_only_then() {
    // The page's own origin is often one of those listed.
    let listed = proptest::collection::vec(origin(), 0..5);
    let own = (origin(), any::<Option<Index>>(), spelling());
    let misspelled = Tally::of("a listed origin spelled as it must not be", 64);
    let requests = (asked(), listed, own, 0..8u8);
    check_met(seeds!("pages"), requests, &[&misspelled], |case| {
        let (asked, listed, (other, own, how), any) = case;
        let page = match own {
            Some(at) if !listed.is_empty() => at.get(listed),
            _ => other,
        };
        let (pages, right) = spelled(page, how);
        let (allowed, entries) = if *any == 0 {
            // Any page, whatever it is called; but it has one origin.
            (pages.len() == 1, vec!["*".to_string()])
        } else {
            let entries = listed.iter().map(|o| written(o).to_uppercase()).collect();
            let known = listed.iter().any(|o| is_one(o, page));
            misspelled.when(known && !right);
            (known && right, entries)
        };
        let page = &pages[0];
        virtually(async {
            let (world, app) = service_for(&entries);
            let request_to = |method: &str, path: &str| {
                let r = Request::builder().method(method).uri(path);
                let r = r.header("content-type", "application/json");
                pages.iter().fold(r, |r, page| r.header("origin", page))
            };
            let request = |method: &str| request_to(method, asked.path);
            let before = request("OPTIONS").body(Body::empty()).unwrap();
            let (code, headers, answer) = ask_whole(&app, before).await;
            let shown = |headers: &axum::http::HeaderMap| {
                let origin = headers.get("access-control-allow-origin");
                origin.map(|o| o.to_str().unwrap().to_string())
            };
            let own = allowed.then(|| page.clone());
            ok(shown(&headers) == own, || {
                format!("allowed: {allowed}; {headers:?}")
            })?;
            let want = if allowed { 204 } else { 403 };
            ok(code == want, || format!("{code}: {answer}"))?;

            for path in ["/v1/printers", "/v2/about"] {
                let read = request_to("GET", path).body(Body::empty()).unwrap();
                let (code, headers, answer) = ask_whole(&app, read).await;
                let want = if allowed { 200 } else { 403 };
                let told = word(&answer, "reason_code") == "browser_request";
                ok(code == want && told != allowed, || {
                    format!("GET {path}: {code}: {answer}")
                })?;
                ok(shown(&headers) == own, || {
                    format!("GET {path}: allowed: {allowed}; {headers:?}")
                })?;
            }

            let body = Body::from(asked.body.to_string());
            let sent = request("POST").body(body).unwrap();
            let (code, headers, answer) = ask_whole(&app, sent).await;
            ok(shown(&headers) == own, || {
                format!("allowed: {allowed}; {headers:?}")
            })?;
            if allowed {
                accepted(asked, code, &answer)
            } else {
                refused(asked, code, &answer, &world)?;
                ok(word(&answer, "reason_text").contains(page.as_str()), || {
                    format!("{page} is not named: {answer}")
                })
            }
        })
    });
}

// ── damage ───────────────────────────────────────────────────────────────────

/// One thing wrong with a request. [`Index`] says where, of the places where it can be.
#[derive(Debug, Clone)]
enum Damage {
    /// A field that is not in the contract.
    Extra(Index),
    /// An object where there was something else, or an object with nothing right in it.
    Type(Index),
    /// A field that must be there is not.
    Missing(Index),
    /// A word that is not in the contract.
    Word(Index),
    Negative(Index),
    Long(Index),
    Deep(Index),
    /// The body ends too early.
    Cut(Index),
    /// Another body.
    Body(&'static str),
    ContentType(Option<&'static str>),
    Browser(&'static str, &'static str),
}

fn damage() -> impl Strategy<Value = Damage> {
    let at = any::<Index>;
    prop_oneof![
        4 => at().prop_map(Damage::Extra),
        5 => at().prop_map(Damage::Type),
        3 => at().prop_map(Damage::Missing),
        3 => at().prop_map(Damage::Word),
        2 => at().prop_map(Damage::Negative),
        2 => at().prop_map(Damage::Long),
        1 => at().prop_map(Damage::Deep),
        2 => at().prop_map(Damage::Cut),
        1 => select(&["", "null", "[]", "7", "\"text\"", "{}", "a=b", "\u{FEFF}{}", "{} {}"][..])
            .prop_map(Damage::Body),
        2 => select(&[
            None,
            Some("text/plain"),
            Some("application/x-www-form-urlencoded"),
            Some("application/jsonp"),
            Some("text/plain; application/json"),
        ][..]).prop_map(Damage::ContentType),
        2 => select(&[
            ("origin", "null"),
            ("origin", "http://till.example"),
            ("sec-fetch-site", "same-site"),
            ("sec-fetch-site", "cross-site"),
        ][..]).prop_map(|(name, value)| Damage::Browser(name, value)),
    ]
}

/// What must be there, by the contract.
#[rustfmt::skip]
const NEEDED: &[&str] = &[
    "schema_version", "printer", "mode", "items", "kind", "text", "left", "right", "data", "lines",
    "connection", "profile", "address", "port", "baud", "base", "method", "columns", "rows",
];

/// Whose value is one of a list of words.
#[rustfmt::skip]
const WORDS: &[&str] = &[
    "mode", "kind", "base", "cut", "qr", "align", "size", "parity", "flow", "hold", "code_page",
    "method", "barcode", "beep", "density_command", "image", "stored_logo",
    "status",
];

/// The places of `body`, as JSON pointers, whose last name and value are as `wanted` says; the body
/// itself is one with an empty name.
fn places(body: &Value, wanted: impl Fn(&str, &Value) -> bool) -> Vec<String> {
    let mut found = Vec::new();
    let mut left = vec![(String::new(), body)];
    while let Some((at, value)) = left.pop() {
        if wanted(name_of(&at), value) {
            found.push(at.clone());
        }
        match value {
            Value::Object(o) => left.extend(o.iter().map(|(k, v)| (format!("{at}/{k}"), v))),
            Value::Array(a) => {
                left.extend(a.iter().enumerate().map(|(i, v)| (format!("{at}/{i}"), v)));
            }
            _ => {}
        }
    }
    found.sort();
    found
}

/// The last name of a pointer.
fn name_of(at: &str) -> &str {
    at.rsplit('/').next().unwrap_or_default()
}

/// The request as it is sent, and what the refusal must name.
struct Damaged {
    body: String,
    content_type: Option<&'static str>,
    header: Option<(&'static str, &'static str)>,
    names: Option<String>,
}

fn damaged(asked: &Asked, damage: &Damage) -> Damaged {
    let mut body = asked.body.clone();
    // Put `value` at one of the places; the name of the place.
    let put = |body: &mut Value, at: &Index, wanted: &dyn Fn(&str, &Value) -> bool, value| {
        let places = places(body, wanted);
        let place = at.get(&places);
        *body.pointer_mut(place).unwrap() = value;
        name_of(place).to_string()
    };
    let second = asked.schema() == 2;
    let mut sent = Damaged {
        body: String::new(),
        content_type: Some("application/json"),
        header: None,
        names: None,
    };
    let mut text = None;
    match damage {
        Damage::Extra(at) => {
            let places = places(&body, |_, v| v.is_object());
            let place: &String = at.get(&places);
            body.pointer_mut(place).unwrap()["zz_extra"] = json!(null);
            sent.names = Some("zz_extra".into());
        }
        Damage::Type(at) => {
            let inside = |name: &str, _: &Value| !name.is_empty();
            let name = put(&mut body, at, &inside, json!({"zz": true}));
            // Version 1 says what is wrong, not where in the item or the printer it is.
            sent.names = second.then_some(name);
        }
        Damage::Missing(at) => {
            // The `text` of a bar code need not be there.
            let of_a_barcode = |v: &Value| *v == "below" || *v == "none";
            let places = places(&body, |name, v| NEEDED.contains(&name) && !of_a_barcode(v));
            let (inside, name) = at.get(&places).rsplit_once('/').unwrap();
            let object = body.pointer_mut(inside).unwrap().as_object_mut();
            object.unwrap().remove(name);
            sent.names = Some(name.to_string());
        }
        Damage::Word(at) => {
            let wanted = |name: &str, v: &Value| WORDS.contains(&name) && v.is_string();
            put(&mut body, at, &wanted, json!("zz_wrong"));
            sent.names = Some("zz_wrong".into());
        }
        Damage::Negative(at) => {
            // The one number that may be below zero.
            let wanted = |name: &str, v: &Value| v.is_u64() && name != "density";
            let name = put(&mut body, at, &wanted, json!(-1));
            sent.names = second.then_some(name);
        }
        Damage::Long(at) => {
            if body["mode"].is_string() {
                body["job_id"] = json!("order-1");
            }
            let held = ["job_id", "address", "port", "code_page", "mode", "kind"];
            let wanted = |name: &str, _: &Value| held.contains(&name);
            let name = put(&mut body, at, &wanted, json!("й".repeat(5000)));
            sent.names = second.then_some(name);
        }
        Damage::Deep(at) => {
            let deep = (0..200).fold(json!(1), |inner, _| json!([inner]));
            put(&mut body, at, &|_, _| true, deep);
        }
        Damage::Cut(at) => {
            let whole = body.to_string();
            let ends: Vec<usize> = whole.char_indices().map(|(i, _)| i).collect();
            text = Some(whole[..*at.get(&ends)].to_string());
        }
        Damage::Body(other) => text = Some(other.to_string()),
        Damage::ContentType(kind) => {
            sent.content_type = *kind;
            sent.names = Some("Content-Type".into());
        }
        Damage::Browser(name, value) => sent.header = Some((name, value)),
    }
    sent.body = text.unwrap_or_else(|| body.to_string());
    sent
}

/// That it was refused as the contract says, and that nothing came of it.
fn refused(asked: &Asked, code: u16, answer: &Value, world: &World) -> Verdict {
    let known = match asked.schema() {
        1 => print_contract::reason::ALL,
        _ => v2::reason::ALL,
    };
    ok((400..500).contains(&code), || format!("{code}: {answer}"))?;
    ok(known.contains(&word(answer, "reason_code")), || {
        format!("no reason of the contract: {answer}")
    })?;
    ok(!word(answer, "reason_text").is_empty(), || {
        format!("no words: {answer}")
    })?;
    ok(answer["schema_version"] == asked.schema(), || {
        format!("an answer of another version: {answer}")
    })?;
    let as_a_job = word(answer, "outcome") == "refused" && !word(answer, "job_id").is_empty();
    ok(as_a_job == asked.is_a_job(), || {
        format!("not the answer of this route: {answer}")
    })?;
    // `front` is made at the start.
    let quiet = world.attempts().is_empty() && world.looks().is_empty() && world.made().len() == 1;
    ok(quiet, || format!("a printer heard of it: {answer}"))
}

#[test]
fn a_damaged_request_is_refused_and_no_printer_hears_of_it() {
    check(seeds!("damaged"), (asked(), damage()), |(asked, damage)| {
        virtually(async {
            let (world, app) = service();
            let sent = damaged(asked, damage);
            let mut request = Request::post(asked.path);
            if let Some(kind) = sent.content_type {
                request = request.header("content-type", kind);
            }
            if let Some((name, value)) = sent.header {
                request = request.header(name, value);
            }
            let request = request.body(Body::from(sent.body)).unwrap();
            let (code, answer) = ask(&app, request).await;
            let first = asked.schema() == 1;
            // A type that a form can send, which version 1 takes for a web page's.
            let of_a_form = |kind: &str| kind.starts_with("text/") || kind.ends_with("urlencoded");
            let form = first && sent.content_type.is_some_and(of_a_form);
            // It takes a body of any other, as it always did.
            if matches!(damage, Damage::ContentType(_)) && first && !form {
                accepted(asked, code, &answer)
            } else {
                refused(asked, code, &answer, &world)?;
                let browser = sent.header.is_some() || form;
                let is_browser = code == 403 && word(&answer, "reason_code") == "browser_request";
                ok(browser == is_browser, || format!("{code}: {answer}"))?;
                let text = word(&answer, "reason_text");
                ok(sent.names.iter().all(|n| text.contains(n.as_str())), || {
                    format!("{:?} is not named: {answer}", sent.names)
                })
            }
        })
    });
}

/// One number outside its bounds, or a number of parts that is.
#[derive(Debug, Clone)]
enum Outside {
    /// An item, and what the refusal must name.
    Item(Value, &'static str),
    /// A profile's density, and the command it is for.
    Density(&'static str, i32),
    /// A profile's `print_area_dots`; 0 is not outside.
    PrintArea(i32),
}

/// The names they are counted under.
const OUTSIDE: [&str; 7] = [
    "print_area_dots",
    "text.width or text.height",
    "barcode.height",
    "logo.number",
    "table.columns",
    "table.rows",
    "density",
];

impl Outside {
    fn name(&self) -> &'static str {
        match self {
            Outside::Item(_, name) => name,
            Outside::Density(..) => "density",
            Outside::PrintArea(_) => "print_area_dots",
        }
    }
}

fn outside() -> impl Strategy<Value = Outside> {
    let table = |columns: usize, cells: usize| {
        json!({
            "kind": "table",
            "columns": vec![json!({"share": 1}); columns],
            "rows": [vec![json!({"text": "x"}); cells]],
        })
    };
    let scale = (any::<bool>(), prop_oneof![Just(0), Just(9), 9..=255i32]);
    let scale = scale.prop_map(|(wide, n): (bool, i32)| {
        let (field, name) = match wide {
            true => ("width", "text.width"),
            false => ("height", "text.height"),
        };
        let mut item = json!({"kind": "text", "text": "x"});
        item[field] = json!(n);
        Outside::Item(item, name)
    });
    let height = prop_oneof![Just(15), 0..=15, Just(256), 256..=1000].prop_map(|n: i32| {
        let item = json!({"kind": "barcode", "data": "12", "height": n});
        Outside::Item(item, "barcode.height")
    });
    let number = prop_oneof![Just(0), Just(256), 256..=1000].prop_map(|n: i32| {
        let item = json!({"kind": "logo", "number": n});
        Outside::Item(item, "logo.number")
    });
    let columns = prop_oneof![Just(0usize), Just(9), 9..=20usize]
        .prop_map(move |n| Outside::Item(table(n, n), "table.columns"));
    let cells = (1..=8usize, any::<bool>()).prop_map(move |(n, more)| {
        let cells = if more { n + 1 } else { n - 1 };
        Outside::Item(table(n, cells), "table.rows")
    });
    let density = prop_oneof![
        prop_oneof![Just(-7), Just(9), -300..=-7i32, 9..=300i32].prop_map(|n| ("gs_paren_k", n)),
        prop_oneof![Just(-1), Just(256), -300..=-1i32, 256..=600i32].prop_map(|n| ("dc2_hash", n)),
    ];
    let density = density.prop_map(|(command, n)| Outside::Density(command, n));
    let area = prop_oneof![1..=199i32, Just(199), Just(1201), 1201..=9999i32];
    let area = area.prop_map(Outside::PrintArea);
    prop_oneof![scale, height, number, columns, cells, density, area]
}

#[test]
fn a_number_outside_its_bounds_is_refused_and_no_printer_hears_of_it() {
    let tallies = OUTSIDE.map(|name| Tally::of(name, 32));
    let cases = (job_2(), outside(), any::<Index>());
    check_met(seeds!("outside"), cases, &tallies.each_ref(), |case| {
        let (job, outside, at) = case;
        let (path, mut body) = job.clone();
        let items = body["items"].as_array_mut().unwrap();
        let (code, index) = match outside {
            Outside::Item(item, _) => {
                let index = at.index(items.len() + 1);
                items.insert(index, item.clone());
                ("bad_request", Some(index))
            }
            Outside::Density(command, n) => {
                let profile = &mut body["printer"]["profile"];
                profile["density_command"] = json!(command);
                profile["density"] = json!(n);
                ("bad_printer", None)
            }
            Outside::PrintArea(n) => {
                body["printer"]["profile"]["print_area_dots"] = json!(n);
                ("bad_printer", None)
            }
        };
        for (tally, name) in tallies.iter().zip(OUTSIDE) {
            tally.when(name.contains(outside.name()));
        }
        let asked = Asked { path, body };
        virtually(async {
            let (world, app) = service();
            let (status, answer) = post(&app, asked.path, asked.body.to_string()).await;
            refused(&asked, status, &answer, &world)?;
            let text = word(&answer, "reason_text");
            // A preview's refusal has the item in its words only.
            let told = answer["item_index"].as_u64().map(|i| i as usize);
            let place = index.is_none_or(|i| text.starts_with(&format!("item {i}: ")));
            let right = place && (told == index || !asked.is_a_job());
            let named = text.contains(outside.name());
            ok(
                right && named && word(&answer, "reason_code") == code,
                || format!("{status}: {answer}, not {code} for item {index:?}"),
            )
        })
    });
}

/// Bytes of a body are changed; what it says then may still be a request.
#[test]
fn a_body_of_any_bytes_is_answered() {
    let changes = proptest::collection::vec((any::<Index>(), any::<u8>()), 1..4);
    check(seeds!("bytes"), (asked(), changes), |(asked, changes)| {
        let mut body = asked.body.to_string().into_bytes();
        for (at, byte) in changes {
            let at = at.index(body.len());
            body[at] = *byte;
        }
        virtually(async {
            let (_world, app) = service();
            let (code, answer) = post(&app, asked.path, body).await;
            ok(code < 500 && answer.is_object(), || {
                format!("{code}: {answer}")
            })
        })
    });
}

/// The longest body there may be, and one byte more.
#[test]
fn the_limit_of_a_body_is_the_one_the_docs_name() {
    assert_eq!(api::MAX_BODY_BYTES, 2 * 1024 * 1024);
    #[rustfmt::skip]
    let bodies = [
        ("/v1/print", json!({"schema_version": 1, "printer": "front", "mode": "queue",
            "items": [{"kind": "cut"}]})),
        ("/v2/print", json!({"schema_version": 2, "mode": "queue", "items": [{"kind": "cut"}],
            "printer": {"connection": {"kind": "tcp", "address": "192.0.2.9:9100"},
                "profile": {"base": "80mm"}}})),
    ];
    for (path, body) in bodies {
        virtually(async {
            let (_world, app) = service();
            let mut body = body.to_string();
            body += &" ".repeat(api::MAX_BODY_BYTES - body.len());
            assert_eq!(post(&app, path, body.clone()).await.0, 200, "{path}");
            let (code, answer) = post(&app, path, body + " ").await;
            assert_eq!(code, 400, "{path}: {answer}");
            assert_eq!(answer["reason_code"], "bad_request", "{path}: {answer}");
        });
    }
}

/// A route's query is its only field, `wait_ms`.
#[test]
fn a_damaged_query_is_refused() {
    #[rustfmt::skip]
    let waits = [
        "wait_ms=x", "wait_ms=-1", "wait_ms=", "wait_ms", "wait_ms=1.5", "zz=1",
        "wait_ms=1&wait_ms=2", "wait_ms=99999999999999999999", "wait_ms=1&zz=1", "%FF=1",
    ];
    let paths = [
        "/v1/printers/front/status",
        "/v1/system/printers",
        "/v2/system/printers",
        "/v2/system/serial",
        "/v2/system/usb",
        "/v1/printers/front/test",
    ];
    virtually(async {
        let (world, app) = service();
        for wait in waits {
            for path in paths {
                let route = format!("{path}?{wait}");
                let (code, answer) = if path.ends_with("test") {
                    post(&app, &route, "").await
                } else {
                    get(&app, &route).await
                };
                assert_eq!(code, 400, "{route}: {answer}");
                assert_eq!(answer["reason_code"], "bad_request", "{route}: {answer}");
            }
        }
        assert!(world.attempts().is_empty() && world.looks().is_empty());
    });
}

/// Every other name than the settings' is unknown, whatever is in it.
#[test]
fn a_name_of_any_bytes_is_answered() {
    let name = proptest::collection::vec(any::<u8>(), 1..12);
    check(seeds!("names"), name, |name| {
        let name: String = name.iter().map(|b| format!("%{b:02X}")).collect();
        virtually(async {
            let (_world, app) = service();
            let looked = get(&app, &format!("/v1/printers/{name}/status")).await;
            let tested = post(&app, &format!("/v1/printers/{name}/test"), "").await;
            for (code, answer) in [looked, tested] {
                ok((400..500).contains(&code), || format!("{code}: {answer}"))?;
            }
            Ok(())
        })
    });
}

// ── the types ────────────────────────────────────────────────────────────────

/// `value` written and read again.
pub fn survives<T>(value: &T) -> Verdict
where
    T: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug,
{
    let text = serde_json::to_string(value).map_err(|e| e.to_string())?;
    let read: T = serde_json::from_str(&text).map_err(|e| format!("{e}: {text}"))?;
    ok(read == *value, || format!("{read:?} instead of {value:?}"))
}

/// Every kind of connection, with any words in it.
fn connection() -> impl Strategy<Value = Connection> {
    let words = any::<String>;
    let mm = || of((0..=100u8).prop_map(|n| f64::from(n) / 10.0));
    prop_oneof![
        words().prop_map(|address| Connection::Tcp(Tcp { address })),
        words().prop_map(|printer| Connection::WindowsRaw(v2::WindowsRaw { printer })),
        (words(), of(words()), mm(), mm()).prop_map(
            |(printer, font, margin_left_mm, margin_right_mm)| {
                Connection::WindowsDriver(v2::WindowsDriver {
                    printer,
                    font,
                    margin_left_mm,
                    margin_right_mm,
                })
            }
        ),
        serial().prop_map(Connection::Serial),
        (any::<[u16; 2]>(), of(words()), of(words()), of(hold())).prop_map(
            |([vendor_id, product_id], serial, port_path, hold)| {
                Connection::Usb(v2::Usb {
                    vendor_id,
                    product_id,
                    serial,
                    port_path,
                    hold,
                })
            }
        ),
        words().prop_map(|dir| Connection::File(v2::File { dir })),
    ]
}

#[test]
fn every_request_reads_back_as_it_was_written() {
    let printers = (connection(), profile_2(), printer_1());
    let heads = (
        mode(),
        of(any::<u64>()),
        of(any::<String>()),
        any::<String>(),
    );
    let jobs = (items(), items_2(), any::<bool>());
    let requests = (printers, heads, jobs);
    check(seeds!("types"), requests, |(printers, heads, jobs)| {
        let (connection, profile, named) = printers.clone();
        let (mode, wait_ms, job_id, data) = heads.clone();
        let (items, items_2, beep) = jobs.clone();
        survives(&v2::RawRequest {
            schema_version: 2,
            connection: connection.clone(),
            mode,
            wait_ms,
            job_id: job_id.clone(),
            data,
        })?;
        let printer = Printer {
            connection,
            profile,
        };
        survives(&v2::LookRequest {
            schema_version: 2,
            printer: printer.clone(),
            wait_ms,
        })?;
        survives(&v2::PrintRequest {
            schema_version: 2,
            printer,
            mode,
            wait_ms,
            job_id: job_id.clone(),
            beep,
            items: items_2,
        })?;
        survives(&PrintRequest {
            schema_version: 1,
            printer: named,
            mode,
            wait_ms,
            job_id,
            items,
        })
    });
}

// ── the settings file ────────────────────────────────────────────────────────

/// A settings file: its own keys, and its `[[printer]]` entries.
#[derive(Debug, Clone)]
pub struct File {
    pub top: toml::Table,
    pub printers: Vec<toml::Table>,
}

impl File {
    pub fn text(&self) -> String {
        let mut whole = self.top.clone();
        if !self.printers.is_empty() {
            whole.insert("printer".into(), self.printers.clone().into());
        }
        whole.to_string()
    }
}

/// A settings file nothing is wrong with, as a Windows build reads it.
pub fn settings() -> impl Strategy<Value = File> {
    let ms = || 1..=600_000i64;
    let numbers = (
        of(ms()),
        of(1..=10_000i64),
        of(ms()),
        of(0..=600_000i64),
        of(10..=86_400i64),
        of(1..=1024i64),
        of(ms()),
        of(0..=60_000i64),
        of(1_048_576..=1_073_741_824i64),
    );
    let flag = || of(any::<bool>());
    let flags = (flag(), flag(), flag(), flag(), flag());
    let level = of(select(&["error", "warn", "info", "debug", "trace"][..]));
    let listen = of(select(&["127.0.0.1:9120", "0.0.0.0:0", "[::1]:80"][..]));
    let log_file = of("[a-z]{1,8}\\.log");
    let printers = proptest::collection::vec(entry(), 0..4);
    let label_printers = proptest::collection::vec(label_entry(), 0..3);
    let words = (level, listen, log_file);
    (numbers, flags, words, printers, label_printers).prop_map(
        |(numbers, flags, (level, listen, log_file), printers, label_printers)| {
            let mut t = toml::Table::new();
            let mut set = |key: &str, value: Option<toml::Value>| {
                if let Some(value) = value {
                    t.insert(key.into(), value);
                }
            };
            set("max_wait_ms", numbers.0.map(Into::into));
            set("queue_len", numbers.1.map(Into::into));
            set("write_timeout_ms", numbers.2.map(Into::into));
            set("stop_grace_ms", numbers.3.map(Into::into));
            set("idle_printer_secs", numbers.4.map(Into::into));
            set("max_described_printers", numbers.5.map(Into::into));
            set("font_write_timeout_ms", numbers.6.map(Into::into));
            set("label_time_ms", numbers.7.map(Into::into));
            set("max_queued_bytes", numbers.8.map(Into::into));
            set("allow_local_described_printers", flags.4.map(Into::into));
            set("allow_inline_printer", flags.0.map(Into::into));
            set("allow_described_printer", flags.1.map(Into::into));
            set("allow_file_connection", flags.2.map(Into::into));
            set("allow_raw", flags.3.map(Into::into));
            let origins = flags.2.map(|_| vec!["https://till.example"].into());
            set("allowed_origins", origins);
            set("log_level", level.map(Into::into));
            set("listen", listen.map(Into::into));
            let fonts = log_file.as_ref().map(|_| "/fonts");
            set("fonts_dir", fonts.map(Into::into));
            set("log_file", log_file.map(Into::into));
            if !label_printers.is_empty() {
                let mut named = label_printers;
                for (i, p) in named.iter_mut().enumerate() {
                    p.insert("name".into(), format!("label-printer-{i}").into());
                }
                set("label_printer", Some(named.into()));
            }
            let mut printers = printers;
            for (i, p) in printers.iter_mut().enumerate() {
                p.insert("name".into(), format!("printer-{i}").into());
            }
            File { top: t, printers }
        },
    )
}

/// A `[[printer]]` entry without its name.
fn entry() -> impl Strategy<Value = toml::Table> {
    let place = prop_oneof![
        3 => address().prop_map(|a| ("escpos_tcp", "address", a)),
        1 => "/[a-z]{1,9}".prop_map(|d| ("file", "dir", d)),
        1 => "[A-Z]{1,9}-80".prop_map(|p| ("windows_raw", "printer", p)),
        2 => "[A-Z]{1,9}-80".prop_map(|p| ("windows_driver", "printer", p)),
    ];
    (place, profile(), of(0..=10i64), of(Just("Consolas"))).prop_map(
        |((method, key, value), p, margin, font)| {
            let mut t = toml::Table::new();
            t.insert("method".into(), method.into());
            t.insert(key.into(), value.into());
            let drawn = method == "windows_driver";
            for (key, value) in serde_json::to_value(p).unwrap().as_object().unwrap() {
                let of_a_driver = ["base", "chars_per_line"].contains(&key.as_str());
                let of_version_2 = [
                    "qr_size",
                    "feed_before",
                    "feed_after",
                    "cut_after",
                    "unencodable",
                ];
                if (!drawn || of_a_driver) && !of_version_2.contains(&key.as_str()) {
                    t.insert(key.clone(), toml::Value::try_from(value).unwrap());
                }
            }
            if let Some(mm) = margin.filter(|_| drawn) {
                t.insert("margin_left_mm".into(), mm.into());
            }
            if let Some(font) = font.filter(|_| drawn) {
                t.insert("font".into(), font.into());
            }
            t
        },
    )
}

/// A `[[label_printer]]` entry without its name.
fn label_entry() -> impl Strategy<Value = toml::Table> {
    let connection = prop_oneof![
        address().prop_map(|a| format!("{{ kind = \"tcp\", address = {a:?} }}")),
        "/[a-z]{1,9}".prop_map(|d| format!("{{ kind = \"file\", dir = {d:?} }}")),
        "[A-Z]{1,9}".prop_map(|p| format!("{{ kind = \"windows_raw\", printer = {p:?} }}")),
        Just("{ kind = \"serial\", port = \"COM3\", baud = 9600 }".to_string()),
        Just("{ kind = \"usb\", vendor_id = 1, product_id = 2 }".to_string()),
    ];
    let profile = select(
        &[
            "{ language = \"tspl\" }",
            "{ language = \"tspl\", dpi = 300, code_page = \"cp866\", density = 15 }",
            "{ language = \"zpl\", speed = 14, unencodable = \"refuse\" }",
        ][..],
    );
    let stock = select(
        &[
            "",
            "width_mm = 58\nheight_mm = 40.5\ngap_mm = 0",
            "width_mm = 300\nmedia = \"continuous\"\ndirection = 0",
            "after_print = \"cut\"\ncut_every = 999\noffset_x_mm = -20\noffset_y_mm = 20",
            "after_print = \"peel\"\nmedia = \"black_mark\"\nprint_mode = \"direct_thermal\"",
        ][..],
    );
    (connection, profile, stock).prop_map(|(connection, profile, stock)| {
        let entry = format!("connection = {connection}\nlabel_profile = {profile}\n{stock}");
        toml::from_str(&entry).unwrap()
    })
}

fn read(text: &str) -> Result<Settings, String> {
    Settings::from_toml_on(text, Platform::Windows).map_err(|e| e.to_string())
}

/// One thing wrong with a settings file.
#[derive(Debug, Clone)]
enum Wrong {
    /// A value of another type, in any of the tables.
    Type(Index, Index),
    /// A number outside the key's bounds.
    Number(&'static str, i64),
    /// A word that is not one of those there are.
    Word(&'static str),
    /// The same for a printer's key.
    PrinterWord(Index, &'static str),
    PrinterNumber(Index, &'static str, i64),
    /// A key a printer must have is not there.
    Missing(Index, Index),
    /// Two printers of one name.
    Twice(Index),
    /// A value of another type in a label printer.
    LabelType(Index),
}

fn wrong() -> impl Strategy<Value = Wrong> {
    let at = any::<Index>;
    prop_oneof![
        3 => (at(), at()).prop_map(|(table, key)| Wrong::Type(table, key)),
        3 => select(&[
            ("max_wait_ms", 0), ("max_wait_ms", 600_001), ("max_wait_ms", -1),
            ("write_timeout_ms", 0), ("stop_grace_ms", 600_001), ("queue_len", 0),
            ("queue_len", 10_001), ("idle_printer_secs", 9), ("idle_printer_secs", 86_401),
            ("max_described_printers", 0), ("max_described_printers", 1025),
            ("font_write_timeout_ms", 0), ("font_write_timeout_ms", 600_001),
            ("label_time_ms", 60_001), ("label_time_ms", -1),
            ("max_queued_bytes", 1_048_575), ("max_queued_bytes", 1_073_741_825),
        ][..]).prop_map(|(key, n)| Wrong::Number(key, n)),
        1 => select(&["listen", "log_level", "allowed_origins"][..]).prop_map(Wrong::Word),
        3 => (at(), select(&["method", "base", "cut", "qr", "code_page"][..]))
            .prop_map(|(printer, key)| Wrong::PrinterWord(printer, key)),
        2 => (at(), select(&[
            ("chars_per_line", 15), ("chars_per_line", 129), ("chars_per_line", 70_000),
            ("code_page_number", 256), ("margin_left_mm", 11), ("margin_right_mm", -1),
        ][..]))
            .prop_map(|(printer, (key, n))| Wrong::PrinterNumber(printer, key, n)),
        2 => (at(), at()).prop_map(|(printer, key)| Wrong::Missing(printer, key)),
        1 => at().prop_map(Wrong::Twice),
        2 => at().prop_map(Wrong::LabelType),
    ]
}

/// The settings with `wrong` in them, and the words the refusal must have.
fn with_wrong(file: &File, wrong: &Wrong) -> (String, Vec<String>) {
    let mut file = file.clone();
    // A printer to be wrong, if there is none.
    if file.printers.is_empty() {
        let one = "name = \"one\"\nmethod = \"escpos_tcp\"\naddress = \"a:1\"\nbase = \"80mm\"";
        file.printers.push(toml::from_str(one).unwrap());
    }
    let n = file.printers.len();
    let entry = |i: usize| format!("printer #{}", i + 1);
    let names = match wrong {
        Wrong::Type(table, key) => {
            let i = table.index(n + 1);
            let (t, mut names) = match file.printers.get_mut(i) {
                Some(p) => (p, vec![entry(i)]),
                None => {
                    file.top.entry("queue_len").or_insert(5.into());
                    (&mut file.top, Vec::new())
                }
            };
            let keys: Vec<String> = t.keys().cloned().collect();
            let key = key.get(&keys);
            t.insert(key.clone(), toml::Value::Array(vec![true.into()]));
            names.push(key.clone());
            names
        }
        Wrong::Number(key, n) => {
            file.top.insert(key.to_string(), (*n).into());
            vec![key.to_string()]
        }
        Wrong::Word(key) => {
            file.top.insert(key.to_string(), "zz_wrong".into());
            vec![key.to_string()]
        }
        Wrong::PrinterWord(at, key) => {
            let i = at.index(n);
            file.printers[i].insert(key.to_string(), "zz_wrong".into());
            vec![entry(i), key.to_string()]
        }
        Wrong::PrinterNumber(at, key, value) => {
            let i = at.index(n);
            file.printers[i].insert(key.to_string(), (*value).into());
            vec![entry(i), key.to_string()]
        }
        Wrong::Missing(at, key) => {
            let i = at.index(n);
            let p = &mut file.printers[i];
            let needed = ["name", "method", "base", "address", "dir", "printer"];
            let there: Vec<&str> = needed.into_iter().filter(|k| p.contains_key(*k)).collect();
            let key = key.get(&there);
            p.remove(*key);
            vec![entry(i), key.to_string()]
        }
        Wrong::Twice(at) => {
            let mut again = at.get(&file.printers).clone();
            let name = again["name"].as_str().unwrap().to_string();
            // One name whatever its letters' case.
            again.insert("name".into(), name.to_uppercase().into());
            file.printers.push(again);
            vec![entry(n), name.to_uppercase()]
        }
        Wrong::LabelType(key) => {
            let one = "name = \"last\"\nconnection = { kind = \"tcp\", address = \"a:1\" }\n\
                       label_profile = { language = \"tspl\" }\nwidth_mm = 58\ncut = \"full\"\n\
                       after_print = \"cut\"\ncut_every = 2\ndirection = 1\nmedia = \"gap\"";
            let mut one: toml::Table = toml::from_str(one).unwrap();
            let keys: Vec<String> = one.keys().cloned().collect();
            let key = key.get(&keys);
            one.insert(key.clone(), toml::Value::Array(vec![true.into()]));
            let none = toml::Value::Array(Vec::new());
            let all = file.top.entry("label_printer").or_insert(none);
            let all = all.as_array_mut().unwrap();
            all.push(one.into());
            vec![format!("label_printer #{}", all.len()), key.clone()]
        }
    };
    (file.text(), names)
}

#[test]
fn wrong_settings_are_refused_by_the_name_of_the_key() {
    let cases = (settings(), wrong());
    check(seeds!("settings"), cases, |(file, wrong)| {
        read(&file.text()).map(|_| ())?;
        let (text, names) = with_wrong(file, wrong);
        match read(&text) {
            Ok(_) => Err(format!("accepted:\n{text}")),
            Err(e) => ok(names.iter().all(|n| e.contains(n.as_str())), || {
                format!("{names:?} not named: {e}")
            }),
        }
    });
}

/// Characters of a settings file are changed: it is accepted or refused in words.
#[test]
fn settings_of_any_text_are_read_or_refused() {
    const ODD: &[char] = &['"', '\n', '[', ']', '=', '#', '\\', '\0', '9', '-'];
    let to = prop_oneof![select(ODD), any::<char>()];
    let changes = proptest::collection::vec((any::<Index>(), to), 1..5);
    check(seeds!("text"), (settings(), changes), |(file, changes)| {
        let mut text: Vec<char> = file.text().chars().collect();
        // An empty file has nothing to change.
        text.push('\n');
        for (at, c) in changes {
            let at = at.index(text.len());
            text[at] = *c;
        }
        match read(&String::from_iter(text)) {
            Ok(_) => Ok(()),
            Err(e) => ok(!e.is_empty(), || "refused without a word".to_string()),
        }
    });
}
