//! Keeps `docs/integration/external-register-contract.md` — the page an external register program
//! is written from — true: its example requests are the files of `fixtures/contract/`, posted
//! here through the real ingress router over the console stand (the one production write path,
//! real migrated databases, a stub tax service that accepts everything; nothing contacts a real
//! server), and its example answers, refusal codes and HTTP statuses are compared with what comes
//! back. All values are synthetic.
//!
//! How the page is read:
//! - `<!-- request: NAME -->` before a ```json block — that block is `NAME.request.json`;
//! - `<!-- answer: WHAT STATUS -->` before a ```json block — the answer to `WHAT`;
//! - the rows of section 7 whose first cell holds codes in backticks and the second a status;
//! - the rows of section 8's table: the first cell holds an answer (a status, and a code where the
//!   row is one code's), the last one the rule in bold — nothing, the same key, a new key, a person;
//! - `refusal-some-code.request.json` is answered with the code `SOME_CODE`.

mod admin_ui_common;
mod common;
mod console_stand;

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use console_stand::*;
use prro::config::IngressCfg;
use prro::db::models::enums::Protocol;
use prro::db::models::ids::DriverId;
use prro::runtime::ingress::handler::http_status_for_error_code;
use prro::runtime::ingress::server::{
    router_accepting, unprovisioned_router, IngressState, MAX_BODY_BYTES,
};
use serde_json::{json, Value};
use tower::ServiceExt;

/// The source name of the page's examples.
const SOURCE: &str = "my-pos";

/// The example day: every ordinary fixture, in the order it is posted.
const DAY: [&str; 13] = [
    "shift-open",
    "service-in",
    "sale-cash",
    "sale-card",
    "sale-mixed",
    "return",
    "service-out",
    "rounding-to-10",
    "rounding-to-50",
    "rounding-cash-and-card",
    "rounding-return",
    "x-report",
    "z-report",
];

/// Refusal fixtures that need the shift closed; every other one is posted into the open shift.
const REFUSED_WITHOUT_SHIFT: [&str; 2] = [
    "refusal-no-open-shift",
    "refusal-shift-open-missing-cashier",
];

/// Codes the page states whose status does not come from `http_status_for_error_code`: the
/// server's own answers (`server.rs`, `fronts.rs`).
const OUTSIDE_THE_MAP: [(&str, u16); 7] = [
    ("FN_NOT_PROVISIONED", 503),
    ("GATEWAY_STARTING", 503),
    ("GATEWAY_UPDATING", 503),
    ("BAD_SELECTOR", 400),
    ("BAD_WIDTH", 400),
    ("DOCUMENT_NOT_FOUND", 404),
    ("DOCUMENT_NOT_ISSUED", 409),
];

/// Codes the gateway's source names and the page leaves out, with the reason.
const LEFT_OUT: [(&str, &str); 16] = [
    ("NOT_IMPLEMENTED", "only the write path stub of tests"),
    (
        "Z_SURFACE_NOT_READY",
        "the Z surface is ready: a compile-time constant",
    ),
    (
        "READ_ONLY_COMMAND",
        "the only read-only command, X_REPORT, is answered before it",
    ),
    (
        "UNSUPPORTED_COMMAND_TYPE",
        "UNSUPPORTED_COMMAND answers first",
    ),
    ("OFFLINE_SHIFT_CLOSE_NOT_SUPPORTED", "no producer"),
    ("Z_REPORT_BACKLOG_DRAIN_PENDING", "no producer"),
    ("SHIFT_OPEN_NOT_SUPPORTED", "no producer"),
    (
        "OFFLINE_REFUSED",
        "no producer: the precise codes replaced it",
    ),
    (
        "NOT_SIGNABLE",
        "a command that is not signed never reaches the converter",
    ),
    (
        "MISSING_DRIVER_ID",
        "stamped by the listener on every request",
    ),
    (
        "MISSING_BUSINESS_TS",
        "stamped by the gateway on every request",
    ),
    ("MISSING_TOTAL_FOR_SALE", "`totals` is required"),
    ("UNSUPPORTED_OPERATION", "UNSUPPORTED_COMMAND answers first"),
    (
        "Z_CLASS_REQUIRES_AGGREGATION",
        "the dispatcher sends a Z to its own builder",
    ),
    ("PAYLOAD_HASH_MISMATCH", "a damaged database row"),
    ("INVALID_IDENTITY", "INVALID_CASHIER_ID answers first"),
];

/// Fields whose values differ from run to run: compared by JSON type (and, a list, by length).
const VOLATILE: [&str; 12] = [
    "request_id",
    "document_id",
    "fiscal_id",
    "fiscal_ts",
    "issued_at",
    "doc_hash",
    "check_link",
    "report_xml",
    "current_shift_id",
    "last_server_fiscal_no",
    "key_valid_to",
    "lines",
];

