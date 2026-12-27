//! Source gate: which receipts are in a shift's sums is decided in ONE place,
//! `fiscal_documents::counted_shift_receipts` over `counted_in_shift_sums` — the Z, the X and the
//! admin page's totals, the drawer of the next shift, the cash guards, the ledger scan. A reader
//! that picks the receipts by itself, by the turnover alone or by a list of states, leaves out the
//! receipt a Z was issued over while its answer was lost (operator's decision 2026-12-27), and its
//! figures part from the signed Z.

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

/// How many times each source has `needle`, comments and white space left out.
fn who_has(needle: &str) -> Vec<(String, usize)> {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rust_sources(&src, &mut files);
    assert!(
        files.len() > 100,
        "the gateway's sources were not found"
    );
    let mut found: Vec<(String, usize)> = files
        .iter()
        .map(|file| {
            let name = file.strip_prefix(&src).unwrap().to_string_lossy();
            let code: String = std::fs::read_to_string(file)
                .unwrap()
                .lines()
                .filter(|l| !l.trim_start().starts_with("//"))
                .flat_map(|l| l.chars().filter(|c| !c.is_whitespace()))
                .collect();
            (name.replace('\\', "/"), code.matches(needle).count())
        })
        .filter(|(_, n)| *n > 0)
        .collect();
    found.sort();
    found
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
