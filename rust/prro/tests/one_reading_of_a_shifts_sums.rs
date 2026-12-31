//! Source gate: which receipts are in a shift's sums is decided in ONE place,
//! `fiscal_documents::counted_shift_receipts` over `counted_in_shift_sums` — the Z, the X and the
//! admin page's totals, the drawer of the next shift, the cash guards, the ledger scan. A reader
//! that picks the receipts by itself, by the turnover alone or by a list of states, leaves out the
//! receipt a Z was issued over while its answer was lost (operator's decision 2026-12-27), and its
//! figures part from the signed Z.
//!
//! And beside it: which opening / closing document of a shift is LIVE is decided in one place,
//! `fiscal_documents::live_shift_document_sql!`.

use std::path::{Path, PathBuf};

/// Who asks for the turnover alone, and why it is not a sum of a shift.
const TURNOVER_ALONE: [(&str, usize); 4] = [
    // The definition, and the shift's sums over it.
    ("db/repositories/fiscal_documents.rs", 2),
    // A closing document: did the tax service accept it.
    ("db/invariant_scan.rs", 1),
    // A Z document whose stored totals the period report adds up.
    ("services/period_report.rs", 1),
    // One document: may it be printed.
    ("services/print_view.rs", 1),
];

/// Who takes the receipts of a shift's sums: the read itself and its filter; the Z / X body; the
/// drawer, on a pool and in a transaction.
const THE_ONE_READ: [(&str, usize); 3] = [
    ("db/repositories/fiscal_documents.rs", 2),
    ("runtime/ingress/convert.rs", 1),
    ("services/cash_ledger.rs", 2),
];

/// Every statement that picks receipts by a list of types, and what it is.
const PICKED_BY_TYPE: [(&str, usize); 4] = [
    // The one read; what a Z waits for.
    ("db/repositories/fiscal_documents.rs", 2),
    // The chain walk; the two checks of the excise ledger.
    ("db/invariant_scan.rs", 3),
    // The newest receipt to print again.
    ("services/print_view.rs", 1),
    // Is there an accepted receipt in the shift: no sum.
    ("services/reconciliation/shift_release.rs", 1),
];