// ── the page and the fixtures ───────────────────────────────────────────────

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn page() -> String {
    let path = root().join("../../docs/integration/external-register-contract.md");
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// Every `fixtures/contract/<name>.request.json`: name → text.
fn fixtures() -> BTreeMap<String, String> {
    let dir = root().join("tests/fixtures/contract");
    std::fs::read_dir(&dir)
        .expect("fixtures/contract")
        .map(|entry| {
            let path = entry.expect("entry").path();
            let file = path.file_name().unwrap().to_str().unwrap().to_string();
            let name = file
                .strip_suffix(".request.json")
                .unwrap_or_else(|| panic!("not a request fixture: {file}"));
            (
                name.to_string(),
                std::fs::read_to_string(&path).expect("fixture"),
            )
        })
        .collect()
}

fn fixture(name: &str) -> String {
    fixtures()
        .remove(name)
        .unwrap_or_else(|| panic!("no fixture {name}"))
}

/// A ```json block of the page and the comment right before it.
struct Block {
    /// `request: NAME` / `answer: WHAT STATUS`; empty when the block has none.
    marker: String,
    text: String,
}

fn blocks(page: &str) -> Vec<Block> {
    let mut out = Vec::new();
    let mut marker = String::new();
    let mut lines = page.lines();
    while let Some(line) = lines.next() {
        if let Some(m) = line
            .strip_prefix("<!-- ")
            .and_then(|m| m.strip_suffix(" -->"))
        {
            marker = m.to_string();
        } else if line == "```json" {
            let body: Vec<&str> = lines.by_ref().take_while(|l| *l != "```").collect();
            out.push(Block {
                marker: std::mem::take(&mut marker),
                text: body.join("\n"),
            });
        } else if !line.trim().is_empty() {
            marker.clear();
        }
    }
    out
}

/// The page's documented answer to `what`: its HTTP status and body.
fn documented(page: &str, what: &str) -> (u16, Value) {
    let prefix = format!("answer: {what} ");
    let found: Vec<(u16, Value)> = blocks(page)
        .iter()
        .filter_map(|b| {
            let status = b.marker.strip_prefix(&prefix)?.parse().ok()?;
            let body = serde_json::from_str(&b.text)
                .unwrap_or_else(|e| panic!("the answer to {what} is not JSON: {e}"));
            Some((status, body))
        })
        .collect();
    match <[(u16, Value); 1]>::try_from(found) {
        Ok([one]) => one,
        Err(v) => panic!("the page has {} answers to {what}, not one", v.len()),
    }
}

/// Section 7: code → the status its row states.
fn code_table(page: &str) -> BTreeMap<String, u16> {
    let section = page
        .split("\n## 7.")
        .nth(1)
        .and_then(|s| s.split("\n## 8.").next())
        .expect("section 7");
    let mut out = BTreeMap::new();
    for row in section.lines().filter(|l| l.starts_with("| `")) {
        let cells: Vec<&str> = row.split('|').map(str::trim).collect();
        let status: u16 = cells[2]
            .parse()
            .unwrap_or_else(|_| panic!("no status in the row {row}"));
        for code in cells[1].split('`').skip(1).step_by(2) {
            assert!(
                out.insert(code.to_string(), status).is_none(),
                "{code} stands in section 7 twice"
            );
        }
    }
    out
}

/// What section 8 tells the cash-register program to do after an answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Rule {
    Nothing,
    SameKey,
    NewKey,
    Person,
}

/// Section 8's table: an answer — its status, and its code where the row is one code's — → the rule.
struct Rules(BTreeMap<(u16, Option<String>), Rule>);

impl Rules {
    fn of(page: &str) -> Self {
        let table = page
            .split("\n### Что делать после каждого ответа\n")
            .nth(1)
            .and_then(|s| s.split("\n### ").next())
            .expect("section 8's table");
        let mut out = BTreeMap::new();
        for row in table.lines().filter(|l| l.starts_with("| `")) {
            let cells: Vec<&str> = row.split('|').map(str::trim).collect();
            let words: Vec<&str> = cells[1].split('`').skip(1).step_by(2).collect();
            let status = words[0]
                .parse()
                .unwrap_or_else(|_| panic!("no status in the row {row}"));
            let code = words[1..].iter().find(|w| w.contains('_'));
            let bold: Vec<&str> = cells[3].split("**").skip(1).step_by(2).collect();
            let rule = match bold[..] {
                ["ничего"] => Rule::Nothing,
                ["тот же ключ"] => Rule::SameKey,
                ["новый ключ"] => Rule::NewKey,
                ["человек"] => Rule::Person,
                _ => panic!("no one rule in the row {row}"),
            };
            let answer = (status, code.map(|c| c.to_string()));
            assert!(
                out.insert(answer, rule).is_none(),
                "an answer stands in section 8 twice: {row}"
            );
        }
        Self(out)
    }

    /// The rule for `status` with `code`: the code's own row, else the status's.
    fn find(&self, status: u16, code: Option<&str>) -> Option<Rule> {
        let own = code.and_then(|c| self.0.get(&(status, Some(c.to_string()))));
        own.or_else(|| self.0.get(&(status, None))).copied()
    }

    /// The rule for a real answer.
    fn after(&self, (status, body): &(u16, Value)) -> Rule {
        self.find(*status, body["error_code"].as_str())
            .unwrap_or_else(|| panic!("section 8 has no rule for {status} {body}"))
    }
}

// ── the gateway ─────────────────────────────────────────────────────────────

fn listener(s: &Stand, listener_fn: &str) -> Router {
    router_accepting(
        IngressState {
            main_pool: s.app.db().clone(),
            secure_pool: s.app.db_secure().clone(),
            listener_fn: listener_fn.to_string(),
            driver_id: DriverId::new(DRIVER).unwrap(),
            protocol: Protocol::Rest,
            write_path: s.write_path.clone(),
            key_valid_to: Some(chrono::Utc::now() + chrono::Duration::days(300)),
            registry: None,
        },
        Arc::new(IngressCfg {
            sources: vec![SOURCE.to_string()],
        }),
    )
}

async fn call(r: &Router, method: &str, uri: &str, body: String) -> (u16, String) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(Body::from(body))
        .unwrap();
    let resp = r.clone().oneshot(req).await.expect("router answers");
    let status = resp.status().as_u16();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("body");
    (status, String::from_utf8(bytes.to_vec()).expect("UTF-8"))
}

fn parsed((status, text): (u16, String)) -> (u16, Value) {
    let v = serde_json::from_str(&text).unwrap_or_else(|e| panic!("{status} {text:?}: {e}"));
    (status, v)
}

