//! Source gate: **one question, one definition** (the operator's rule of 2026-12-26). The gateway
//! asks the tax service "what is the latest check of this register?" (`lastChk`) in many places;
//! `services/reconciliation/tax_answer.rs` asks it and says what the answer means, and nobody else
//! does. A place that asks by itself, or that asks through that module and never reads the answer
//! there, turns this red. What the answers mean to each place is the fuzzer's to compare
//! (`invariant_fuzzer_reads::every_caller_reads_the_same_kind_in_the_same_broken_answer`).

use std::path::{Path, PathBuf};

/// Files that call the channel's `last_chk` themselves, and how many times. A place moved to the
/// one reading is taken off this list; a new one is not put on it.
const ASK_BY_THEMSELVES: &[(&str, usize)] = &[
    // Not moved yet. The doctor's (and the maintenance page's) read-only probe of a register: it
    // prints what the tax service answered, decides nothing about a document.
    ("doctor/live.rs", 1),
    // Not moved yet. Adoption of a register after another program, and its `--dry-run`: it takes
    // the seed from ANY readable check, so there is no document of ours to read it against.
    ("services/reconciliation/adopt.rs", 2),
    // Not moved yet. The check before a register is taken off the books: read-only, prints its
    // verdict.
    ("services/reconciliation/deregistration_check.rs", 1),
    // THE door.
    ("services/reconciliation/tax_answer.rs", 1),
    // The channel itself, watched for "not registered": passes the call on and hands the answer back
    // as it came.
    ("services/registration_watch.rs", 1),
    // The channel's own implementation: the generated client's call.
    ("transports/dps/grpc.rs", 1),
];

/// The helpers that gave an answer a meaning of their own before there was one reading. Removed;
/// a function of such a name is a second definition.
const GONE: &[&str] = &[
    "by_server_fiscal_no(",
    "classify_check_result(",
    "evaluate_lastchk(",
    "ask_lastchk_about(",
    "ask_latest_check(",
    "sent_not_found_to_manual(",
    "last_chk_probe::probe(",
];

/// The door's two questions.
const QUESTIONS: &[&str] = &["tax_answer::ask_whole(", "tax_answer::ask("];

/// The ways to have an answer read: `tax_answer_rows`' two, and the two over them for the register's
/// tip and for a held document.
const READERS: &[&str] = &[
    "read_and_record(",
    "read_about_document(",
    "read_tip(",
    "read_about_the_held(",
];

/// Files that ask and do not read there.
const HAND_IT_OVER: &[&str] = &[
    // The held evidence probe records what came and hands the answer to the held resolver, which
    // reads it (`held_resolution::resolve_held_for_fn`).
    "services/reconciliation/held_evidence_probe.rs",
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

/// Every source of the gateway: its name under `src/`, its code without comments and without a
/// space or a line break (a call broken over lines is a call).
fn sources() -> Vec<(String, String)> {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rust_sources(&src, &mut files);
    let mut out: Vec<(String, String)> = files
        .iter()
        .map(|file| {
            let name = file.strip_prefix(&src).unwrap().to_string_lossy();
            let code = std::fs::read_to_string(file)
                .unwrap()
                .lines()
                .filter(|l| !l.trim_start().starts_with("//"))
                .flat_map(|l| l.chars().filter(|c| !c.is_whitespace()))
                .collect();
            (name.replace('\\', "/"), code)
        })
        .collect();
    out.sort();
    assert!(out.len() > 100, "the gateway's sources were not found");
    out
}

#[test]
fn only_the_one_door_asks_for_the_latest_check() {
    let ask: Vec<(String, usize)> = sources()
        .into_iter()
        .map(|(name, code)| (name, code.matches(".last_chk(").count()))
        .filter(|(_, n)| *n > 0)
        .collect();
    let listed: Vec<(String, usize)> = (ASK_BY_THEMSELVES.iter())
        .map(|(name, n)| (name.to_string(), *n))
        .collect();
    assert_eq!(
        ask, listed,
        "who asks the tax service for its latest check: ask through \
         `tax_answer::ask_whole` and read the answer by `tax_answer_rows`"
    );
}

#[test]
fn the_older_readings_of_an_answer_do_not_come_back() {
    for (name, code) in sources() {
        for gone in GONE {
            assert!(
                !code.contains(gone),
                "{name}: `{gone}…)` — an answer has one reading, `tax_answer::read`"
            );
        }
    }
}

#[test]
fn whoever_asks_reads_the_answer_by_the_one_reading() {
    let mut askers = 0;
    for (name, code) in sources() {
        if name == "services/reconciliation/tax_answer.rs"
            || !QUESTIONS.iter().any(|q| code.contains(q))
        {
            continue;
        }
        askers += 1;
        let reads = READERS.iter().any(|r| code.contains(r));
        assert_eq!(
            reads,
            !HAND_IT_OVER.contains(&name.as_str()),
            "{name}: asks the tax service for its latest check; does it read the answer by \
             `tax_answer_rows`?"
        );
    }
    assert!(
        askers >= 10,
        "only {askers} files ask: the gate looks for the wrong words"
    );
}
