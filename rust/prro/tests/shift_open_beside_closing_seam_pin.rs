//! Source-level pin of the TEST-ONLY seam of the design "a new shift during a long outage",
//! slice 2 (`write_path::shift_beside_closing`). A test compiled without `test-support` is not
//! possible in the main suite, so — as the repo's other "sole writer" pins do — the source is
//! read instead:
//!
//! * the seam's body in a build WITHOUT `test-support` is the constant `false`, and its switch
//!   holds state only in a `test-support` build;
//! * NOTHING but the write path's acquire lane reads the seam: one call, in
//!   `inline::run_staged`, whose answer is handed to the close reserve, the cashier-busy check
//!   and `stage_acquire::run_with` as a plain `bool`;
//! * only `test-support` code opens the switch.
//!
//! Slice 6 deletes the seam, and this pin with it.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

const SEAM_MODULE: &str = "services/write_path/shift_beside_closing.rs";
const SEAM_FN: &str = "shift_open_beside_closing_allowed(";
const OPEN_SWITCH: &str = "BesideClosingSwitch::opened()";
const TEST_SUPPORT_CFG: &str = "#[cfg(feature = \"test-support\")]";

fn src_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("src")
}

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).expect("read_dir src") {
        let path = entry.expect("dir entry").path();
        if path.is_dir() {
            collect_rs_files(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

/// Every `.rs` file under `src/`, as (path relative to `src/` with `/`, text).
fn sources() -> Vec<(String, String)> {
    let root = src_root();
    let mut files = Vec::new();
    collect_rs_files(&root, &mut files);
    files.sort();
    files
        .into_iter()
        .map(|p| {
            let rel = p
                .strip_prefix(&root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            (rel, fs::read_to_string(&p).unwrap())
        })
        .collect()
}

/// The lines that are code: comment lines (`//`, `///`, `//!`) left out.
fn code_lines(text: &str) -> impl Iterator<Item = (usize, &str)> {
    text.lines()
        .enumerate()
        .filter(|(_, l)| !l.trim_start().starts_with("//"))
}

/// The first line of a fn.
fn is_fn_line(line: &str) -> bool {
    let line = line.trim_start();
    line.starts_with("pub fn ") || line.starts_with("fn ")
}

/// Whitespace collapsed to single spaces.
fn collapsed(text: &str) -> String {
    code_lines(text)
        .map(|(_, l)| l)
        .collect::<Vec<_>>()
        .join(" ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

#[test]
fn the_seams_body_without_test_support_is_the_constant_false() {
    let text = fs::read_to_string(src_root().join(SEAM_MODULE)).expect("the seam's module");
    let code = collapsed(&text);
    assert!(
        code.contains(
            "#[cfg(not(feature = \"test-support\"))] pub const fn \
             shift_open_beside_closing_allowed(_switch: BesideClosingSwitch) -> bool { false }"
        ),
        "the production body must be the constant false: {code}"
    );
    assert!(
        code.contains(
            "#[cfg(feature = \"test-support\")] pub fn \
             shift_open_beside_closing_allowed(switch: BesideClosingSwitch) -> bool { switch.open }"
        ),
        "the test-support body reads the switch: {code}"
    );
    assert_eq!(
        code.matches("fn shift_open_beside_closing_allowed(")
            .count(),
        2,
        "exactly the two bodies"
    );
    assert!(
        code.contains(
            "pub struct BesideClosingSwitch { #[cfg(feature = \"test-support\")] open: bool, }"
        ),
        "the switch holds state only in a test-support build: {code}"
    );
    assert!(
        code.contains("#[cfg(feature = \"test-support\")] pub fn opened() -> Self"),
        "only a test-support build can open the switch: {code}"
    );
}

#[test]
fn nothing_but_the_acquire_lane_reads_the_seam() {
    let mut readers: BTreeMap<String, usize> = BTreeMap::new();
    for (rel, text) in sources() {
        if rel == SEAM_MODULE {
            continue;
        }
        let n: usize = code_lines(&text)
            .map(|(_, l)| l.matches(SEAM_FN).count())
            .sum();
        if n > 0 {
            readers.insert(rel, n);
        }
    }
    assert_eq!(
        readers,
        BTreeMap::from([("services/write_path/inline.rs".to_string(), 1)]),
        "the seam is read once, in inline::run_staged"
    );
    let inline = fs::read_to_string(src_root().join("services/write_path/inline.rs")).unwrap();
    let call = inline.find(SEAM_FN).expect("the call");
    let run_staged = inline.find("async fn run_staged(").expect("run_staged");
    let next_fn = inline[run_staged + 1..]
        .find("\nasync fn ")
        .map(|i| i + run_staged + 1)
        .unwrap_or(inline.len());
    assert!(
        (run_staged..next_fn).contains(&call),
        "the one reader is inline::run_staged"
    );
}

#[test]
fn only_test_support_code_opens_the_switch() {
    let mut openers = Vec::new();
    for (rel, text) in sources() {
        let lines: Vec<&str> = text.lines().collect();
        for (i, line) in code_lines(&text) {
            if !line.contains(OPEN_SWITCH) {
                continue;
            }
            // The enclosing fn, and the attribute right above it (doc comments skipped).
            let fn_line = (0..=i)
                .rev()
                .find(|&j| is_fn_line(lines[j]))
                .unwrap_or_else(|| panic!("{rel}:{}: no enclosing fn", i + 1));
            let attr = (0..fn_line)
                .rev()
                .map(|j| lines[j].trim())
                .find(|l| !l.starts_with("///"))
                .unwrap_or("");
            assert_eq!(
                attr,
                TEST_SUPPORT_CFG,
                "{rel}:{}: the switch is opened outside test-support code",
                i + 1
            );
            openers.push(rel.clone());
        }
    }
    openers.sort();
    assert_eq!(
        openers,
        vec![
            "runtime/ingress/inline_binding.rs".to_string(),
            "services/time_budget.rs".to_string(),
        ],
        "the two test-support doors: the binding and the policy"
    );
}