async fn post(r: &Router, body: &str) -> (u16, Value) {
    parsed(
        call(
            r,
            "POST",
            &format!("/v1/ingress/{SOURCE}"),
            body.to_string(),
        )
        .await,
    )
}

async fn get(r: &Router, uri: &str) -> (u16, Value) {
    parsed(call(r, "GET", uri, String::new()).await)
}

/// `name`'s request under another idempotency key.
fn with_key(name: &str, key: &str) -> Value {
    let mut v: Value = serde_json::from_str(&fixture(name)).expect("fixture JSON");
    v["idempotency_key"] = json!(key);
    v
}

/// Post the fixtures of `DAY` up to `last` inclusive; every one must be answered 200.
async fn day_until(r: &Router, last: &str) {
    let upto = DAY
        .iter()
        .position(|n| *n == last)
        .expect("a fixture of DAY");
    for name in &DAY[..=upto] {
        let (status, v) = post(r, &fixture(name)).await;
        assert_eq!(status, 200, "{name}: {v}");
    }
}

// ── comparing an answer with the documented one ─────────────────────────────

fn json_type(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "bool",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "list",
        Value::Object(_) => "object",
    }
}

/// Where `real` differs from the documented answer: another set of keys, another value (the
/// money among them), another type of a [`VOLATILE`] field.
fn differences(documented: &Value, real: &Value, at: &str, out: &mut Vec<String>) {
    match (documented, real) {
        (Value::Object(d), Value::Object(r)) => {
            let keys: BTreeSet<&String> = d.keys().chain(r.keys()).collect();
            for k in keys {
                let path = format!("{at}.{k}");
                match (d.get(k), r.get(k)) {
                    (Some(dv), Some(rv)) if VOLATILE.contains(&k.as_str()) => {
                        let same_length = match (dv, rv) {
                            (Value::Array(a), Value::Array(b)) => a.len() == b.len(),
                            _ => true,
                        };
                        if json_type(dv) != json_type(rv) || !same_length {
                            out.push(format!("{path}: documented {dv}, real {rv}"));
                        }
                    }
                    (Some(dv), Some(rv)) => differences(dv, rv, &path, out),
                    (Some(dv), None) => out.push(format!("{path}: documented {dv}, not answered")),
                    (None, Some(rv)) => out.push(format!("{path}: not documented, real {rv}")),
                    (None, None) => {}
                }
            }
        }
        (Value::Array(d), Value::Array(r)) if d.len() == r.len() => {
            for (i, (dv, rv)) in d.iter().zip(r).enumerate() {
                differences(dv, rv, &format!("{at}[{i}]"), out);
            }
        }
        (d, r) if d == r => {}
        (d, r) => out.push(format!("{at}: documented {d}, real {r}")),
    }
}

/// `real` against the page's answer to `what`; the whole real answer is in the report.
fn check(page: &str, what: &str, real: &(u16, Value), out: &mut Vec<String>) {
    let (status, body) = documented(page, what);
    let mut found = Vec::new();
    if status != real.0 {
        found.push(format!("status: documented {status}, real {}", real.0));
    }
    differences(&body, &real.1, "", &mut found);
    if !found.is_empty() {
        out.push(format!(
            "{what}:\n  {}\n  the whole answer: {} {}",
            found.join("\n  "),
            real.0,
            real.1
        ));
    }
}

fn none(problems: Vec<String>) {
    assert!(problems.is_empty(), "\n{}\n", problems.join("\n"));
}

// ── the page alone ──────────────────────────────────────────────────────────

/// Every fixture stands in the page word for word, and the page has no request — no ```json
/// block at all — that is neither a fixture nor an answer compared below.
#[test]
fn the_pages_requests_are_the_fixtures() {
    let page = page();
    let fixtures = fixtures();
    let mut problems = Vec::new();
    let mut shown = BTreeSet::new();
    for b in blocks(&page) {
        if let Some(name) = b.marker.strip_prefix("request: ") {
            match fixtures.get(name) {
                None => problems.push(format!("the page's request {name} is not a fixture")),
                Some(text) if text.trim_end() != b.text => problems.push(format!(
                    "the page's request {name} is not its fixture's text"
                )),
                Some(_) => {}
            }
            shown.insert(name.to_string());
        } else if !b.marker.starts_with("answer: ") {
            problems.push(format!("a JSON block without a marker:\n{}", b.text));
        } else if b.text.contains("\"command_type\"") {
            problems.push(format!("a request marked `{}`", b.marker));
        }
    }
    for name in fixtures.keys().filter(|n| !shown.contains(*n)) {
        problems.push(format!("the page does not show the fixture {name}"));
    }
    none(problems);
}

/// Every answer the page shows is compared by a test of this file.
#[test]
fn every_answer_of_the_page_is_compared() {
    let mut compared: BTreeSet<String> = DAY.iter().map(|n| n.to_string()).collect();
    compared.extend(
        [
            "service-in?print=1&width=40",
            "refusal-empty-goods",
            "GET /v1/status",
            "GET /v1/request",
            "a sale that waits for a person",
        ]
        .map(str::to_string),
    );
    let shown: BTreeSet<String> = blocks(&page())
        .iter()
        .filter_map(|b| b.marker.strip_prefix("answer: "))
        .map(|m| m.rsplit_once(' ').expect("a status").0.to_string())
        .collect();
    assert_eq!(shown, compared);
}

