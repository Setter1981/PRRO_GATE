//! Every code the ingress can answer a command with has an HTTP status of its own.
//!
//! A caller reads the status before the code: `422` — refused, nothing issued; `503` — nothing
//! issued, send the same request again later; `500` — unknown, ask or repeat. A code nobody gave
//! a status falls through `http_status_for_error_code`'s last arm to `500`, so a plain refusal
//! reads as "unknown" (six codes did until 2026-12-25). Here the codes are collected from the
//! SOURCE of the places that name them, and each must be named in the status map — the `500`s
//! too, so that a `500` is always somebody's decision.
//!
//! The server's own answers about an address (`server.rs`, `fronts.rs`) carry their status where
//! they are written and are not looked at here.

use std::collections::BTreeSet;
use std::path::PathBuf;

use prro::runtime::ingress::handler::http_status_for_error_code;

fn source(file: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("src")
        .join(file);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// `text` from `from` up to `to`.
fn between<'a>(text: &'a str, from: &str, to: &str) -> &'a str {
    let start = text.find(from).unwrap_or_else(|| panic!("no {from}"));
    let end = text[start..].find(to).unwrap_or_else(|| panic!("no {to}"));
    &text[start..start + end]
}

/// The words in quotes that look like a machine code, on the lines that are not comments and that
/// `keep` picks.
fn codes_in(text: &str, keep: impl Fn(&str) -> bool) -> BTreeSet<String> {
    text.lines()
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

/// `(where, its codes)` — every place a command's refusal takes its code from.
fn named() -> Vec<(&'static str, BTreeSet<String>)> {
    let handler = source("runtime/ingress/handler.rs");
    let replay = source("runtime/ingress/replay.rs");
    let map = source("services/write_path/inline_map.rs");
    let builder = source("runtime/ingress/canonical_builder.rs");
    let release = source("services/reconciliation/shift_release.rs");
    let all = |_: &str| true;
    let own = |text: &str| text.split("\nmod tests {").next().unwrap().to_string();
    // The handler's own answers: a code stands on a line of its own among `err(…)`'s arguments,
    // or right after the request id.
    let answers = own(&handler);
    let answers = &answers[answers.find("\nfn err(").expect("handler.rs has `fn err`")..];
    vec![
        (
            "handler.rs, the handler's answers",
            codes_in(answers, |l| {
                l.trim_start().starts_with('"') || l.contains("err(&rid_hex, \"")
            }),
        ),
        (
            "handler.rs, mapping_error_code",
            codes_in(between(&handler, "fn mapping_error_code", "\n}\n"), all),
        ),
        (
            "handler.rs, convert_error_code",
            codes_in(between(&handler, "fn convert_error_code", "\n}\n"), all),
        ),
        (
            "inline_map.rs, codes",
            codes_in(between(&map, "pub(crate) mod codes {", "\n}\n"), |l| {
                l.contains("pub const ")
            }),
        ),
        (
            "inline_map.rs, code_of",
            codes_in(between(&map, "fn code_of(", "\n}\n"), all),
        ),
        (
            "canonical_builder.rs, BuildReject::code",
            codes_in(between(&builder, "pub fn code(&self)", "\n    }\n"), all),
        ),
        (
            "shift_release.rs, ReleaseRefused::code",
            codes_in(between(&release, "pub fn code(&self)", "\n    }\n"), all),
        ),
        (
            "replay.rs",
            codes_in(&own(&replay), |l| {
                l.trim_start().starts_with('"')
                    || l.contains("error_code: \"")
                    || l.contains("=> \"")
            }),
        ),
        (
            "callers.rs, who may call",
            codes_in(&source("runtime/ingress/callers.rs"), |l| {
                l.contains("pub const ") && !l.contains("_EVENT: ")
            }),
        ),
        (
            "accept.rs, plain HTTP on an HTTPS listener",
            codes_in(&source("runtime/ingress/accept.rs"), |l| {
                l.contains("pub const ")
            }),
        ),
    ]
}

/// Words of those lines that are no answer's code: the event names of audit rows.
const NOT_AN_ANSWER: [&str; 5] = [
    "CASH_ROUNDING_OFF_TABLE",
    "SEAM_OK_WITH_FAILURE_STATE",
    "SEAM_REQUEST_ID_MISMATCH",
    "INGRESS_NEW_ROW_RELEASE_UNEXPECTED",
    "INGRESS_NEW_ROW_RELEASE_FAILED",
];

#[test]
fn every_code_a_command_is_answered_has_a_status_of_its_own() {
    let handler = source("runtime/ingress/handler.rs");
    let map = codes_in(
        between(&handler, "pub fn http_status_for_error_code", "\n}\n"),
        |_| true,
    );
    let mut without = Vec::new();
    let mut seen = BTreeSet::new();
    for (place, codes) in named() {
        assert!(!codes.is_empty(), "no code found in {place}");
        for code in codes {
            if !map.contains(&code) && !NOT_AN_ANSWER.contains(&code.as_str()) {
                without.push(format!("{code} ({place})"));
            }
            seen.insert(code);
        }
    }
    assert!(
        without.is_empty(),
        "codes with no status of their own in http_status_for_error_code: {without:#?}"
    );
    // The collector sees what it must: a code of each class, wherever it is named.
    assert!(seen.len() > 90, "{} codes: {seen:?}", seen.len());
    for code in [
        "SHIFT_OPEN_MISSING_CASHIER",
        "SHIFT_RELEASE_TAX_SERVICE_UNAVAILABLE",
        "NO_OPEN_SHIFT",
        "INBOX_REJECTED",
        "INBOX_LEDGER_DRIFT",
        "FISCAL_REJECTED",
        "MISSING_DRIVER_ID",
        "EMPTY_GOODS",
        "SCHEMA_VERSION_MISMATCH",
        "CALLER_KEY_REQUIRED",
        "HTTPS_REQUIRED",
    ] {
        assert!(seen.contains(code), "{code} was not collected");
    }
}

/// The problem journal shows a refusal by its class, and a code nobody decided about reads as
/// "possibly our defect": every code collected here is decided in the table of
/// `problems::decisions`. `IN_PROGRESS` is no refusal and is never counted
/// (`problems::tally::record_refusal`).
#[test]
fn every_code_a_command_is_refused_with_is_decided_in_the_problem_journal() {
    let undecided: BTreeSet<String> = named()
        .into_iter()
        .flat_map(|(place, codes)| codes.into_iter().map(move |code| (code, place)))
        .filter(|(code, _)| code != "IN_PROGRESS" && !NOT_AN_ANSWER.contains(&code.as_str()))
        .filter(|(code, _)| prro::problems::decisions::refusal(code).is_none())
        .map(|(code, place)| format!("{code} ({place})"))
        .collect();
    assert!(
        undecided.is_empty(),
        "refusal codes not in REFUSALS of src/problems/decisions.rs: {undecided:#?}"
    );
}

/// The six codes that read `500` until 2026-12-25. A `503` promises "the same request again
/// later": the two whose document was made and is over are a `422`.
#[test]
fn the_six_refusals_that_read_as_unknown_are_refusals() {
    for (code, status) in [
        ("SHIFT_OPEN_MISSING_CASHIER", 422),
        ("SHIFT_CLOSE_BY_OTHER_CASHIER", 422),
        ("OFFLINE_CODE_POOL_EXHAUSTED", 422),
        ("OFFLINE_LIFECYCLE_NO_SESSION", 503),
        ("OFFLINE_LIFECYCLE_POOL_EMPTY", 503),
        ("DOC_ABORTED", 422),
    ] {
        assert_eq!(http_status_for_error_code(code), status, "{code}");
    }
}