fn rust_sources(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_sources(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// Every source with its code, comments and white space left out.
fn code_of_every_source() -> Vec<(String, String)> {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rust_sources(&src, &mut files);
    assert!(files.len() > 100, "the gateway's sources were not found");
    files
        .iter()
        .map(|file| {
            let name = file.strip_prefix(&src).unwrap().to_string_lossy();
            let code: String = std::fs::read_to_string(file)
                .unwrap()
                .lines()
                .filter(|l| !l.trim_start().starts_with("//"))
                .flat_map(|l| l.chars().filter(|c| !c.is_whitespace()))
                .collect();
            (name.replace('\\', "/"), code)
        })
        .collect()
}

/// How many times each source has what `count` counts in its code.
fn who(count: impl Fn(&str) -> usize) -> Vec<(String, usize)> {
    let mut found: Vec<(String, usize)> = code_of_every_source()
        .into_iter()
        .map(|(name, code)| (name, count(&code)))
        .filter(|(_, n)| *n > 0)
        .collect();
    found.sort();
    found
}

/// How many times each source has `needle`, comments and white space left out.
fn who_has(needle: &str) -> Vec<(String, usize)> {
    who(|code| code.matches(needle).count())
}

/// The lists `(…)` of quoted words after every `opener` in `code`, each sorted. A list may go on
/// over a line's `\`.
fn lists_after(code: &str, opener: &str) -> Vec<Vec<String>> {
    code.replace('\\', "")
        .split(opener)
        .skip(1)
        .filter_map(|rest| rest.split_once(')'))
        .map(|(list, _)| {
            let mut words: Vec<String> = list
                .split(',')
                .map(|w| w.trim_matches('\'').to_string())
                .collect();
            words.sort_unstable();
            words
        })
        .collect()
}

/// Who spells "not `ABORTED` / `REJECTED` / `CANCELLED`" out, and why it is not the question "is
/// this opening / closing document of a shift live" asked again.
const DEAD_STATES_SPELLED: [(&str, usize); 3] = [
    // The definition, `live_shift_document_sql!`.
    ("db/repositories/fiscal_documents.rs", 1),
    // The ledger oracle: a judge of its own, never the text it judges.
    ("db/invariant_scan.rs", 2),
    // Did a document of any kind join the undelivered tail: a ruled-out one counts too.
    ("services/offline_sync/rechain.rs", 1),
];

/// Who names the closing documents of a shift, both types, and what it asks of them.
const CLOSING_TYPES_NAMED: [(&str, usize); 5] = [
    // The ledger oracle: a judge of its own.
    ("db/invariant_scan.rs", 5),
    // The orphan check, twice, and the finalize: the one definition.
    ("services/offline_sync/backlog_drain.rs", 3),
    // The state before the stop: the one definition. Which document a ruling cancelled: another
    // question, `CANCELLED` alone.
    ("services/reconciliation/delivery_resume.rs", 2),
    // May the tax service have a closing document of this shift: the table of dead documents of
    // every type, by which one refused WITH its number is not dead.
    ("services/reconciliation/shift_release.rs", 1),
    // Was the shift closed in the open offline session: issued, which is more than live.
    ("services/write_path/stage_acquire.rs", 1),
];

/// Two readers of one rule parted: the orphan check knew that a Z ruled "not accepted" is dead, the
/// drain's finalize did not, and a register rested `GOING_ONLINE` for good.
#[test]
fn a_shifts_live_opening_or_closing_document_has_one_definition() {
    let why = "`fiscal_documents::live_shift_document_sql!` says which opening / closing document \
               of a shift is live; a reader with another question is listed here with it";
    let dead = ["ABORTED", "CANCELLED", "REJECTED"];
    assert_eq!(
        who(|code| {
            (lists_after(code, "stateNOTIN(").iter())
                .filter(|list| **list == dead)
                .count()
        }),
        listed(&DEAD_STATES_SPELLED),
        "{why}"
    );
    let closing = ["SHIFT_CLOSE", "Z_REPORT"];
    assert_eq!(
        who(|code| {
            (lists_after(code, "('").iter())
                .filter(|list| closing.iter().all(|t| list.iter().any(|w| w == t)))
                .count()
        }),
        listed(&CLOSING_TYPES_NAMED),
        "{why}"
    );
}

/// The gate reads the forms a new place could take: any order, an alias, a list over two lines.
#[test]
fn the_gate_reads_a_list_in_any_order() {
    let code =
        "d.stateNOTIN('REJECTED',\\'ABORTED','CANCELLED')ANDdoc_typeIN(\\'Z_REPORT','SELL')";
    assert_eq!(
        lists_after(code, "stateNOTIN("),
        [["ABORTED", "CANCELLED", "REJECTED"]]
    );
    assert_eq!(lists_after(code, "('")[1], ["SELL", "Z_REPORT"]);
}

fn listed(list: &[(&str, usize)]) -> Vec<(String, usize)> {
    let mut list: Vec<_> = list.iter().map(|(f, n)| (f.to_string(), *n)).collect();
    list.sort();
    list
}

#[test]
fn a_shifts_receipts_are_picked_by_the_one_read() {
    let why = "a sum of a shift takes its receipts from `fiscal_documents::counted_shift_receipts`";
    for (needle, allowed) in [
        ("counted_in_turnover(", listed(&TURNOVER_ALONE)),
        ("counted_shift_receipts(", listed(&THE_ONE_READ)),
        ("doc_typeIN('SELL'", listed(&PICKED_BY_TYPE)),
    ] {
        assert_eq!(who_has(needle), allowed, "`{needle}`: {why}");
    }
}
