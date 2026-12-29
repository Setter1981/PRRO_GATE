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

// P15, the cash line, and the cashier's rounded requests: shared with the main fuzzer.
#[path = "invariant_fuzzer/cash_line.rs"]
mod cash_line;
#[path = "invariant_fuzzer/rounded_request.rs"]
mod rounded_request;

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
use lane::{Down, Kind, Op};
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
    let mut red = reads::print_stats(title, cases, lane::fuzz_cases());
    let behind = lane::reached(lane::ANSWER_BEHIND);
    eprintln!("TRACE   reach {behind:>5}  {}", lane::ANSWER_BEHIND);
    // The link lane's rule: a zero is a generator defect from 256 new cases on. (With the link up
    // for the whole case there is no drain.)
    if link_too && behind == 0 && cases >= 256 {
        red.push(format!(
            "REACH — not reached once in {cases} new cases (a generator defect): {}",
            lane::ANSWER_BEHIND
        ));
    }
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

/// Two fixed cases of the generated alphabet, judged as they are there (R1): the held resolver over
/// a document the tax service never took — an online sale, a drained one — told of the latest check
/// in an envelope it cannot open. The generated cases meet this about three times in a hundred, too
/// rarely for one short run to be sure of it.
#[test]
fn the_held_resolver_never_accepts_on_an_answer_it_cannot_open() {
    let unopenable = Op::ReadFault {
        reg: 0,
        kind: FaultKind::Unopenable,
        calls: 1,
    };
    let sale = Op::Doc {
        reg: 0,
        kind: Kind::Sale,
    };
    let lost = |n| Op::DropAt { n, took: false };
    let online = vec![
        lost(1),
        sale.clone(),
        unopenable.clone(),
        Op::LinkUp,
        Op::Ticks(3),
    ];
    let drained = vec![
        Op::LinkDown(Down::Refused),
        sale,
        lost(4),
        Op::Ticks(1),
        unopenable,
        Op::LinkUp,
        Op::Ticks(1),
    ];
    for ops in [online, drained] {
        let case = ReadsCase {
            regs: 1,
            bare: false,
            ops,
        };
        reads::run_case(&case, true);
    }
}

/// READ-6 and READ-7, fixed: the held resolver over a drained document whose answer was lost, the
/// register selling offline over it, is told of an older document of ours or of none at all. Nobody
/// is called over the hold and the register is not stopped (R1) — but for the one answer nobody can
/// tell from the true "it was never taken": the check the held document stands on (`Lag(1)`, `took`).
#[test]
fn an_answer_that_is_behind_calls_nobody_and_stops_nothing_at_the_held_resolver() {
    for kind in [FaultKind::Lag(1), FaultKind::EmptyAnswer] {
        for took in [false, true] {
            let case = ReadsCase {
                regs: 1,
                bare: false,
                ops: vec![
                    Op::LinkDown(Down::Refused),
                    Op::Doc {
                        reg: 0,
                        kind: Kind::Sale,
                    },
                    Op::DropAt { n: 4, took },
                    Op::Ticks(2),
                    Op::ReadFault {
                        reg: 0,
                        kind,
                        calls: 2,
                    },
                    Op::LinkUp,
                    Op::Ticks(8),
                ],
            };
            reads::run_case(&case, true);
        }
    }
}

/// PRRO_GATE-dhll, the smallest case: a sale whose own confirmation is told the document before it.
fn a_sale_confirmed_with_the_document_before_it() -> ReadsCase {
    a_sale_between((FaultKind::Lag(1), 1), Vec::new())
}

/// Green since PRRO_GATE-dhll: the tax service took the sale; the cashier was refused (500
/// `REPLAY_LEDGER_DRIFT`, the key closed) and rang it again. P12 without its masks. (What the cashier
/// is answered now: [`how_long_a_finding_lasts`].)
#[test]
fn dhll_a_sale_the_tax_service_took_is_not_refused_when_its_confirmation_is_behind() {
    reads::run_case_masked(
        &a_sale_confirmed_with_the_document_before_it(),
        false,
        false,
    );
}

/// One register: `before`, a sale, `after`.
fn a_sale_between(before: (FaultKind, usize), after: Vec<Op>) -> ReadsCase {
    let mut ops = vec![
        Op::ReadFault {
            reg: 0,
            kind: before.0,
            calls: before.1,
        },
        Op::Doc {
            reg: 0,
            kind: Kind::Sale,
        },
    ];
    ops.extend(after);
    ReadsCase {
        regs: 1,
        bare: false,
        ops,
    }
}

/// The same (green since PRRO_GATE-dhll): the inline confirm is told "no document of this register"
/// (OK, an empty id) about the sale it has just sent.
#[test]
fn p12_a_sale_the_tax_service_took_is_not_refused_when_its_confirmation_names_no_document() {
    reads::run_case_masked(&a_sale_confirmed_with_no_document(), false, false);
}

fn a_sale_confirmed_with_no_document() -> ReadsCase {
    a_sale_between((FaultKind::EmptyAnswer, 1), Vec::new())
}

/// A sale answered 202 over a silent confirmation (an ordinary fault); then one broken answer,
/// `kind`, given to `asker`.
fn a_sale_in_progress_then(kind: FaultKind, asker: Op) -> ReadsCase {
    let broken = Op::ReadFault {
        reg: 0,
        kind,
        calls: 1,
    };
    a_sale_between((FaultKind::Silent, 1), vec![broken, asker])
}

/// P12, green since PRRO_GATE-l78f (it was READ-2 over a late answer): the sale is answered 202; the
/// convergence's tick is told the document before it, once, and waits.
#[test]
fn p12_a_sale_answered_in_progress_is_not_refused_after_a_late_answer_to_the_tick() {
    let case = a_sale_in_progress_then(FaultKind::Lag(1), Op::Ticks(1));
    reads::run_case_masked(&case, false, false);
}

/// The same, the late answer given to a start (it was READ-3).
#[test]
fn p12_a_sale_answered_in_progress_is_not_refused_after_a_late_answer_to_a_start() {
    let case = a_sale_in_progress_then(FaultKind::Lag(1), Op::Reboot);
    reads::run_case_masked(&case, false, false);
}

/// P12 over an empty answer, green since PRRO_GATE-3sjt: the tick is told "no document of this
/// register", once. (Then the sale went to manual reconciliation, READ-2; now it waits.)
#[test]
fn p12_a_sale_answered_in_progress_is_not_refused_after_no_document_was_told_to_the_tick() {
    let case = a_sale_in_progress_then(FaultKind::EmptyAnswer, Op::Ticks(1));
    reads::run_case_masked(&case, false, false);
}