/// Section 7 states the status the gateway answers each code with.
#[test]
fn the_statuses_of_section_7_are_the_gateways() {
    let outside: BTreeMap<&str, u16> = OUTSIDE_THE_MAP.into_iter().collect();
    let mut problems = Vec::new();
    for (code, stated) in code_table(&page()) {
        let real = outside
            .get(code.as_str())
            .copied()
            .unwrap_or_else(|| http_status_for_error_code(&code));
        if stated != real {
            problems.push(format!(
                "{code}: the page says {stated}, the gateway {real}"
            ));
        }
    }
    none(problems);
}

/// Section 8 has a rule for every answer section 7 lists but the refusals of a wrong request or
/// address (named under its table), and states no code's status otherwise than section 7 does.
#[test]
fn section_8_has_a_rule_for_every_answer() {
    let page = page();
    let codes = code_table(&page);
    let rules = Rules::of(&page);
    let mut problems = Vec::new();
    for (code, status) in &codes {
        let wrong_request = [400, 403, 404, 409].contains(status) && code != "REQUEST_NOT_FOUND";
        if !wrong_request && rules.find(*status, Some(code)).is_none() {
            problems.push(format!("no rule for {status} {code}"));
        }
    }
    for (status, code) in rules.0.keys() {
        if let Some(code) = code {
            if codes.get(code) != Some(status) {
                problems.push(format!(
                    "{code}: section 8 says {status}, section 7 {:?}",
                    codes.get(code)
                ));
            }
        }
    }
    none(problems);
}

/// The words in quotes on the source lines `keep` picks that look like a machine code.
fn codes_in(source: &str, keep: impl Fn(&str) -> bool) -> BTreeSet<String> {
    source
        .lines()
        .filter(|l| !l.trim_start().starts_with("//") && keep(l))
        .flat_map(|l| l.split('"').skip(1).step_by(2))
        .filter(|w| {
            w.len() > 5
                && w.bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        })
        .map(str::to_string)
        .collect()
}

/// `text` from `from` up to `to`.
fn between<'a>(text: &'a str, from: &str, to: &str) -> &'a str {
    let start = text.find(from).unwrap_or_else(|| panic!("no {from}"));
    let end = text[start..].find(to).unwrap_or_else(|| panic!("no {to}"));
    &text[start..start + end]
}

/// Section 7 is complete: every code named where the gateway's refusals get their codes (the
/// status map, the converter's codes, the write path's, the builder's, the server's own) stands
/// in the page or in [`LEFT_OUT`] with its reason; and the page names no code that is not there.
#[test]
fn section_7_names_every_code() {
    let read = |file: &str| {
        std::fs::read_to_string(root().join("src").join(file))
            .unwrap_or_else(|e| panic!("{file}: {e}"))
    };
    let handler = read("runtime/ingress/handler.rs");
    let map = read("services/write_path/inline_map.rs");
    let builder = read("runtime/ingress/canonical_builder.rs");
    let server = read("runtime/ingress/server.rs");
    let mut named = codes_in(
        between(&handler, "pub fn http_status_for_error_code", "\n}\n"),
        |_| true,
    );
    named.extend(codes_in(
        between(&handler, "fn mapping_error_code", "\n}\n"),
        |_| true,
    ));
    named.extend(codes_in(
        between(&handler, "fn convert_error_code", "\n}\n"),
        |_| true,
    ));
    named.extend(codes_in(&map, |l| {
        l.contains("pub const ") && l.contains(": &str = ")
    }));
    named.extend(codes_in(
        between(&builder, "pub fn code(&self)", "\n    }\n"),
        |_| true,
    ));
    named.extend(codes_in(
        server.split("\nmod tests {").next().unwrap(),
        |l| !l.contains(".kind == "),
    ));
    assert!(named.len() > 100, "the codes were not found: {named:?}");
    named.extend(OUTSIDE_THE_MAP.map(|(code, _)| code.to_string()));

    let left_out: BTreeSet<String> = LEFT_OUT.map(|(code, _)| code.to_string()).into();
    let stated: BTreeSet<String> = code_table(&page()).into_keys().collect();
    let expected: BTreeSet<String> = named.difference(&left_out).cloned().collect();
    let missing: Vec<&String> = expected.difference(&stated).collect();
    let unknown: Vec<&String> = stated.difference(&expected).collect();
    assert!(
        missing.is_empty() && unknown.is_empty(),
        "not in the page: {missing:?}\nin the page, not in the gateway: {unknown:?}"
    );
}

// ── the example day ─────────────────────────────────────────────────────────

/// Every example request is answered as the page says: the status, the set of fields, the money.
#[tokio::test]
async fn the_examples_are_answered_as_documented() {
    let page = page();
    let s = stand_with(false).await;
    let r = listener(&s, FN);
    let mut problems = Vec::new();
    for name in DAY {
        let real = post(&r, &fixture(name)).await;
        check(&page, name, &real, &mut problems);
    }
    none(problems);
}

/// The documented print block, and the documented register state, mid-shift.
#[tokio::test]
async fn the_print_block_and_the_status_are_as_documented() {
    let page = page();
    let s = stand_with(false).await;
    let r = listener(&s, FN);
    let codes: Vec<String> = (0..20).map(|i| format!("cOde-{i:02}_x")).collect();
    prro::admin::seed_dps_offline_codes(s.db(), FN, &codes)
        .await
        .expect("offline codes");
    let mut problems = Vec::new();

    let (status, v) = post(&r, &fixture("shift-open")).await;
    assert_eq!(status, 200, "{v}");
    let uri = format!("/v1/ingress/{SOURCE}?print=1&width=40");
    let real = parsed(call(&r, "POST", &uri, fixture("service-in")).await);
    // `items` are the same lines in parts: their texts carry the time and the number.
    let mut real_for_page = real.clone();
    let items = real_for_page
        .1
        .get_mut("print")
        .and_then(|p| p.as_object_mut())
        .and_then(|p| p.remove("items"))
        .expect("print.items");
    let kinds: BTreeSet<&str> = items
        .as_array()
        .expect("a list")
        .iter()
        .map(|i| i["t"].as_str().expect("t"))
        .collect();
    assert!(kinds.contains("text"), "{items}");
    check(
        &page,
        "service-in?print=1&width=40",
        &real_for_page,
        &mut problems,
    );

    // The stand's header is not whole; the page shows a register that needs nobody.
    prro::db::repositories::fiscal_number_config::update_org_metadata(
        s.db(),
        FN,
        Some("ТОВ «Вигадана»"),
        Some("Кіоск"),
        Some("м. Умовне, вул. Вигадана, 1"),
    )
    .await
    .expect("the header");
    let real = get(&r, &format!("/v1/status/{FN}")).await;
    check(&page, "GET /v1/status", &real, &mut problems);
    none(problems);
}

