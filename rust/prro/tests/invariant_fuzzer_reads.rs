//! The invariant fuzzer's "READ ANSWERS" lane (bd `PRRO_GATE-1v1`): the tax service's answers to
//! the gateway's questions (`lastChk`, `statusRro`) are late, silent or wrong for a while. Its own
//! test binary over the link lane's harness (`invariant_fuzzer_link/`): the same gateway, link,
//! witness and properties, plus
//! - [`read_fault`] — the channel's broken answers, who asked and what the asker did with one;
//! - [`reads`] — the step, the generators, the properties R1–R4, the findings, the counters.

#![allow(dead_code)]

mod admin_ui_common;
mod common;
mod drain_stop_common;

#[path = "invariant_fuzzer_link/gateway.rs"]
mod gateway;
#[path = "invariant_fuzzer_link/lane.rs"]
mod lane;
#[path = "invariant_fuzzer_link/link.rs"]
mod link;
#[path = "invariant_fuzzer_link/read_fault.rs"]
mod read_fault;
#[path = "invariant_fuzzer_link/reads.rs"]
mod reads;

use proptest::prelude::*;
use proptest::test_runner::{FileFailurePersistence, TestRunner};
use reads::ReadsCase;

/// Run the lane over `strategy`'s cases, its regressions in `file`; print the counters and R4's
/// table at the end, pass or fail.
fn harness(
    title: &str,
    strategy: impl Strategy<Value = ReadsCase>,
    link_too: bool,
    file: &'static str,
) {
    let cases = lane::link_cases(lane::fuzz_cases());
    let config = ProptestConfig {
        cases,
        failure_persistence: Some(Box::new(FileFailurePersistence::Direct(file))),
        max_shrink_iters: 48,
        ..ProptestConfig::default()
    };
    let mut runner = TestRunner::new(config);
    let started = std::time::Instant::now();
    let result = runner.run(&strategy, |case| {
        reads::run_case(&case, link_too);
        Ok(())
    });
    eprintln!("TRACE {title}: {:.0} s", started.elapsed().as_secs_f64());
    let red = reads::print_stats(title, cases, lane::fuzz_cases());
    if let Err(e) = result {
        panic!("{title}: {e}");
    }
    assert!(red.is_empty(), "\nTRACE {title}: {}", red.join("\nTRACE "));
}

/// Read faults alone: the link is up for the whole case.
#[test]
fn harness_reads_only() {
    harness(
        "harness_reads_only",
        reads::reads_only(),
        false,
        concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/invariant_fuzzer_reads.regressions"
        ),
    );
}

/// Read faults and the link lane's whole alphabet.
#[test]
fn harness_reads_and_link() {
    harness(
        "harness_reads_and_link",
        reads::reads_and_link(),
        true,
        concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/invariant_fuzzer_reads.link.regressions"
        ),
    );
}

#[test]
fn read_findings_are_well_formed() {
    reads::findings_are_well_formed();
}