/// The same, told to a start (it was READ-3).
#[test]
fn p12_a_sale_answered_in_progress_is_not_refused_after_no_document_was_told_to_a_start() {
    let case = a_sale_in_progress_then(FaultKind::EmptyAnswer, Op::Reboot);
    reads::run_case_masked(&case, false, false);
}

/// The same, the caller never answered (1024 cases, seed ada04ba7), green since PRRO_GATE-3sjt: the
/// process dies over a shift open the tax service took; the start is told "no document", once; the POS
/// asks again, as it must after no answer, and was refused for good. (Then the opening went to manual
/// reconciliation; now it waits.)
#[test]
fn p12_a_shift_open_whose_process_died_is_not_refused_after_no_document_was_told_to_a_start() {
    reads::run_case_masked(&a_shift_open_whose_process_died(), true, false);
}

fn a_shift_open_whose_process_died() -> ReadsCase {
    ReadsCase {
        regs: 1,
        bare: false,
        ops: vec![
            Op::RefuseAt { n: 5 },
            Op::ZReport { reg: 0 },
            Op::Kill { n: 1, took: true },
            Op::ShiftOpen { reg: 0 },
            Op::LinkUp,
            Op::ReadFault {
                reg: 0,
                kind: FaultKind::EmptyAnswer,
                calls: 1,
            },
            Op::Reboot,
        ],
    }
}

/// An offline sale, its receipt printed (answered done), `then`; the drain sends it, the tax service
/// takes it, the answer to its confirmation is lost; the drain's next pass is told "no document",
/// once (it was READ-5: the sale to manual reconciliation, the register stopped; now the sale
/// waits); `last`.
fn a_printed_offline_sale(then: Option<Op>, last: Option<Op>) -> ReadsCase {
    let mut ops = vec![
        Op::LinkDown(Down::Refused),
        Op::Doc {
            reg: 0,
            kind: Kind::Sale,
        },
    ];
    ops.extend(then);
    ops.extend([
        Op::DropAt { n: 5, took: true },
        Op::Ticks(1),
        Op::ReadFault {
            reg: 0,
            kind: FaultKind::EmptyAnswer,
            calls: 1,
        },
        Op::LinkUp,
        Op::Ticks(3),
    ]);
    ops.extend(last);
    ReadsCase {
        regs: 1,
        bare: false,
        ops,
    }
}

/// P12 over READ-5, green since PRRO_GATE-3sjt: the replay of the printed receipt's key was refused.
#[test]
fn p12_a_printed_offline_sale_is_not_refused_after_no_document_was_told_to_the_drain() {
    reads::run_case_masked(&a_printed_offline_sale(None, None), true, false);
}

/// The six cases P12 knew by name in this lane until PRRO_GATE-3sjt was fixed, each refused with its
/// own code: over an open row, over one the reaper closed, over one it made `DONE` while the receipt
/// rested offline. None is a case any more: no key is refused, and P12 is asked without its masks.
#[test]
fn p12_knows_each_of_its_cases_by_name() {
    let empty = FaultKind::EmptyAnswer;
    let cases = [
        (
            "READ-2",
            a_sale_in_progress_then(empty, Op::Ticks(1)),
            false,
        ),
        ("READ-3", a_sale_in_progress_then(empty, Op::Reboot), false),
        ("READ-3, died", a_shift_open_whose_process_died(), true),
        ("READ-5", a_printed_offline_sale(None, None), true),
        (
            "READ-5, a start after it",
            a_printed_offline_sale(None, Some(Op::Reboot)),
            true,
        ),
        (
            "READ-5, a start before it",
            a_printed_offline_sale(Some(Op::Reboot), None),
            true,
        ),
    ];
    for (name, case, link_too) in cases {
        let hits = reads::run_case_masked(&case, link_too, false);
        assert!(hits.is_empty(), "{name}: {hits:#?}");
    }
}

/// READ-14 (found by `harness_reads_and_link`; made smaller by hand). An offline session's BEGIN was
/// taken by the tax service and its confirmation lost; the start is told of the check before it. The
/// BEGIN used to go to manual reconciliation: the return-online probe takes the session for the
/// register's own only while its BEGIN is `SENT` / `KVT1` / `KVT2` / `ACK`
/// (`return_online_probe::own_session_at_tax_service`), so the register stayed `OFFLINE` for good and
/// refused every offline sale (503 `OFFLINE_SESSION_BEGIN_PENDING`). Now the answer is taken for one
/// that is behind and the BEGIN stays `SENT` (bd `PRRO_GATE-l78f`).
#[tokio::test]
async fn a_session_whose_begin_went_to_manual_reconciliation_comes_back_online() {
    let mut lane = a_register_that_sells().await;
    lane.link.set(link::LinkState::Refused);
    let a = ask(&mut lane, "SELL", "sale-2", gateway::CASH_SALE).await;
    assert!(a.done(), "{a:?}");
    lane.link.drop_at(3, true);
    lane.ticks(1).await;
    lane.link.set(link::LinkState::Up);
    lane.link
        .set_read_fault(gateway::FNS[0], FaultKind::Lag(1), 1);
    lane.reboot().await;
    lane.link.clear_read_faults();
    lane.ticks(90).await;
    let docs = docs(&lane).await;
    assert_eq!(
        mode(&lane).await,
        "ONLINE",
        "READ-14, ninety rounds of true answers later: {docs:?}"
    );
}

/// The same start, looked at closer: the BEGIN stays `SENT`, one row says the answer was behind, an
/// offline sale made before the register is back is NOT refused, and on true answers the register
/// comes back online by itself with every document confirmed.
#[tokio::test]
async fn a_begin_the_start_was_told_nothing_new_about_lets_the_register_sell_and_come_back() {
    let mut lane = a_register_that_sells().await;
    lane.link.set(link::LinkState::Refused);
    let a = ask(&mut lane, "SELL", "sale-2", gateway::CASH_SALE).await;
    assert!(a.done(), "{a:?}");
    lane.link.drop_at(3, true);
    lane.ticks(1).await;
    lane.link.set(link::LinkState::Up);
    lane.link
        .set_read_fault(gateway::FNS[0], FaultKind::Lag(1), 1);
    lane.reboot().await;
    let seen = did(&lane).await;
    assert!(
        (seen.iter()).any(|(caller, _)| caller.starts_with("start: SENT probe")),
        "fixture: {seen:?}"
    );
    let begin = |docs: &[String]| docs.iter().find(|d| d.contains("SESSION_BEGIN")).cloned();
    let after = docs(&lane).await;
    assert!(
        begin(&after).is_some_and(|d| d.ends_with(":SENT")),
        "{after:?}"
    );
    assert_eq!(mode(&lane).await, "OFFLINE");
    let rows: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM audit_log WHERE event_type = 'SENT_PROBE_LAST_CHK_BEHIND'",
    )
    .fetch_one(lane.db())
    .await
    .unwrap();
    assert_eq!(rows, 1);

    let a = ask(&mut lane, "SELL", "sale-3", gateway::CASH_SALE).await;
    assert_eq!((a.status, a.code.as_str()), (200, "OFFLINE_LOCAL_ACK"));

    lane.ticks(10).await;
    let end = docs(&lane).await;
    assert_eq!(mode(&lane).await, "ONLINE", "{end:?}");
    assert!(end.iter().all(|d| d.ends_with(":ACK")), "{end:?}");
}