/// Section 9 names every reason the status may give in `attention`, and no other.
#[test]
fn section_9_names_every_reason_for_attention() {
    let source = std::fs::read_to_string(root().join("src/services/register_health.rs"))
        .expect("register_health.rs");
    let real = codes_in(source.split("\nmod tests {").next().unwrap(), |l| {
        l.contains("reasons.push(") || l.contains("pub const HEADER_INCOMPLETE")
    });
    assert!(real.len() > 10, "the reasons were not found: {real:?}");
    let page = page();
    let table = between(&page, "| Код в `attention` |", "\n\n");
    let named: BTreeSet<String> = table
        .lines()
        .filter(|l| l.starts_with("| `"))
        .flat_map(|l| {
            let codes = l.split('|').nth(1).unwrap_or_default();
            codes.split('`').skip(1).step_by(2)
        })
        .map(str::to_string)
        .collect();
    assert_eq!(named, real);
}

// ── refusals ────────────────────────────────────────────────────────────────

/// `refusal-empty-goods` → `EMPTY_GOODS`.
fn code_of_fixture(name: &str) -> String {
    name.strip_prefix("refusal-")
        .expect("a refusal fixture")
        .replace('-', "_")
        .to_uppercase()
}

/// Every refusal fixture is refused with its code and the status section 7 states, in the usual
/// error envelope; and the register goes on selling after all of them.
#[tokio::test]
async fn the_refusals_are_as_documented() {
    let page = page();
    let table = code_table(&page);
    let mut problems = Vec::new();
    let s = stand_with(false).await;
    let r = listener(&s, FN);

    let all: Vec<String> = fixtures()
        .into_keys()
        .filter(|n| n.starts_with("refusal-"))
        .collect();
    let (closed, open): (Vec<&String>, Vec<&String>) = all
        .iter()
        .partition(|n| REFUSED_WITHOUT_SHIFT.contains(&n.as_str()));
    assert_eq!(closed.len(), REFUSED_WITHOUT_SHIFT.len());

    let mut answers = Vec::new();
    for name in &closed {
        answers.push(((*name).clone(), post(&r, &fixture(name)).await));
    }
    day_until(&r, "rounding-return").await;
    for name in &open {
        answers.push(((*name).clone(), post(&r, &fixture(name)).await));
    }
    for (name, (status, v)) in &answers {
        let code = code_of_fixture(name);
        let stated = table.get(&code).copied();
        let envelope: BTreeSet<&str> = v
            .as_object()
            .expect("an object")
            .keys()
            .map(String::as_str)
            .collect();
        let usual = BTreeSet::from([
            "ok",
            "request_id",
            "schema_version",
            "error_code",
            "error_message",
            "config_drift",
        ]);
        if v["error_code"] != json!(code)
            || Some(*status) != stated
            || v["ok"] != json!(false)
            || envelope != usual
            || v["config_drift"] != json!(code == "IDEMPOTENCY_CONFLICT")
        {
            problems.push(format!(
                "{name}: the page says {stated:?}, real {status} {v}"
            ));
        }
        if name == "refusal-empty-goods" {
            check(&page, name, &(*status, v.clone()), &mut problems);
        }
    }

    let (status, v) = post(&r, &with_key("sale-card", "after-the-refusals").to_string()).await;
    assert_eq!(status, 200, "the register sells on: {v}");
    let (status, v) = post(&r, &fixture("z-report")).await;
    assert_eq!(status, 200, "and closes its shift: {v}");
    none(problems);
}

/// The codes given for the address and the state, not for the request's body.
#[tokio::test]
async fn the_refusals_of_an_address_are_as_documented() {
    let table = code_table(&page());
    let s = stand_with(false).await;
    let r = listener(&s, FN);
    let sale = fixture("sale-cash");
    let mut answers = vec![
        (
            "UNKNOWN_SOURCE",
            parsed(call(&r, "POST", "/v1/ingress/other", sale.clone()).await),
        ),
        ("FN_FORBIDDEN", get(&r, "/v1/status/4000000056").await),
        ("BAD_SELECTOR", get(&r, &format!("/v1/print/{FN}")).await),
        (
            "BAD_WIDTH",
            get(&r, &format!("/v1/print/{FN}?last=1&width=5")).await,
        ),
        (
            "DOCUMENT_NOT_FOUND",
            get(&r, &format!("/v1/print/{FN}?last=1")).await,
        ),
        ("NO_OPEN_SHIFT", post(&r, &fixture("x-report")).await),
    ];
    let nobody = listener(&s, "4000000099");
    answers.push(("NO_NODE_STATE", get(&nobody, "/v1/status/4000000099").await));
    let unknown = unprovisioned_router("4000000099".to_string());
    answers.push(("FN_NOT_PROVISIONED", post(&unknown, &sale).await));
    for (code, (status, v)) in &answers {
        assert_eq!(v["error_code"], json!(code), "{v}");
        assert_eq!(Some(status), table.get(*code), "{code}: {v}");
    }

    // A body above the limit: 413 without an envelope.
    let uri = format!("/v1/ingress/{SOURCE}");
    let (status, text) = call(&r, "POST", &uri, " ".repeat(MAX_BODY_BYTES + 1)).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE.as_u16());
    assert!(serde_json::from_str::<Value>(&text).is_err(), "{text}");
}

