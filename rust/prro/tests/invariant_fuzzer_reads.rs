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

use gateway::Lane;
use proptest::prelude::*;
use proptest::test_runner::{FileFailurePersistence, TestRunner};
use read_fault::FaultKind;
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

// ─── directed ─────────────────────────────────────────────────────────────────────

/// Register 0's answered request, which must have been answered at all.
async fn ask(lane: &mut Lane, command: &str, idem: &str, payload: &str) -> gateway::Answer {
    lane.pos(0, command, idem, payload).await.expect("no kill")
}

/// What the askers of the distorted questions did since the last look: `(asker, what it did)`.
async fn did(lane: &Lane) -> Vec<(&'static str, String)> {
    lane.link.close_reads(None).await;
    lane.link
        .take_reads()
        .iter()
        .map(|e| (e.caller, e.did()))
        .collect()
}

/// Audit rows of the held resolver and the drain after `from`.
async fn held_rows(lane: &Lane, from: i64) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT event_type || ' ' || COALESCE(event_payload_json, '') FROM audit_log \
         WHERE audit_id > ? AND (event_type LIKE 'HELD%' OR event_type LIKE 'OFFLINE_DRAIN%') \
         ORDER BY audit_id",
    )
    .bind(from)
    .fetch_all(lane.db())
    .await
    .unwrap()
}

/// One register, its shift opened online and one sale made.
async fn a_register_that_sells() -> Lane {
    let mut lane = Lane::new(1).await;
    lane.link.speak_as_production();
    let a = ask(&mut lane, "SHIFT_OPEN", "open-1", gateway::NO_GOODS).await;
    assert!(a.done(), "{a:?}");
    let a = ask(&mut lane, "SELL", "sale-1", gateway::CASH_SALE).await;
    assert!(a.done(), "{a:?}");
    lane
}

/// "No document" in the shape production's client gives (OK, an empty id) and in the shape the test
/// doubles give (`Err(NotFound)`): the same question by the same caller over the same ledger.
#[tokio::test]
async fn no_document_the_two_shapes_and_what_each_caller_does() {
    let shapes = [FaultKind::EmptyAnswer, FaultKind::NotFoundOfTheDoubles];
    let mut rows: Vec<String> = Vec::new();
    for shape in shapes {
        let fn_id = gateway::FNS[0];
        let mut put = |at: &str, seen: Vec<(&'static str, String)>| {
            for (caller, what) in seen {
                rows.push(format!("{} | {at} | {caller} | {what}", shape.label()));
            }
        };
        // The start over a confirmed tip, then the next start.
        let mut lane = a_register_that_sells().await;
        lane.link.set_read_fault(fn_id, shape, 1);
        lane.reboot().await;
        put("the start, the tip ACK", did(&lane).await);
        // The start over a tip SENT (its confirmation was silent).
        let mut lane = a_register_that_sells().await;
        lane.link.set_read_fault(fn_id, FaultKind::Silent, 1);
        ask(&mut lane, "SELL", "sale-2", gateway::CASH_SALE).await;
        did(&lane).await;
        lane.link.set_read_fault(fn_id, shape, 5);
        lane.reboot().await;
        put("the start, the tip SENT", did(&lane).await);
        // The convergence's tick over the same.
        let mut lane = a_register_that_sells().await;
        lane.link.set_read_fault(fn_id, FaultKind::Silent, 1);
        ask(&mut lane, "SELL", "sale-2", gateway::CASH_SALE).await;
        did(&lane).await;
        lane.link.set_read_fault(fn_id, shape, 1);
        lane.ticks(1).await;
        put("the tick, a document SENT", did(&lane).await);
        // The inline confirm.
        let mut lane = a_register_that_sells().await;
        lane.link.set_read_fault(fn_id, shape, 1);
        let a = ask(&mut lane, "SELL", "sale-2", gateway::CASH_SALE).await;
        let mut seen = did(&lane).await;
        for s in &mut seen {
            s.1 = format!("{} + answered {} {}", s.1, a.status, a.code);
        }
        put("a sale", seen);
        // The drain's confirm.
        let mut lane = a_register_that_sells().await;
        lane.link.set(link::LinkState::Refused);
        ask(&mut lane, "SELL", "sale-2", gateway::CASH_SALE).await;
        lane.link.set(link::LinkState::Up);
        lane.link.set_read_fault(fn_id, shape, 1);
        lane.ticks(1).await;
        put("the drain", did(&lane).await);
        // The held resolver over a drain hold the service does hold.
        let mut lane = a_register_that_sells().await;
        lane.link.set(link::LinkState::Refused);
        ask(&mut lane, "SELL", "sale-2", gateway::CASH_SALE).await;
        lane.link.drop_at(2, true);
        lane.ticks(1).await;
        lane.link.set(link::LinkState::Up);
        lane.link.set_read_fault(fn_id, shape, 1);
        lane.ticks(8).await;
        put("the held resolver, a drain hold", did(&lane).await);
        rows.push(format!(
            "{} | ... and eight rounds later the register is {}",
            shape.label(),
            gateway::node_mode(lane.db(), fn_id).await
        ));
    }
    // The truth itself, no fault: the register's FIRST documents were made offline, its session's
    // BEGIN was sent and lost before the service took it — the service holds no document of it.
    for production in [true, false] {
        let mut lane = Lane::new(1).await;
        if production {
            lane.link.speak_as_production();
        }
        let fn_id = gateway::FNS[0];
        lane.link.set(link::LinkState::Refused);
        let a = ask(&mut lane, "SHIFT_OPEN", "open-1", gateway::NO_GOODS).await;
        assert!(a.done(), "{a:?}");
        ask(&mut lane, "SELL", "sale-1", gateway::CASH_SALE).await;
        lane.link.drop_at(2, false);
        lane.ticks(1).await;
        assert!(lane.link.peer(fn_id).wire_issues().is_empty());
        let from: i64 = sqlx::query_scalar("SELECT COALESCE(MAX(audit_id), 0) FROM audit_log")
            .fetch_one(lane.db())
            .await
            .unwrap();
        lane.link.set(link::LinkState::Up);
        lane.ticks(30).await;
        rows.push(format!(
            "THE TRUTH, {} | the held resolver, the service holds nothing | 30 rounds later the \
             register is {}, the service holds {} documents",
            if production { "OK with an empty id" } else { "Err(NotFound)" },
            gateway::node_mode(lane.db(), fn_id).await,
            lane.link.peer(fn_id).wire_issues().len()
        ));
        for row in held_rows(&lane, from).await {
            rows.push(format!("    {row}"));
        }
    }
    for row in &rows {
        eprintln!("TRACE SHAPE {row}");
    }
}