/// The same start, told that the tax service holds NO document of the register, in either shape of
/// that answer: the BEGIN waits as after a late one, and the register comes back online by itself.
/// (It was READ-14: the BEGIN in manual reconciliation, the register `OFFLINE` for good.)
#[tokio::test]
async fn a_begin_the_start_was_told_does_not_exist_waits_and_the_register_comes_back() {
    for kind in [FaultKind::EmptyAnswer, FaultKind::NotFoundOfTheDoubles] {
        let mut lane = a_register_that_sells().await;
        lane.link.set(link::LinkState::Refused);
        let a = ask(&mut lane, "SELL", "sale-2", gateway::CASH_SALE).await;
        assert!(a.done(), "{a:?}");
        lane.link.drop_at(3, true);
        lane.ticks(1).await;
        lane.link.set(link::LinkState::Up);
        lane.link.set_read_fault(gateway::FNS[0], kind, 1);
        lane.reboot().await;
        let seen = did(&lane).await;
        assert!(
            (seen.iter()).any(|(caller, _)| caller.starts_with("start: SENT probe")),
            "fixture: {seen:?}"
        );
        let after = docs(&lane).await;
        assert!(
            (after.iter()).any(|d| d.ends_with(":OFFLINE_SESSION_BEGIN:SENT")),
            "{}: {after:?}",
            kind.label()
        );
        lane.ticks(10).await;
        let end = docs(&lane).await;
        assert_eq!(mode(&lane).await, "ONLINE", "{}: {end:?}", kind.label());
        assert!(end.iter().all(|d| d.ends_with(":ACK")), "{end:?}");
    }
}