// ── repeats (section 8) ─────────────────────────────────────────────────────

/// The same request again is the same receipt; what else than the bytes of the body counts as
/// the same request; a changed one is a conflict.
#[tokio::test]
async fn a_repeat_is_the_same_receipt() {
    let s = stand_with(false).await;
    let r = listener(&s, FN);
    day_until(&r, "sale-mixed").await;
    let (_, first) = post(&r, &fixture("sale-cash")).await;
    let id = &first["document_id"];
    // Compact text with the keys in another order.
    let text = with_key("sale-cash", "till1-000003");
    let mut code_as_text = text.clone();
    code_as_text["payload"]["goods"][0]["article_code"] = json!("303");
    let mut other_cashier = text.clone();
    other_cashier["cashier_id"] = json!(PLAIN);
    for (what, body) in [
        ("other text", text),
        ("the code as text", code_as_text),
        ("another cashier", other_cashier),
    ] {
        let (status, answer) = post(&r, &body.to_string()).await;
        assert_eq!(
            (status, &answer["document_id"]),
            (200, id),
            "{what}: {answer}"
        );
    }

    // The trap the page warns of: goods and payments are what is compared, the command is not.
    let (_, sale) = post(&r, &fixture("sale-mixed")).await;
    let mut v = with_key("sale-mixed", "till1-000005");
    v["command_type"] = json!("RETURN");
    v["payload"]["totals"] = json!({"sale_kopecks": 0, "return_kopecks": 12500});
    let (status, answer) = post(&r, &v.to_string()).await;
    assert_eq!(
        (status, &answer["document_id"]),
        (200, &sale["document_id"]),
        "a return under a sale's key is answered with the sale: {answer}"
    );
    assert_eq!(docs_of(s.db(), "RETURN").await, 0);

    // The repeat of a refused conflict changes nothing: the first receipt still answers.
    let (status, v) = post(&r, &fixture("refusal-idempotency-conflict")).await;
    assert_eq!(
        (status, &v["error_code"]),
        (409, &json!("IDEMPOTENCY_CONFLICT"))
    );
    let (status, v) = post(&r, &fixture("sale-cash")).await;
    assert_eq!((status, &v["document_id"]), (200, id));
}

/// An answer's status and code (`null` for a success).
fn told((status, body): &(u16, Value)) -> (u16, Value) {
    (*status, body["error_code"].clone())
}

/// Which key goes on after a refusal: free after a refusal at the entrance, spent after one that
/// was recorded.
#[tokio::test]
async fn a_key_after_a_refusal() {
    let rules = Rules::of(&page());
    let s = stand_with(false).await;
    let r = listener(&s, FN);
    let refused = fixture("refusal-no-open-shift");
    let first = post(&r, &refused).await;
    assert_eq!(told(&first), (422, json!("NO_OPEN_SHIFT")));
    assert_eq!(rules.after(&first), Rule::NewKey);
    day_until(&r, "sale-cash").await;
    let again = post(&r, &refused).await;
    assert_eq!(told(&again), (422, json!("INBOX_REJECTED")), "{again:?}");
    assert_eq!(rules.after(&again), Rule::NewKey);
    let sold = post(
        &r,
        &with_key("refusal-no-open-shift", "r-48-again").to_string(),
    )
    .await;
    assert_eq!(rules.after(&sold), Rule::Nothing, "a new key: {sold:?}");

    // A 500 is not known; its repeat tells. (A tax group the register has not.)
    let mut unsigned = with_key("sale-cash", "r-46-again");
    unsigned["payload"]["goods"][0]["tax_group_1"] = json!(99);
    let unsigned = unsigned.to_string();
    let first = post(&r, &unsigned).await;
    assert_eq!(told(&first), (500, json!("SIGN_INTERNAL")), "{first:?}");
    assert_eq!(rules.after(&first), Rule::SameKey);
    let again = post(&r, &unsigned).await;
    assert_eq!(told(&again), (422, json!("INBOX_REJECTED")), "{again:?}");

    let (_, v) = post(&r, &fixture("refusal-empty-goods")).await;
    assert_eq!(v["error_code"], json!("EMPTY_GOODS"));
    let (status, v) = post(&r, &with_key("sale-card", "r-12").to_string()).await;
    assert_eq!(
        status, 200,
        "the key of a refusal at the entrance is free: {v}"
    );
}

/// Section 8: a `503` — the same key. Nothing was recorded, and once the register sells again the
/// same request is the receipt.
#[tokio::test]
async fn after_a_503_the_same_key_is_the_receipt() {
    let rules = Rules::of(&page());
    let s = stand_with(false).await;
    let r = listener(&s, FN);
    day_until(&r, "service-in").await;
    let sale = fixture("sale-cash");
    let ask = format!("/v1/request/{FN}?key=till1-000003");

    exec(s.db(), "UPDATE node_state SET mode = 'STOP_MODE'").await;
    let refused = post(&r, &sale).await;
    assert_eq!(told(&refused), (503, json!("NODE_STOP_MODE")));
    assert_eq!(rules.after(&refused), Rule::SameKey);
    let asked = get(&r, &ask).await;
    assert_eq!(told(&asked), (404, json!("REQUEST_NOT_FOUND")));
    assert_eq!(rules.after(&asked), Rule::SameKey);

    exec(s.db(), "UPDATE node_state SET mode = 'ONLINE'").await;
    let sold = post(&r, &sale).await;
    assert_eq!(rules.after(&sold), Rule::Nothing, "{sold:?}");
    assert_eq!(docs_of(s.db(), "SELL").await, 1);
}

/// Section 8, "when a `503` turns into a refusal": the register stops between the signature and the
/// send — the document was made and is over. The repeat with the same key says `422`, and only then
/// a new key is the receipt.
#[tokio::test]
async fn a_503_after_the_document_was_made_turns_into_a_refusal() {
    let rules = Rules::of(&page());
    let s = stand_with(false).await;
    let r = listener(&s, FN);
    day_until(&r, "service-in").await;
    let sale = fixture("sale-cash");

    exec(
        s.db(),
        "CREATE TRIGGER stop_after_the_signature AFTER UPDATE OF state ON fiscal_documents \
         WHEN NEW.doc_type = 'SELL' AND NEW.state = 'SIGNED' \
         BEGIN UPDATE node_state SET mode = 'STOP_MODE'; END",
    )
    .await;
    let refused = post(&r, &sale).await;
    assert_eq!(told(&refused), (503, json!("NODE_STOP_MODE")));
    assert_eq!(rules.after(&refused), Rule::SameKey);
    exec(s.db(), "DROP TRIGGER stop_after_the_signature").await;
    exec(s.db(), "UPDATE node_state SET mode = 'ONLINE'").await;

    let again = post(&r, &sale).await;
    assert_eq!(told(&again), (422, json!("INBOX_REJECTED")), "{again:?}");
    assert_eq!(rules.after(&again), Rule::NewKey);
    let sold = post(&r, &with_key("sale-cash", "till1-000003-new").to_string()).await;
    assert_eq!(rules.after(&sold), Rule::Nothing, "{sold:?}");
}

/// Undecided: a document in manual reconciliation nobody ruled on.
const RMR: &str = "REQUIRES_MANUAL_RECONCILIATION";

/// Section 8's answer over a document that waits for a person, as the page shows it — the repeat's
/// and the question's alike; then what the person decided.
#[tokio::test]
async fn a_sale_that_waits_for_a_person_is_answered_as_documented() {
    let page = page();
    let rules = Rules::of(&page);
    let s = stand_with(false).await;
    let r = listener(&s, FN);
    day_until(&r, "sale-cash").await;
    let sale = fixture("sale-cash");
    let ask = format!("/v1/request/{FN}?key=till1-000003");

    put(s.db(), "till1-000003", "PROCESSING", RMR).await;
    let waits = post(&r, &sale).await;
    let mut problems = Vec::new();
    check(
        &page,
        "a sale that waits for a person",
        &waits,
        &mut problems,
    );
    none(problems);
    assert_eq!(rules.after(&waits), Rule::Person);
    assert_eq!(get(&r, &ask).await, waits);

    put(s.db(), "till1-000003", "PROCESSING", "ACK").await;
    let accepted = post(&r, &sale).await;
    assert_eq!(rules.after(&accepted), Rule::Nothing, "{accepted:?}");

    put(s.db(), "till1-000003", "PROCESSING", RMR).await;
    rule_out(s.db(), "till1-000003").await;
    let refused = post(&r, &sale).await;
    assert_eq!(
        told(&refused),
        (422, json!("FISCAL_REJECTED")),
        "{refused:?}"
    );
    assert_eq!(rules.after(&refused), Rule::NewKey);
    assert_eq!(get(&r, &ask).await, refused);
}

/// The table of section 8 "same key, new key or a person": what a repeat answers once the request
/// did not simply end in an issued receipt, and the rule the page gives for it. The request and its
/// document are put by hand into the states a lost connection, a person's ruling and the recovery
/// leave them in.
#[tokio::test]
async fn a_repeat_tells_what_became_of_the_receipt() {
    let rules = Rules::of(&page());
    let s = stand_with(false).await;
    let r = listener(&s, FN);
    day_until(&r, "sale-cash").await;
    let sale = fixture("sale-cash");
    let mut problems = Vec::new();
    for (request, document, status, code, rule) in [
        ("PROCESSING", "SENDING", 202, "IN_PROGRESS", Rule::SameKey),
        ("PROCESSING", "SENT", 202, "IN_PROGRESS", Rule::SameKey),
        (
            "PROCESSING",
            "ERROR_RETRYABLE",
            202,
            "IN_PROGRESS",
            Rule::SameKey,
        ),
        (
            "PROCESSING",
            "REJECTED",
            422,
            "FISCAL_REJECTED",
            Rule::NewKey,
        ),
        ("PROCESSING", "ABORTED", 422, "DOC_ABORTED", Rule::NewKey),
        (
            "PROCESSING",
            "CANCELLED",
            422,
            "FISCAL_REJECTED",
            Rule::NewKey,
        ),
        (
            "PROCESSING",
            RMR,
            202,
            "AWAITS_OPERATOR_RULING",
            Rule::Person,
        ),
        ("DONE", "CANCELLED", 422, "FISCAL_REJECTED", Rule::NewKey),
        ("DONE", RMR, 202, "AWAITS_OPERATOR_RULING", Rule::Person),
        // A closed request over a document that was not issued is refused; over one that may be,
        // the document answers.
        ("REJECTED", "ABORTED", 422, "INBOX_REJECTED", Rule::NewKey),
        ("REJECTED", "SENT", 202, "IN_PROGRESS", Rule::SameKey),
        ("REJECTED", RMR, 202, "AWAITS_OPERATOR_RULING", Rule::Person),
    ] {
        put(s.db(), "till1-000003", request, document).await;
        let real = post(&r, &sale).await;
        if told(&real) != (status, json!(code)) || rules.after(&real) != rule {
            problems.push(format!("{request} over {document}: {real:?}"));
        }
    }

    // It waits for the person as long as it takes: the gateway does not close such a request.
    put(s.db(), "till1-000003", "PROCESSING", RMR).await;
    prro::services::reconciliation::inbox_reaper::sweep(s.db(), None)
        .await
        .expect("a sweep");
    let real = post(&r, &sale).await;
    assert_eq!(
        told(&real),
        (202, json!("AWAITS_OPERATOR_RULING")),
        "{real:?}"
    );
    none(problems);
}