/// The same BEGIN, the start told of a check nobody here made: it goes to manual reconciliation
/// (until 2026-12-26 an empty answer did it, and this test used one). «Перевірити в ДПС ще раз» (bd
/// `PRRO_GATE-r2vs`) puts it back to `SENT` and asks nothing itself — a document of an offline
/// session is the delivery's — and on true answers the register comes back online by itself with
/// every document confirmed.
#[tokio::test]
async fn a_begin_rechecked_by_a_person_is_left_to_the_delivery_and_the_register_comes_back() {
    let mut lane = a_register_that_sells().await;
    lane.link.set(link::LinkState::Refused);
    let a = ask(&mut lane, "SELL", "sale-2", gateway::CASH_SALE).await;
    assert!(a.done(), "{a:?}");
    lane.link.drop_at(3, true);
    lane.ticks(1).await;
    lane.link.set(link::LinkState::Up);
    lane.link
        .set_read_fault(gateway::FNS[0], FaultKind::SomebodyElses, 1);
    lane.reboot().await;
    lane.link.clear_read_faults();
    let begin = |docs: &[String]| docs.iter().find(|d| d.contains("SESSION_BEGIN")).cloned();
    let after = docs(&lane).await;
    assert!(
        begin(&after).is_some_and(|d| d.ends_with(":REQUIRES_MANUAL_RECONCILIATION")),
        "fixture: {after:?}"
    );
    assert_eq!(mode(&lane).await, "OFFLINE", "fixture");

    let document_id: String = sqlx::query_scalar(
        "SELECT lower(hex(document_id)) FROM fiscal_documents \
         WHERE fiscal_number = ? AND doc_type = 'OFFLINE_SESSION_BEGIN'",
    )
    .bind(gateway::FNS[0])
    .fetch_one(lane.db())
    .await
    .unwrap();
    let probes = |lane: &Lane| {
        let (pool, id) = (lane.db().clone(), document_id.clone());
        async move {
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM transport_trace WHERE lower(hex(document_id)) = ?",
            )
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    let asked = probes(&lane).await;
    did(&lane).await;
    let pressed = lane
        .press(prro::operator_actions::ActionRequest::RecheckDocument {
            fiscal_number: gateway::FNS[0].into(),
            document_id: document_id.clone(),
        })
        .await
        .expect("no kill");
    assert_eq!(pressed.exit_code, 0, "{pressed:?}");
    assert!(
        pressed.report.contains("reason=LEFT_TO_OFFLINE_DELIVERY "),
        "{pressed:?}"
    );
    assert_eq!(probes(&lane).await, asked, "the action put no question");
    assert_eq!(did(&lane).await, vec![], "nor asked the tax service at all");
    let after = docs(&lane).await;
    assert!(
        begin(&after).is_some_and(|d| d.ends_with(":SENT")),
        "{after:?}"
    );
    assert_eq!(mode(&lane).await, "OFFLINE", "the mode is not its business");

    lane.ticks(10).await;
    let end = docs(&lane).await;
    assert_eq!(mode(&lane).await, "ONLINE", "{end:?}");
    assert!(end.iter().all(|d| d.ends_with(":ACK")), "{end:?}");
    prro::db::invariant_scan::assert_clean(lane.db()).await;
}

/// The offline SALE of the outage under the same action. Its request was closed `DONE` when the
/// receipt was issued offline (the inbox reaper, over an outage longer than fifteen minutes): the
/// recheck leaves that row as it is, and the delivery confirms the document with it.
#[tokio::test]
async fn an_offline_sale_rechecked_by_a_person_is_delivered_with_its_request_untouched() {
    let mut lane = a_register_that_sells().await;
    lane.link.set(link::LinkState::Refused);
    let a = ask(&mut lane, "SELL", "sale-2", gateway::CASH_SALE).await;
    assert!(a.done(), "{a:?}");
    prro::services::reconciliation::inbox_reaper::sweep(lane.db(), None)
        .await
        .expect("a sweep");
    let request = |lane: &Lane| {
        let pool = lane.db().clone();
        async move {
            sqlx::query_as::<_, (String, Option<String>)>(
                "SELECT status, processed_at FROM ingress_inbox WHERE idempotency_key = 'sale-2'",
            )
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    let was = request(&lane).await;
    assert_eq!(was.0, "DONE", "fixture");
    lane.link.drop_at(5, true);
    lane.ticks(1).await;
    lane.link.set(link::LinkState::Up);
    lane.link
        .set_read_fault(gateway::FNS[0], FaultKind::SomebodyElses, 1);
    lane.reboot().await;
    lane.link.clear_read_faults();
    let after = docs(&lane).await;
    assert!(
        after
            .last()
            .is_some_and(|d| d.ends_with(":SELL:REQUIRES_MANUAL_RECONCILIATION")),
        "fixture: {after:?}"
    );
    assert_eq!(request(&lane).await, was, "fixture");

    let document_id: String = sqlx::query_scalar(
        "SELECT lower(hex(fd.document_id)) FROM fiscal_documents fd \
         JOIN ingress_inbox i ON i.request_id = fd.request_id \
         WHERE i.idempotency_key = 'sale-2'",
    )
    .fetch_one(lane.db())
    .await
    .unwrap();
    let pressed = lane
        .press(prro::operator_actions::ActionRequest::RecheckDocument {
            fiscal_number: gateway::FNS[0].into(),
            document_id,
        })
        .await
        .expect("no kill");
    assert_eq!(pressed.exit_code, 0, "{pressed:?}");
    assert!(
        pressed.report.contains("reason=LEFT_TO_OFFLINE_DELIVERY "),
        "{pressed:?}"
    );
    let payload: String = sqlx::query_scalar(
        "SELECT event_payload_json FROM audit_log \
         WHERE event_type = 'OPERATOR_DOCUMENT_RECHECK_REQUESTED'",
    )
    .fetch_one(lane.db())
    .await
    .unwrap();
    assert!(payload.contains(r#""request_reopened":false"#), "{payload}");

    lane.ticks(10).await;
    let end = docs(&lane).await;
    assert_eq!(mode(&lane).await, "ONLINE", "{end:?}");
    assert!(end.iter().all(|d| d.ends_with(":ACK")), "{end:?}");
    assert_eq!(request(&lane).await, was, "the request row is untouched");
    prro::db::invariant_scan::assert_clean(lane.db()).await;
}

// ─── directed ─────────────────────────────────────────────────────────────────────

/// Register 0's answered request, which must have been answered at all.
async fn ask(lane: &mut Lane, command: &str, idem: &str, payload: &str) -> gateway::Answer {
    lane.pos(0, command, idem, payload).await.expect("no kill")
}

/// What the askers of the distorted questions did since the last look: `(asker, what it did)`.
async fn did(lane: &Lane) -> Vec<(&'static str, String)> {
    lane.link.close_reads().await;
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

/// Every document of register 0: `lnd:type:state`.
async fn docs(lane: &Lane) -> Vec<String> {
    gateway::ledger(lane.db(), gateway::FNS[0])
        .await
        .iter()
        .map(|d| format!("{}:{}:{}", d.lnd, d.doc_type, d.state))
        .collect()
}

async fn mode(lane: &Lane) -> String {
    gateway::node_mode(lane.db(), gateway::FNS[0]).await
}

/// Print where register 0 stands: its mode, its documents, an answer to its program.
async fn say(lane: &Lane, when: &str, answer: Option<&gateway::Answer>) {
    let answer = answer.map_or(String::new(), |a| {
        format!("answered {} {}; ", a.status, a.code)
    });
    let (mode, docs) = (mode(lane).await, docs(lane).await);
    eprintln!("TRACE LASTS {when}: {answer}{mode} {docs:?}");
}

/// How long each finding lasts, on true answers from then on (printed: `TRACE LASTS`). Asserted is
/// only what must stay true: a late or empty answer to a start or to a tick stops nothing (it was
/// READ-4, READ-2 and READ-12), a sale whose own confirmation was broken is "in progress" and is done
/// by the loops, and a late answer at the drain's confirm heals by itself. What a finding does wrong
/// is not pinned here.
#[tokio::test]
async fn how_long_a_finding_lasts() {
    let fn_id = gateway::FNS[0];

    // It was READ-4: the start's tip guard blocked the register until the next start.
    for kind in [FaultKind::Lag(1), FaultKind::EmptyAnswer] {
        let told = kind.label();
        let mut lane = a_register_that_sells().await;
        lane.link.set_read_fault(fn_id, kind, 1);
        lane.reboot().await;
        say(&lane, &format!("{told}, after the start"), None).await;
        assert_eq!(mode(&lane).await, "ONLINE", "{told}");
        let a = ask(&mut lane, "SELL", "sale-2", gateway::CASH_SALE).await;
        say(&lane, &format!("{told}, a sale at once"), Some(&a)).await;
        assert!(a.done(), "{told}: {a:?}");
    }

    // The sale's own confirmation (it was READ-1 / READ-11, PRRO_GATE-dhll: refused for good, its
    // document at KVT2 for good, the shift's Z refused): in progress, done by the loops, and the Z.
    for kind in [FaultKind::Lag(1), FaultKind::EmptyAnswer] {
        let told = kind.label();
        let mut lane = a_register_that_sells().await;
        lane.link.set_read_fault(fn_id, kind, 1);
        for when in ["the sale", "its replay at once"] {
            let a = ask(&mut lane, "SELL", "sale-2", gateway::CASH_SALE).await;
            say(&lane, &format!("{told}, {when}"), Some(&a)).await;
            assert_eq!((a.status, a.code.as_str()), (202, "IN_PROGRESS"), "{told}");
        }
        lane.ticks(3).await;
        let a = ask(&mut lane, "SELL", "sale-2", gateway::CASH_SALE).await;
        say(&lane, &format!("{told}, three rounds later"), Some(&a)).await;
        assert!(a.done(), "{told}: {a:?}");
        let a = ask(&mut lane, "Z_REPORT", "z-1", gateway::NO_GOODS).await;
        say(&lane, &format!("{told}, the shift's Z"), Some(&a)).await;
        assert!(a.done(), "{told}: {a:?}");
    }

    // It was READ-2 / READ-12: the document in manual reconciliation, the next start blocked.
    for (kind, sale_after) in [
        (FaultKind::Lag(1), false),
        (FaultKind::Lag(1), true),
        (FaultKind::EmptyAnswer, false),
        (FaultKind::EmptyAnswer, true),
    ] {
        let told = kind.label();
        let mut lane = a_register_that_sells().await;
        lane.link.set_read_fault(fn_id, FaultKind::Silent, 1);
        ask(&mut lane, "SELL", "sale-2", gateway::CASH_SALE).await;
        lane.link.set_read_fault(fn_id, kind, 1);
        lane.ticks(1).await;
        say(&lane, &format!("{told}, after the tick"), None).await;
        let a = ask(&mut lane, "SELL", "sale-2", gateway::CASH_SALE).await;
        say(&lane, &format!("{told}, the sale's replay"), Some(&a)).await;
        if sale_after {
            let a = ask(&mut lane, "SELL", "sale-3", gateway::CASH_SALE).await;
            say(&lane, &format!("{told}, one more sale"), Some(&a)).await;
            assert!(a.done(), "{told}: {a:?}");
        }
        lane.reboot().await;
        lane.ticks(3).await;
        say(&lane, &format!("{told}, a start, three rounds"), None).await;
        let end = docs(&lane).await;
        assert_eq!(mode(&lane).await, "ONLINE", "{told}: {end:?}");
        assert!(
            end.iter().all(|d| d.ends_with(":ACK")),
            "{told}, one more sale {sale_after}: {end:?}"
        );
    }

    // The drain's confirm told something late, five times running.
    for kind in [FaultKind::Lag(1), FaultKind::EmptyAnswer] {
        for calls in [1, 2, 5] {
            let mut lane = a_register_that_sells().await;
            lane.link.set(link::LinkState::Refused);
            ask(&mut lane, "SELL", "sale-2", gateway::CASH_SALE).await;
            lane.link.set(link::LinkState::Up);
            lane.link.set_read_fault(fn_id, kind, calls);
            let mut rounds = 0;
            while mode(&lane).await != "ONLINE" && rounds < 90 {
                lane.ticks(1).await;
                rounds += 1;
            }
            let label = kind.label();
            let when = format!("the drain's confirm, {label} x {calls}, {rounds} rounds later");
            say(&lane, &when, None).await;
            assert_eq!(mode(&lane).await, "ONLINE", "{when}");
        }
    }
}

/// The same (printed: `TRACE LASTS`) of a DRAINED document whose confirmation was lost — the
/// session's BEGIN, the sale, the session's END — when a start asks about it: told the truth, told
/// something late. Asserted: either way no document goes to manual reconciliation and the register
/// sells.
#[tokio::test]
async fn how_long_a_finding_over_a_drained_document_lasts() {
    let fn_id = gateway::FNS[0];
    for (what, call) in [("BEGIN", 3), ("sale", 5), ("END", 7)] {
        for late in [false, true] {
            let mut lane = a_register_that_sells().await;
            lane.link.set(link::LinkState::Refused);
            ask(&mut lane, "SELL", "sale-2", gateway::CASH_SALE).await;
            lane.link.drop_at(call, true);
            lane.ticks(1).await;
            let about = format!("the {what}, late {late}:");
            say(&lane, &format!("{about} its confirm lost"), None).await;
            lane.link.set(link::LinkState::Up);
            if late {
                lane.link.set_read_fault(fn_id, FaultKind::Lag(1), 1);
            }
            lane.reboot().await;
            say(&lane, &format!("{about} after the start"), None).await;
            did(&lane).await;
            lane.link.set_read_fault(fn_id, FaultKind::Unopenable, 1);
            lane.ticks(1).await;
            let asked = did(&lane).await;
            say(&lane, &format!("{about} a round, {asked:?}"), None).await;
            lane.link.clear_read_faults();
            lane.ticks(89).await;
            say(&lane, &format!("{about} ninety rounds"), None).await;
            let a = ask(&mut lane, "SELL", "sale-3", gateway::CASH_SALE).await;
            say(&lane, &format!("{about} a sale"), Some(&a)).await;
            lane.reboot().await;
            lane.ticks(5).await;
            say(&lane, &format!("{about} one more start"), None).await;
            lane.link.set(link::LinkState::Refused);
            let a = ask(&mut lane, "SELL", "sale-4", gateway::CASH_SALE).await;
            say(&lane, &format!("{about} a sale, the link down"), Some(&a)).await;
            let docs = docs(&lane).await;
            assert!(a.done(), "{about} {a:?}");
            assert!(!docs.iter().any(|d| d.contains("MANUAL")), "{docs:?}");
        }
    }
    // Three starts running, the first and the third told something late. (The first used to send the
    // document to manual reconciliation, the second to block the register over it.)
    for (what, call) in [("BEGIN", 3), ("sale", 5)] {
        let mut lane = a_register_that_sells().await;
        lane.link.set(link::LinkState::Refused);
        ask(&mut lane, "SELL", "sale-2", gateway::CASH_SALE).await;
        lane.link.drop_at(call, true);
        lane.ticks(1).await;
        lane.link.set(link::LinkState::Up);
        lane.link.set_read_fault(fn_id, FaultKind::Lag(1), 1);
        lane.reboot().await;
        lane.reboot().await;
        say(&lane, &format!("the {what}, two starts"), None).await;
        lane.link.set_read_fault(fn_id, FaultKind::Lag(1), 5);
        lane.reboot().await;
        lane.link.clear_read_faults();
        say(&lane, &format!("the {what}, a third, told late"), None).await;
        let from: i64 = sqlx::query_scalar("SELECT COALESCE(MAX(audit_id), 0) FROM audit_log")
            .fetch_one(lane.db())
            .await
            .unwrap();
        lane.ticks(3).await;
        for row in held_rows(&lane, from).await {
            eprintln!("TRACE LASTS     {row}");
        }
        lane.ticks(87).await;
        let a = ask(&mut lane, "SELL", "sale-3", gateway::CASH_SALE).await;
        say(
            &lane,
            &format!("the {what}, ninety rounds, a sale"),
            Some(&a),
        )
        .await;
    }
}

/// "No document" in the shape production's client gives (OK, an empty id) and in the shape the test
/// doubles give (`Err(NotFound)`): the same question by the same caller over the same ledger. EVERY
/// caller does the same with both, and the start's callers and the tick's SENT probe stop nothing
/// (rule G4 of the one reading of the tax service's answer).
#[tokio::test]
async fn no_document_the_two_shapes_and_what_each_caller_does() {
    let shapes = [FaultKind::EmptyAnswer, FaultKind::NotFoundOfTheDoubles];
    let mut rows: Vec<String> = Vec::new();
    // What every caller did, by shape: the scene, the caller, what it did.
    let mut given: [Vec<(String, &'static str, String)>; 2] = [Vec::new(), Vec::new()];
    for (shape, given) in shapes.into_iter().zip(&mut given) {
        let fn_id = gateway::FNS[0];
        // Every scene must have reached the asker it is about.
        let mut put = |at: &str, asker: &str, seen: Vec<(&'static str, String)>| {
            assert!(
                seen.iter().any(|(caller, _)| caller.starts_with(asker)),
                "{at}: the broken answer was not given to {asker}: {seen:?}"
            );
            for (caller, what) in seen {
                rows.push(format!("{} | {at} | {caller} | {what}", shape.label()));
                given.push((at.to_string(), caller, what));
            }
        };
        // The start over a confirmed tip, then the next start.
        let mut lane = a_register_that_sells().await;
        lane.link.set_read_fault(fn_id, shape, 1);
        lane.reboot().await;
        put(
            "the start, the tip ACK",
            "start: tip guard",
            did(&lane).await,
        );
        // The start over a tip SENT (its confirmation was silent).
        let mut lane = a_register_that_sells().await;
        lane.link.set_read_fault(fn_id, FaultKind::Silent, 1);
        ask(&mut lane, "SELL", "sale-2", gateway::CASH_SALE).await;
        did(&lane).await;
        lane.link.set_read_fault(fn_id, shape, 5);
        lane.reboot().await;
        put(
            "the start, the tip SENT",
            "start: SENT probe",
            did(&lane).await,
        );
        // The convergence's tick over the same.
        let mut lane = a_register_that_sells().await;
        lane.link.set_read_fault(fn_id, FaultKind::Silent, 1);
        ask(&mut lane, "SELL", "sale-2", gateway::CASH_SALE).await;
        did(&lane).await;
        lane.link.set_read_fault(fn_id, shape, 1);
        lane.ticks(1).await;
        put(
            "the tick, a document SENT",
            "tick: SENT probe",
            did(&lane).await,
        );
        // The inline confirm.
        let mut lane = a_register_that_sells().await;
        lane.link.set_read_fault(fn_id, shape, 1);
        let a = ask(&mut lane, "SELL", "sale-2", gateway::CASH_SALE).await;
        let mut seen = did(&lane).await;
        for s in &mut seen {
            s.1 = format!("{} + answered {} {}", s.1, a.status, a.code);
        }
        put("a sale", "inline confirm", seen);
        // The drain's confirm.
        let mut lane = a_register_that_sells().await;
        lane.link.set(link::LinkState::Refused);
        ask(&mut lane, "SELL", "sale-2", gateway::CASH_SALE).await;
        lane.link.set(link::LinkState::Up);
        lane.link.set_read_fault(fn_id, shape, 1);
        lane.ticks(1).await;
        put("the drain", "drain: confirm fresh", did(&lane).await);
        // ... and asked again by its next pass.
        let mut lane = a_register_that_sells().await;
        lane.link.set(link::LinkState::Refused);
        ask(&mut lane, "SELL", "sale-2", gateway::CASH_SALE).await;
        lane.link.set(link::LinkState::Up);
        lane.link.set_read_fault(fn_id, shape, 2);
        lane.ticks(2).await;
        put(
            "the drain's next pass",
            "drain: confirm replay",
            did(&lane).await.split_off(1),
        );
        // The held resolver over a drain hold the service does hold.
        let mut lane = a_register_that_sells().await;
        lane.link.set(link::LinkState::Refused);
        ask(&mut lane, "SELL", "sale-2", gateway::CASH_SALE).await;
        lane.link.drop_at(2, true);
        lane.ticks(1).await;
        lane.link.set(link::LinkState::Up);
        lane.link.set_read_fault(fn_id, shape, 1);
        lane.ticks(8).await;
        put(
            "the held resolver, a drain hold",
            "held probe",
            did(&lane).await,
        );
        let end = mode(&lane).await;
        rows.push(format!(
            "{} | ... and eight rounds later the register is {end}",
            shape.label(),
        ));
        given.push(("eight rounds later".into(), "the register", end));
    }
    // The truth itself, no fault: the register's FIRST document — a shift open, online: a first
    // shift is never opened offline (auto_entry, ShiftNotOpened) — was lost before the service took
    // it: the service holds no document of the register when the held probe asks. Either way the
    // opening is sent again and taken, once.
    for production in [true, false] {
        let mut lane = Lane::new(1).await;
        if production {
            lane.link.speak_as_production();
        }
        let fn_id = gateway::FNS[0];
        lane.link.drop_at(1, false);
        let a = ask(&mut lane, "SHIFT_OPEN", "open-1", gateway::NO_GOODS).await;
        assert!(!a.done(), "{a:?}");
        assert!(lane.link.peer(fn_id).wire_issues().is_empty());
        let from: i64 = sqlx::query_scalar("SELECT COALESCE(MAX(audit_id), 0) FROM audit_log")
            .fetch_one(lane.db())
            .await
            .unwrap();
        lane.link.set(link::LinkState::Up);
        lane.ticks(30).await;
        assert_eq!(
            (
                mode(&lane).await.as_str(),
                lane.link.peer(fn_id).wire_issues().len()
            ),
            ("ONLINE", 1),
            "the truth, production's shape: {production}"
        );
        rows.push(format!(
            "THE TRUTH, {} | the held resolver, the service holds nothing | 30 rounds later the \
             register is {}, the service holds {} documents",
            if production {
                "OK with an empty id"
            } else {
                "Err(NotFound)"
            },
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
    let [empty, not_found] = &given;
    assert_eq!(empty, not_found, "the two shapes of \"no document\"");
    assert!(
        (empty.iter())
            .filter(|(_, caller, _)| caller.starts_with("start: ")
                || caller.starts_with("tick: SENT probe"))
            .all(|(_, _, what)| what == "held" || what == "re-asked"),
        "{empty:?}"
    );
}

// ─── one reading for every caller ─────────────────────────────────────────────────────

/// What a caller asks about, as far as the kind of the reading depends on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AsksAbout {
    /// A document that carries the tax service's number, the latest one it took.
    Numbered,
    /// A document held after a lost answer: no number known here; the tax service took it last.
    Held,
    /// The register's tip.
    Tip,
    /// A numbered document with ONE newer document of ours taken after it.
    OvertakenByOne,
    /// The first undelivered offline document, issued while an online sale's answer was unknown: it
    /// chains from what that sale chains from, and the sale is the tax service's latest check.
    NotSentOverATakenSale,
}

/// The kind of the reading (`Reading::name`) of an answer under `fault` — by the answer and by what
/// is asked about, never by who asks. The register took two sales before the document asked about.
fn kind_of(fault: FaultKind, about: AsksAbout) -> &'static str {
    use AsksAbout::{Held, NotSentOverATakenSale, Numbered, OvertakenByOne, Tip};
    match (fault, about) {
        (FaultKind::Silent, _) => "no_answer",
        (FaultKind::Indeterminate | FaultKind::ServerError | FaultKind::Undecodable, _) => {
            "says_nothing"
        }
        // The content cannot be opened: the number decides, where one is known here.
        (FaultKind::Unopenable, Numbered | Tip) => "this",
        (FaultKind::Unopenable, Held) => "says_nothing",
        (FaultKind::Unopenable, OvertakenByOne) => "own_later",
        // The number is the taken sale's, an older document of ours.
        (FaultKind::Unopenable, NotSentOverATakenSale) => "own_behind",
        (FaultKind::Lag(1), Numbered | Held | NotSentOverATakenSale) => "predecessor",
        // The tip has no predecessor.
        (FaultKind::Lag(1), Tip) => "own_behind",
        (FaultKind::Lag(1), OvertakenByOne) => "this",
        (FaultKind::Lag(_), OvertakenByOne) => "predecessor",
        (FaultKind::Lag(_), _) => "own_behind",
        (FaultKind::EmptyAnswer | FaultKind::NotFoundOfTheDoubles, _) => "empty",
        (FaultKind::SomebodyElses, _) => "foreign",
        (FaultKind::StatusSaysOffline, _) => unreachable!("a `statusRro` answer"),
    }
}

/// How the lane brings a caller to its question.
#[derive(Debug, Clone, Copy)]
enum Scene {
    /// A start over a confirmed tip.
    Start,
    /// A start over a register blocked by somebody else's check.
    StartBlocked,
    /// A sale's own confirmation.
    Sale,
    /// A start, or rounds of the loops, over an online sale left `SENT`.
    StartOverASentSale,
    RoundsOverASentSale,
    /// An online sale resting `KVT1`, one more sale after it, rounds.
    RoundsOverAnOvertakenSale,
    /// An outage with a sale, rounds with the link back.
    Drain,
    /// ... the first confirmation told nothing it could use.
    DrainAskedAgain,
    /// ... the BEGIN's confirmation lost, a start in between: the BEGIN rests `KVT1`.
    DrainOverAReceipt,
    /// An online sale whose answer was lost; rounds.
    HeldSale,
    /// ... and a sale sold offline over it before the link came back; rounds.
    HeldSaleSoldOver,
    /// An offline sale the drain holds after a lost answer; rounds; «Передати ще раз»; a ruling.
    HeldByTheDrain,
    HeldByTheDrainRetried,
    HeldByTheDrainRuled,
    /// ... and the tax service first says it never came: it is sent again and refused as a copy.
    HeldByTheDrainSentAgain,
}

/// Every asker of the lane's list, by the beginning of its name: the scene, what it asks about.
/// `None` — the lane cannot give it a broken `lastChk`; the reason is the comment.
const DRIVEN: &[(&str, Option<(Scene, AsksAbout)>)] = &[
    (
        "start: tip recheck",
        Some((Scene::StartBlocked, AsksAbout::Tip)),
    ),
    ("start: tip guard", Some((Scene::Start, AsksAbout::Tip))),
    (
        "held resolver: SENT probe after its acceptance",
        Some((Scene::HeldSale, AsksAbout::Numbered)),
    ),
    (
        "held resolver: confirm after its acceptance",
        Some((Scene::HeldSale, AsksAbout::Numbered)),
    ),
    (
        "tick: KVT1 newer-chain check",
        Some((Scene::RoundsOverAnOvertakenSale, AsksAbout::OvertakenByOne)),
    ),
    (
        "tick: SENT probe",
        Some((Scene::RoundsOverASentSale, AsksAbout::Numbered)),
    ),
    (
        "tick: confirm re-entry",
        Some((Scene::RoundsOverASentSale, AsksAbout::Numbered)),
    ),
    (
        "start: SENT probe",
        Some((Scene::StartOverASentSale, AsksAbout::Numbered)),
    ),
    (
        "drain: its look before the first send",
        Some((Scene::HeldSaleSoldOver, AsksAbout::NotSentOverATakenSale)),
    ),
    (
        "drain: confirm fresh, the session END",
        Some((Scene::Drain, AsksAbout::Numbered)),
    ),
    (
        "drain: confirm fresh (",
        Some((Scene::Drain, AsksAbout::Numbered)),
    ),
    (
        "drain: confirm replay",
        Some((Scene::DrainAskedAgain, AsksAbout::Numbered)),
    ),
    (
        "drain: confirm re-entry",
        Some((Scene::DrainOverAReceipt, AsksAbout::Numbered)),
    ),
    ("inline confirm", Some((Scene::Sale, AsksAbout::Numbered))),
    (
        "operator: retry-delivery",
        Some((Scene::HeldByTheDrainRetried, AsksAbout::Held)),
    ),
    (
        "operator: a ruling",
        Some((Scene::HeldByTheDrainRuled, AsksAbout::Held)),
    ),
    (
        "held resolver: asked again after a refused copy",
        Some((Scene::HeldByTheDrainSentAgain, AsksAbout::Held)),
    ),
    ("held probe", Some((Scene::HeldByTheDrain, AsksAbout::Held))),
    // It asks `statusRro` alone, which is not a question about a check.
    ("return-online probe", None),
];

/// The gateway's own lines about its readings and the link's about its broken answers, in this
/// thread, while the guard lives.
#[derive(Clone, Default)]
struct Readings(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for Readings {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Readings {
    fn watch() -> (Self, tracing::subscriber::DefaultGuard) {
        let readings = Readings::default();
        let writer = readings.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_env_filter(
                "off,read_fault=debug,\
                 prro::services::reconciliation::tax_answer_rows=debug",
            )
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .finish();
        (readings, tracing::subscriber::set_default(subscriber))
    }

    /// The kind `caller` read in the last broken answer given to it; `Err` — what was said.
    fn of(&self, caller: &str) -> Result<String, String> {
        let said = String::from_utf8(self.0.lock().unwrap().clone()).unwrap();
        let field = |line: &str, name: &str| {
            let (_, after) = line.split_once(&format!("{name}=\""))?;
            Some(after.split('"').next()?.to_string())
        };
        let lines: Vec<&str> = said.lines().collect();
        (lines.iter())
            .rposition(|l| field(l, "asker").as_deref() == Some(caller))
            .and_then(|at| lines[at + 1..].first().and_then(|l| field(l, "reading")))
            .ok_or(said)
    }
}

/// Bring `caller` to its question by `scene` and answer it under `fault`.
async fn ask_through(scene: Scene, caller: &'static str, fault: FaultKind) -> Lane {
    use prro::operator_actions::ActionRequest;
    let fn_id = gateway::FNS[0];
    let mut lane = a_register_that_sells().await;
    let a = ask(&mut lane, "SELL", "sale-1b", gateway::CASH_SALE).await;
    assert!(a.done(), "{a:?}");
    let link = lane.link.clone();
    let sale_left_sent = matches!(
        scene,
        Scene::StartOverASentSale | Scene::RoundsOverASentSale | Scene::RoundsOverAnOvertakenSale
    );
    if sale_left_sent {
        link.set_read_fault(fn_id, FaultKind::Silent, 1);
        ask(&mut lane, "SELL", "sale-2", gateway::CASH_SALE).await;
    }
    let outage = matches!(
        scene,
        Scene::Drain
            | Scene::DrainAskedAgain
            | Scene::DrainOverAReceipt
            | Scene::HeldByTheDrain
            | Scene::HeldByTheDrainRetried
            | Scene::HeldByTheDrainRuled
            | Scene::HeldByTheDrainSentAgain
    );
    if outage {
        link.set(link::LinkState::Refused);
        let a = ask(&mut lane, "SELL", "sale-2", gateway::CASH_SALE).await;
        assert!(a.done(), "{a:?}");
    }
    let held_by_the_drain = matches!(
        scene,
        Scene::HeldByTheDrain
            | Scene::HeldByTheDrainRetried
            | Scene::HeldByTheDrainRuled
            | Scene::HeldByTheDrainSentAgain
    );
    if held_by_the_drain {
        link.drop_at(2, true); // the BEGIN's send
        lane.ticks(1).await;
        link.set(link::LinkState::Up);
    }
    match scene {
        Scene::Start => {
            link.break_answer_to(caller, fault);
            lane.reboot().await;
        }
        Scene::StartBlocked => {
            link.set_read_fault(fn_id, FaultKind::SomebodyElses, 1);
            lane.reboot().await;
            assert_eq!(mode(&lane).await, "BLOCKED", "fixture");
            link.break_answer_to(caller, fault);
            lane.reboot().await;
        }
        Scene::Sale => {
            link.break_answer_to(caller, fault);
            ask(&mut lane, "SELL", "sale-2", gateway::CASH_SALE).await;
        }
        Scene::StartOverASentSale => {
            link.break_answer_to(caller, fault);
            lane.reboot().await;
        }
        Scene::RoundsOverASentSale => {
            link.break_answer_to(caller, fault);
            lane.ticks(3).await;
        }
        Scene::RoundsOverAnOvertakenSale => {
            let reentry = read_fault::callers()
                .find(|c| c.starts_with("tick: confirm re-entry"))
                .unwrap();
            link.break_answer_to(reentry, FaultKind::Silent);
            lane.ticks(1).await;
            assert_eq!(link.answers_kept(), 0, "fixture");
            let a = ask(&mut lane, "SELL", "sale-3", gateway::CASH_SALE).await;
            assert!(a.done(), "{a:?}");
            link.break_answer_to(caller, fault);
            lane.ticks(3).await;
        }
        Scene::Drain => {
            link.set(link::LinkState::Up);
            link.break_answer_to(caller, fault);
            lane.ticks(3).await;
        }
        Scene::DrainAskedAgain => {
            link.set(link::LinkState::Up);
            link.set_read_fault(fn_id, FaultKind::EmptyAnswer, 1);
            lane.ticks(1).await;
            link.break_answer_to(caller, fault);
            lane.ticks(8).await;
        }
        Scene::DrainOverAReceipt => {
            link.drop_at(3, true);
            lane.ticks(1).await;
            link.set(link::LinkState::Up);
            lane.reboot().await;
            link.break_answer_to(caller, fault);
            lane.ticks(8).await;
        }
        Scene::HeldSale => {
            link.drop_at(1, true);
            ask(&mut lane, "SELL", "sale-2", gateway::CASH_SALE).await;
            link.set(link::LinkState::Up);
            link.break_answer_to(caller, fault);
            lane.ticks(8).await;
        }
        Scene::HeldSaleSoldOver => {
            link.drop_at(1, true);
            ask(&mut lane, "SELL", "sale-2", gateway::CASH_SALE).await;
            link.set(link::LinkState::Refused);
            let a = ask(&mut lane, "SELL", "sale-3", gateway::CASH_SALE).await;
            assert!(a.done(), "{a:?}");
            assert_eq!(mode(&lane).await, "OFFLINE", "fixture");
            link.set(link::LinkState::Up);
            link.break_answer_to(caller, fault);
            lane.ticks(8).await;
        }
        Scene::HeldByTheDrain => {
            link.break_answer_to(caller, fault);
            lane.ticks(8).await;
        }
        Scene::HeldByTheDrainSentAgain => {
            let probe = read_fault::callers()
                .find(|c| c.starts_with("held probe"))
                .unwrap();
            // The answer to the probe is late round after round, until the resend's window has passed
            // and the copy is refused.
            link.break_answer_to(caller, fault);
            for _ in 0..8 {
                match link.answers_kept() {
                    0 => break,
                    1 => link.break_answer_to(probe, FaultKind::Lag(1)),
                    _ => {} // the probe was not asked in the last round
                }
                lane.ticks(1).await;
            }
        }
        Scene::HeldByTheDrainRetried => {
            link.break_answer_to(caller, fault);
            let action = ActionRequest::RetryDelivery {
                fiscal_number: fn_id.into(),
            };
            lane.press(action).await.expect("no kill");
        }
        Scene::HeldByTheDrainRuled => {
            link.break_answer_to(caller, fault);
            let reservation_id: String = sqlx::query_scalar(
                "SELECT lower(hex(active_delivery_reservation_id)) FROM node_state \
                 WHERE fiscal_number = ?",
            )
            .bind(fn_id)
            .fetch_one(lane.db())
            .await
            .unwrap();
            let action = ActionRequest::ResolveOperatorPending {
                fiscal_number: fn_id.into(),
                reservation_id,
                resolution: "not-accepted-offline".into(),
                accepted_fiscal_number: None,
                mac_seed: None,
            };
            lane.press(action).await.expect("no kill");
        }
    }
    lane
}

/// **One reading for every caller** (the operator's rule of 2026-12-26: one question, one
/// definition). Each asker of the lane's list is given each broken answer of the lane; the KIND it
/// reads is [`kind_of`]'s, which knows nothing of the asker. What the asker then DOES may differ. An
/// asker that classifies an answer by itself writes no reading, or another one: red. An asker the
/// lane does not know stops the link (`LANE BUG`), one it knows and this test does not is red below.
#[tokio::test]
async fn every_caller_reads_the_same_kind_in_the_same_broken_answer() {
    let mut red: Vec<String> = Vec::new();
    for caller in read_fault::callers() {
        let mut named = DRIVEN.iter().filter(|(name, _)| caller.starts_with(name));
        let (_, driven) = (named.next())
            .unwrap_or_else(|| panic!("{caller}: neither driven nor listed with a reason"));
        assert!(named.next().is_none(), "{caller}: listed twice");
        let Some((scene, about)) = *driven else {
            continue;
        };
        let checks = read_fault::KINDS
            .into_iter()
            .filter(|kind| *kind != FaultKind::StatusSaysOffline) // a `statusRro` answer
            // Not generated by the lane: the other shape of "no document", a foreign check.
            .chain([FaultKind::NotFoundOfTheDoubles, FaultKind::SomebodyElses]);
        for fault in checks {
            let (readings, _watching) = Readings::watch();
            let lane = ask_through(scene, caller, fault).await;
            let what = format!("{caller} | {} | {about:?}", fault.label());
            if lane.link.answers_kept() > 0 {
                red.push(format!("{what}: never asked — {:?}", docs(&lane).await));
                continue;
            }
            match readings.of(caller) {
                Ok(kind) if kind == kind_of(fault, about) => {}
                Ok(kind) => red.push(format!("{what}: read as {kind}")),
                Err(said) => red.push(format!("{what}: no reading — {said}")),
            }
        }
    }
    assert!(red.is_empty(), "\n{}", red.join("\n"));
}