async fn exec(db: &sqlx::SqlitePool, sql: &str) {
    sqlx::query(sql).execute(db).await.expect(sql);
}

/// Constructed: the mark a person's "not accepted" leaves on the document of the request `key`.
async fn rule_out(db: &sqlx::SqlitePool, key: &str) {
    let marked = sqlx::query(
        "UPDATE fiscal_documents SET chain_superseded_at = CURRENT_TIMESTAMP WHERE request_id = \
         (SELECT request_id FROM ingress_inbox WHERE idempotency_key = ?)",
    )
    .bind(key)
    .execute(db)
    .await
    .expect("the ruling's mark");
    assert_eq!(marked.rows_affected(), 1);
}

/// Constructed: the states of the request under `key` and of its document.
async fn put(db: &sqlx::SqlitePool, key: &str, request: &str, document: &str) {
    let docs = sqlx::query(
        "UPDATE fiscal_documents SET state = ? WHERE request_id = \
         (SELECT request_id FROM ingress_inbox WHERE idempotency_key = ?)",
    )
    .bind(document)
    .bind(key)
    .execute(db)
    .await
    .expect("the document's state");
    let rows = sqlx::query("UPDATE ingress_inbox SET status = ? WHERE idempotency_key = ?")
        .bind(request)
        .bind(key)
        .execute(db)
        .await
        .expect("the request's state");
    assert_eq!((docs.rows_affected(), rows.rows_affected()), (1, 1));
}

/// An X report is never on record: the same key gives a fresh report, and another command may
/// take it.
#[tokio::test]
async fn an_x_report_keeps_no_key() {
    let s = stand_with(false).await;
    let r = listener(&s, FN);
    day_until(&r, "service-in").await;
    let (_, before) = post(&r, &fixture("x-report")).await;
    assert_eq!(before["cash_on_hand_kop"], json!(50000), "{before}");
    let (status, v) = post(&r, &fixture("sale-cash")).await;
    assert_eq!(status, 200, "{v}");
    let (_, after) = post(&r, &fixture("x-report")).await;
    assert_eq!(after["cash_on_hand_kop"], json!(56250), "{after}");
    let (status, v) = post(&r, &with_key("sale-card", "till1-000012").to_string()).await;
    assert_eq!(status, 200, "{v}");
}

// ── GET /v1/request (section 8) ─────────────────────────────────────────────

/// An unknown key: the documented 404, with the key as it was asked.
#[tokio::test]
async fn an_unknown_key_is_request_not_found() {
    let page = page();
    let s = stand_with(false).await;
    let r = listener(&s, FN);
    let real = get(&r, &format!("/v1/request/{FN}?key=till1-000099")).await;
    assert_eq!(real.1["error_code"], json!("REQUEST_NOT_FOUND"));
    assert_eq!(real.1["key"], json!("till1-000099"));
    let mut problems = Vec::new();
    check(&page, "GET /v1/request", &real, &mut problems);
    none(problems);
    // `+` stays a plus, a space is `%20`.
    let (_, v) = get(&r, &format!("/v1/request/{FN}?key=a+b%20c")).await;
    assert_eq!(v["key"], json!("a+b c"));
}

/// A known key is answered what its repeat is answered; an X report's key never is.
#[tokio::test]
async fn a_known_key_is_answered_and_an_x_reports_is_not() {
    let s = stand_with(false).await;
    let r = listener(&s, FN);
    day_until(&r, "x-report").await;
    let asked = get(&r, &format!("/v1/request/{FN}?key=till1-000003")).await;
    assert_eq!(asked, post(&r, &fixture("sale-cash")).await);
    let (status, v) = get(&r, &format!("/v1/request/{FN}?key=till1-000012")).await;
    assert_eq!(
        (status, &v["error_code"]),
        (404, &json!("REQUEST_NOT_FOUND")),
        "{v}"
    );
}

/// The refusals of the request-status route.
#[tokio::test]
async fn the_refusals_of_the_request_route() {
    let table = code_table(&page());
    let s = stand_with(false).await;
    let r = listener(&s, FN);
    for (uri, code) in [
        (format!("/v1/request/{FN}"), "BAD_REQUEST_KEY"),
        (format!("/v1/request/{FN}?key="), "BAD_REQUEST_KEY"),
        (format!("/v1/request/{FN}?key=%20%20%20"), "BAD_REQUEST_KEY"),
        (format!("/v1/request/{FN}?key=a&key=b"), "BAD_REQUEST_KEY"),
        (format!("/v1/request/{FN}?key=%zz"), "BAD_REQUEST_KEY"),
        (
            format!("/v1/request/{FN}?key=offline-reissue-1"),
            "IDEMPOTENCY_KEY_RESERVED",
        ),
        ("/v1/request/4000000056?key=a".to_string(), "FN_FORBIDDEN"),
    ] {
        let (status, v) = get(&r, &uri).await;
        assert_eq!(v["error_code"], json!(code), "{uri}: {v}");
        assert_eq!(Some(&status), table.get(code), "{uri}");
    }
}
