//! The invariant fuzzer's LINK lane (bd `PRRO_GATE-1v1`, lane 1): a shop with a bad link and a PC
//! that restarts. Its own test binary — it shares nothing of the main fuzzer's model or
//! interpreter: it drives the gateway through the ingress, as a POS does, and the supervisor's real
//! loops, against the realistic simulated tax server (`PeerLedger` with `ServerRules::REALISTIC`).
//!
//! The pieces:
//! - [`link`] — ONE link object of the case in front of the server (one per register, alive for
//!   the whole case): its states `Up`, `Refused`, `Silent`, `HalfOpen`, the drop mark (the link
//!   breaks at the n-th wire call, the request taken or not) and the kill mark (the gateway's
//!   process dies at the n-th wire call);
//! - [`gateway`] — one to three registers in one gateway process: the POS's requests through the
//!   real ingress and write path (the automatic offline entry reading the link), rounds of the
//!   supervisor's real loops (one minute of every clock each), a clean restart and a kill, each
//!   followed by the supervisor's own start.
//!
//! This file holds the directed tests that prove the plumbing.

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
// The "read answers" lane's parts (`tests/invariant_fuzzer_reads.rs`): the shared harness names them.
#[path = "invariant_fuzzer_link/read_fault.rs"]
mod read_fault;
#[path = "invariant_fuzzer_link/reads.rs"]
mod reads;

use gateway::{ledger, node_mode, scan, Lane, CASH_SALE, NO_GOODS};
use lane::{fuzz_cases, link_cases};
use link::{CallKind, LinkState};
use proptest::prelude::*;
use proptest::test_runner::{FileFailurePersistence, TestRunner};

/// Is a reach counter at zero a failure of the run — decided here only. From 256 NEW cases on it
/// is (a generator defect); on a smaller sample (a PR's 64) a rare counter may miss by chance, so
/// a zero is only marked in the printed summary. (By [`link_cases`] that is `FUZZ_CASES` ≥ 1024.)
fn reach_is_demanded(new_cases: u32) -> bool {
    new_cases >= 256
}

/// The two values that matter and the floor; which of them demand every reach counter.
#[test]
fn link_cases_a_quarter_on_a_pr_and_all_of_them_nightly() {
    assert_eq!(link_cases(256), 64);
    assert_eq!(link_cases(64), 32);
    assert_eq!(link_cases(1023), 255);
    assert_eq!(link_cases(1024), 1024);
    assert_eq!(link_cases(4096), 4096);
    assert!(!reach_is_demanded(link_cases(256)));
    assert!(!reach_is_demanded(255));
    assert!(reach_is_demanded(256));
    assert!(reach_is_demanded(link_cases(4096)));
}

/// Run the lane over `strategy`'s cases (`(registers, ops)`), its regressions in `file`; print
/// the lane's statistics at the end, pass or fail.
fn harness(
    title: &str,
    strategy: impl Strategy<Value = (usize, Vec<lane::Op>)>,
    file: &'static str,
) {
    let cases = link_cases(fuzz_cases());
    let config = ProptestConfig {
        cases,
        failure_persistence: Some(Box::new(FileFailurePersistence::Direct(file))),
        max_shrink_iters: 48,
        ..ProptestConfig::default()
    };
    let mut runner = TestRunner::new(config);
    let result = runner.run(&strategy, |(regs, ops)| {
        lane::run_case(regs, &ops);
        Ok(())
    });
    let not_reached = lane::print_stats(title, cases, fuzz_cases());
    if let Err(e) = result {
        panic!("{title}: {e}");
    }
    assert!(
        not_reached.is_empty() || !reach_is_demanded(cases),
        "\nTRACE {title}: REACH — not reached once in {cases} new cases (a generator defect): \
         {not_reached:?}"
    );
}

/// The link lane, one register.
#[test]
fn harness_link() {
    harness(
        "harness_link",
        lane::case(1).prop_map(|ops| (1, ops)),
        concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/invariant_fuzzer_link.regressions"
        ),
    );
}

/// The link lane, two or three registers in one gateway, one link.
#[test]
fn harness_link_multi_fn() {
    harness(
        "harness_link_multi_fn",
        (2..=3usize).prop_flat_map(|regs| lane::case(regs).prop_map(move |ops| (regs, ops))),
        concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/invariant_fuzzer_link.multi.regressions"
        ),
    );
}

/// The link lane with the tax service taking a register off its books, or saying so by mistake
/// (`lane::registration`): one to three registers in one gateway, one link.
#[test]
fn harness_link_registration() {
    let cases = link_cases(fuzz_cases());
    let config = ProptestConfig {
        cases,
        failure_persistence: Some(Box::new(FileFailurePersistence::Direct(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/invariant_fuzzer_link.registration.regressions"
        )))),
        max_shrink_iters: 48,
        ..ProptestConfig::default()
    };
    let strategy = (1..=3usize)
        .prop_flat_map(|regs| lane::registration::case(regs).prop_map(move |ops| (regs, ops)));
    let result = TestRunner::new(config).run(&strategy, |(regs, ops)| {
        lane::run_case(regs, &ops);
        Ok(())
    });
    // The lane's own counters are its own harnesses' to demand.
    lane::print_stats("harness_link_registration", cases, fuzz_cases());
    let not_reached = lane::registration::print_registration();
    if let Err(e) = result {
        panic!("harness_link_registration: {e}");
    }
    assert!(
        not_reached.is_empty() || !reach_is_demanded(cases),
        "\nTRACE harness_link_registration: REACH — not reached once in {cases} new cases (a \
         generator defect): {not_reached:?}"
    );
}

/// The 1024-case run's D5 (`harness_link_registration`), shortest form: a mistaken `-13` finds the
/// register stopped over a sale whose answer was lost. The held resolver ends the stop first, and
/// the register is `ONLINE` with the suspicion standing until the next question, minutes later: the
/// settle waits for it, and the register sells.
#[test]
fn a_glitch_over_a_stopped_register_ends_after_its_stop() {
    use lane::registration::Step;
    use lane::{Kind, Op};
    lane::run_case(
        1,
        &[
            // The start's own question is asked here: the next one is ten minutes away.
            Op::Ticks(1),
            Op::DropAt { n: 1, took: true },
            Op::Doc {
                reg: 0,
                kind: Kind::Sale,
            },
            Op::LinkUp,
            Op::Registration(Step::Glitch {
                reg: 0,
                answers: 1,
                questions: true,
            }),
            Op::Registration(Step::Ask { reg: 0 }),
        ],
    );
}

/// The directed twin of `cc 2fc02c7e…` (`harness_link_registration`, P9; the seed draws another
/// story since the generator changed): a shift closed offline, its receipt held by the drain. The
/// process dies on the question of a "not accepted" ruling, so the ruling is never stored; the
/// restart's own pass resends the receipt, it is taken, and the Z behind it is delivered. The shift
/// stays closed: nobody gave its Z up.
#[test]
fn a_ruling_the_process_died_in_gives_up_no_z() {
    use lane::person::Press;
    use lane::{Down, Kind, Op};
    lane::run_case(
        1,
        &[
            Op::Ticks(1),
            Op::LinkDown(Down::Refused),
            Op::Doc {
                reg: 0,
                kind: Kind::Sale,
            },
            Op::ZReport { reg: 0 },
            // The drain's send of the receipt, after the session's BEGIN.
            Op::DropAt { n: 4, took: false },
            Op::Ticks(2),
            Op::LinkUp,
            // Long enough for a resend to be allowed.
            Op::Ticks(4),
            Op::Kill { n: 1, took: true },
            Op::Person {
                reg: 0,
                press: Press::Rule { truthful: true },
            },
        ],
    );
}

/// The link lane with the END of an offline session refused (`lane::session_end`): one to three
/// registers in one gateway, one link.
#[test]
fn harness_link_session_end() {
    let cases = link_cases(fuzz_cases());
    let config = ProptestConfig {
        cases,
        failure_persistence: Some(Box::new(FileFailurePersistence::Direct(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/invariant_fuzzer_link.session_end.regressions"
        )))),
        max_shrink_iters: 48,
        ..ProptestConfig::default()
    };
    let strategy = (1..=3usize)
        .prop_flat_map(|regs| lane::session_end::case(regs).prop_map(move |ops| (regs, ops)));
    let result = TestRunner::new(config).run(&strategy, |(regs, ops)| {
        lane::run_case(regs, &ops);
        Ok(())
    });
    // The lane's own counters are its own harnesses' to demand.
    lane::print_stats("harness_link_session_end", cases, fuzz_cases());
    let not_reached = lane::session_end::print_session_end();
    if let Err(e) = result {
        panic!("harness_link_session_end: {e}");
    }
    assert!(
        not_reached.is_empty() || !reach_is_demanded(cases),
        "\nTRACE harness_link_session_end: REACH — not reached once in {cases} new cases (a \
         generator defect): {not_reached:?}"
    );
}

/// The link lane with a key that signs nothing for one document, then works again
/// (`lane::signing`): one or two registers in one gateway, one link.
#[test]
fn harness_link_signing() {
    let cases = link_cases(fuzz_cases());
    let config = ProptestConfig {
        cases,
        failure_persistence: Some(Box::new(FileFailurePersistence::Direct(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/invariant_fuzzer_link.signing.regressions"
        )))),
        max_shrink_iters: 48,
        ..ProptestConfig::default()
    };
    let strategy = (1..=2usize)
        .prop_flat_map(|regs| lane::signing::case(regs).prop_map(move |ops| (regs, ops)));
    let result = TestRunner::new(config).run(&strategy, |(regs, ops)| {
        lane::run_case(regs, &ops);
        Ok(())
    });
    // The lane's own counters are its own harnesses' to demand.
    lane::print_stats("harness_link_signing", cases, fuzz_cases());
    let not_reached = lane::signing::print_signing();
    if let Err(e) = result {
        panic!("harness_link_signing: {e}");
    }
    assert!(
        not_reached.is_empty() || !reach_is_demanded(cases),
        "\nTRACE harness_link_signing: REACH — not reached once in {cases} new cases (a generator \
         defect): {not_reached:?}"
    );
}

/// The link lane with a shift closed offline beside the next one when a document of the backlog is
/// held — refused by the tax service, or its send lost — and a person rules on it
/// (`lane::boundary`): one or two registers in one gateway, one link.
#[test]
fn harness_link_shift_boundary() {
    let cases = link_cases(fuzz_cases());
    let config = ProptestConfig {
        cases,
        failure_persistence: Some(Box::new(FileFailurePersistence::Direct(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/invariant_fuzzer_link.shift_boundary.regressions"
        )))),
        max_shrink_iters: 48,
        ..ProptestConfig::default()
    };
    let strategy = (1..=2usize)
        .prop_flat_map(|regs| lane::boundary::case(regs).prop_map(move |ops| (regs, ops)));
    let result = TestRunner::new(config).run(&strategy, |(regs, ops)| {
        lane::run_case(regs, &ops);
        Ok(())
    });
    // The lane's own counters are its own harnesses' to demand.
    lane::print_stats("harness_link_shift_boundary", cases, fuzz_cases());
    let not_reached = lane::boundary::print_boundary();
    if let Err(e) = result {
        panic!("harness_link_shift_boundary: {e}");
    }
    assert!(
        not_reached.is_empty() || !reach_is_demanded(cases),
        "\nTRACE harness_link_shift_boundary: REACH — not reached once in {cases} new cases (a \
         generator defect): {not_reached:?}"
    );
}

/// Two days of an outage, the first closed, the second open unless `closed`; the `nth` document of
/// the backlog — 0 the session's BEGIN, 1 and 2 the first day's sales, 3 its Z, 4 the next opening,
/// 5 and 6 the second day's sales, 7 its Z — refused; then the press.
fn ruled_over_a_boundary(closed: bool, nth: usize, press: lane::person::Press) -> Vec<lane::Op> {
    let kinds = [lane::Kind::Sale; 2];
    let mut ops = lane::boundary::outage(0, &kinds, closed, nth, true);
    ops.extend([lane::Op::Person { reg: 0, press }, lane::Op::Ticks(3)]);
    ops
}

const DELIVER_THE_REST: lane::person::Press = lane::person::Press::DeliverRest { truthful: true };
const CANCEL_THE_REST: lane::person::Press = lane::person::Press::Rule { truthful: true };

/// The directed twin of the lane's common case (bd `PRRO_GATE-dary`): a receipt of the shift closed
/// offline, and one of the shift open now, is given up and the rest delivered; "cancel the rest" is
/// refused and that way out taken.
#[test]
fn a_receipt_is_given_up_beside_a_shift_closed_offline() {
    for press in [DELIVER_THE_REST, CANCEL_THE_REST] {
        for nth in [1, 2, 5, 6] {
            lane::run_case(1, &ruled_over_a_boundary(false, nth, press));
        }
    }
    met(&[
        lane::boundary::RECEIPT_GIVEN_UP,
        lane::boundary::Z_NAMES_THE_RECEIPT,
        lane::person::REST_BESIDE_A_DETACHED_SHIFT,
        lane::person::CANCEL_REFUSED_AT_A_BOUNDARY,
    ]);
}

/// The cases of this test did meet what they are for.
fn met(names: &[&str]) {
    let not_reached = lane::boundary::print_boundary();
    let missed: Vec<&&str> = (names.iter())
        .filter(|name| not_reached.contains(*name))
        .collect();
    assert!(missed.is_empty(), "the cases never met: {missed:?}");
}

/// The Z of the shift that stands closed is given up by neither ruling, by name; «Передати ще раз»
/// delivers it. The session's BEGIN and the next opening likewise.
#[test]
fn the_z_of_a_shift_closed_offline_is_only_sent_again() {
    for press in [DELIVER_THE_REST, CANCEL_THE_REST] {
        for nth in [3, 0, 4] {
            lane::run_case(1, &ruled_over_a_boundary(false, nth, press));
        }
    }
    met(&[
        lane::person::CLOSED_SHIFTS_Z_ONLY_SENT,
        lane::boundary::SENT_AGAIN,
    ]);
}

/// The directed twin of `cc 99c3bd20…` (a gap of the lane's P4): the register waits for a person
/// over the closed shift's refused Z, the link is down again. A return is told of the empty drawer
/// — the cash floor is looked at before the node, and no shift is at work — and a sale of the stop.
#[test]
fn a_stopped_register_tells_a_return_of_its_drawer_and_a_sale_of_the_stop() {
    let mut ops = lane::boundary::outage(0, &[lane::Kind::Sale; 2], false, 3, true);
    ops.extend([
        lane::Op::LinkDown(lane::Down::HalfOpen),
        lane::Op::Ticks(12),
    ]);
    ops.extend([lane::Kind::Return, lane::Kind::Sale].map(|kind| lane::Op::Doc { reg: 0, kind }));
    lane::run_case(1, &ops);
}

/// The current shift's own Z is given up beside the closed one: the ruling takes the current shift
/// back itself, the closed one comes back with it.
#[test]
fn the_current_shifts_z_is_given_up_beside_a_shift_closed_offline() {
    lane::run_case(1, &ruled_over_a_boundary(true, 7, DELIVER_THE_REST));
    met(&[lane::boundary::CURRENT_Z_GIVEN_UP]);
}

/// The witness: a Z with no answer (the process died at its `lastChk`), the next shift opened and
/// answered, then the old Z replayed and answered done — the shift is the NEW one, open.
#[test]
fn witness_a_late_replay_of_an_old_z() {
    use lane::{Kind, Op};
    lane::run_case(
        1,
        &[
            Op::Kill { n: 2, took: true },
            Op::ZReport { reg: 0 },
            Op::ShiftOpen { reg: 0 },
            // A round first: without it the old Z's replay is still answered "in flight".
            Op::Ticks(1),
            Op::Replay { reg: 0, i: 2 },
            Op::Doc {
                reg: 0,
                kind: Kind::Sale,
            },
        ],
    );
}

/// FINDING-7, fixed (`harness_link` at 2400 cases; made smaller by hand). A Z was taken and its
/// confirmation lost with the process; the start brings it to `KVT1`; the next shift opens and is
/// the tax service's latest check. A round then asks `lastChk` twice about the old Z: the first
/// answer says "a newer check of ours", the second is to prove the Z by it. The link drops at the
/// second one, five rounds in all (not in a row). Each used to count as a tick the Z was superseded,
/// and the fifth sent the register's CURRENT shift — open, not the Z's — to manual reconciliation
/// (`online_convergence::handle_superseded_shift_hold`).
#[tokio::test]
async fn a_flapping_link_over_an_old_z_leaves_the_open_shift_alone() {
    let mut lane = Lane::new(1).await;
    let fn_id = lane.fns()[0].clone();
    open_online(&mut lane).await;
    lane.link.kill_at(2, false);
    let killed = lane.pos(0, "Z_REPORT", "z-1", NO_GOODS).await;
    assert!(killed.is_none(), "the process died: {killed:?}");
    let a = lane.pos(0, "SHIFT_OPEN", "open-2", NO_GOODS).await;
    assert!(a.as_ref().is_some_and(|a| a.done()), "{a:?}");
    for _ in 0..5 {
        lane.link.drop_at(2, true);
        assert!(lane.ticks(1).await);
    }
    let shifts: Vec<String> =
        sqlx::query_scalar("SELECT state FROM shifts WHERE fiscal_number = ? ORDER BY rowid")
            .bind(&fn_id)
            .fetch_all(lane.db())
            .await
            .unwrap();
    let rows: Vec<String> = sqlx::query_scalar(
        "SELECT severity || ' ' || entity_type || ' ' || event_type FROM audit_log \
         WHERE event_type LIKE 'CONVERGE_SUPERSEDED%' ORDER BY audit_id",
    )
    .fetch_all(lane.db())
    .await
    .unwrap();
    assert_eq!(
        shifts,
        ["CLOSED", "OPENED"],
        "\nTRACE {}\nTRACE {}",
        describe(&lane, &fn_id).await,
        rows.join("\nTRACE ")
    );
}

/// `harness_link_multi_fn` at 2400 cases: a shift open asked with the link down over a shift
/// already open is refused, and the register is offline by then. Before the fix of PRRO_GATE-12fx
/// its session's BEGIN was issued before the refusal and was left in delivery (the name states
/// that); now nothing is issued for the refused open — no document, nothing to deliver — so a link
/// that comes back and breaks again and again leaves nothing held, and the register sells at once.
#[tokio::test]
async fn a_refused_shift_open_leaves_a_begin_to_deliver() {
    let mut lane = Lane::new(1).await;
    let fn_id = lane.fns()[0].clone();
    open_online(&mut lane).await;
    lane.link.set(LinkState::Silent);
    let a = lane
        .pos(0, "SHIFT_OPEN", "open-again", NO_GOODS)
        .await
        .expect("no kill");
    assert_eq!(a.code, "SHIFT_ALREADY_OPEN", "{a:?}");
    let docs: Vec<String> = ledger(lane.db(), &fn_id)
        .await
        .into_iter()
        .map(|d| format!("{}:{}", d.doc_type, d.state))
        .collect();
    assert_eq!(docs, ["SHIFT_OPEN:ACK"], "nothing issued for the refusal");

    let mut seen = Vec::new();
    for _ in 0..3 {
        lane.link.drop_at(2, false);
        assert!(lane.ticks(4).await);
        seen.push(describe(&lane, &fn_id).await);
    }
    // Nothing was delivered, so the last drop still waits for its call: not the sale's.
    lane.link.set(LinkState::Up);
    let a = lane
        .pos(0, "SELL", "sale-0", CASH_SALE)
        .await
        .expect("no kill");
    seen.push(format!("the sale: {} {}", a.status, a.code));
    eprintln!("TRACE {}", seen.join("\nTRACE "));
    assert!(a.done(), "\nTRACE {}", seen.join("\nTRACE "));
    clean(&lane, "selling again").await;
}

/// The same through the lane, whose witness counts nothing in delivery for a refused shift open
/// (the name states the behaviour before the fix of PRRO_GATE-12fx): P4 demands the sale at once.
#[test]
fn witness_a_refused_shift_open_leaves_something_in_delivery() {
    use lane::{Kind, Op};
    let drop = Op::DropAt { n: 2, took: false };
    lane::run_case(
        1,
        &[
            Op::LinkDown(lane::Down::Silent),
            Op::ShiftOpen { reg: 0 },
            drop.clone(),
            Op::Ticks(4),
            drop.clone(),
            Op::Ticks(4),
            drop,
            Op::Ticks(4),
            Op::Doc {
                reg: 0,
                kind: Kind::Sale,
            },
        ],
    );
}

/// Three sales offline — a fourth is refused, the reserve holds the last two codes — and the link
/// comes back, its request for codes lost: two codes left, the session closed.
async fn an_outage_sold_down_to_the_reserve(lane: &mut Lane, fn_id: &str) {
    open_online(lane).await;
    lane.link.set(LinkState::Refused);
    for n in 1..=3 {
        sale_done(lane, &format!("offline-{n}")).await;
    }
    let refused = lane
        .pos(0, "SELL", "offline-4", CASH_SALE)
        .await
        .expect("no kill");
    assert_eq!(refused.code, "OFFLINE_CODE_RESERVE_HELD", "{refused:?}");
    assert_eq!(codes_of(lane, fn_id).await.1, 2);
}

/// The link back for two rounds, the automatic request for codes lost, the pool not refilled.
async fn back_without_a_refill(lane: &mut Lane, fn_id: &str, unused: i64) {
    lane.link.set(LinkState::Up);
    lane.link.on_codes(link::CodesFault::Drop { took: false });
    assert!(lane.ticks(2).await);
    lane.link.set(LinkState::Up);
    let now = describe(lane, fn_id).await;
    assert_eq!(node_mode(lane.db(), fn_id).await, "ONLINE", "{now}");
    assert_eq!(codes_of(lane, fn_id).await.1, unused, "{now}");
}

/// PRRO_GATE-03el, the reserve: an outage sold down to the reserve, the link back without a Z and
/// without a refill, a second outage. Its sale is refused with nothing minted, and the register does
/// not go offline for it (PRRO_GATE-66oy); its Z does, and closes the shift, the session's BEGIN and
/// itself on the two codes kept.
#[tokio::test]
async fn a_second_outage_after_selling_to_the_reserve_still_closes_the_shift() {
    let mut lane = Lane::with_pool(1, gateway::Pool::Few).await;
    let fn_id = lane.fns()[0].clone();
    an_outage_sold_down_to_the_reserve(&mut lane, &fn_id).await;
    back_without_a_refill(&mut lane, &fn_id, 2).await;
    let before = describe(&lane, &fn_id).await;

    lane.link.set(LinkState::Refused);
    let sale = lane
        .pos(0, "SELL", "second-outage", CASH_SALE)
        .await
        .expect("no kill");
    assert_eq!(sale.code, "DPS_UNREACHABLE", "{sale:?}");
    assert_eq!(
        describe(&lane, &fn_id).await,
        before,
        "no BEGIN minted for it, not offline for it"
    );
    assert_eq!(codes_of(&lane, &fn_id).await.1, 2, "no code taken");

    let z = lane
        .pos(0, "Z_REPORT", "z", NO_GOODS)
        .await
        .expect("no kill");
    let now = describe(&lane, &fn_id).await;
    assert_eq!(z.code, "OFFLINE_LOCAL_ACK", "{z:?}\nTRACE {now}");
    assert_eq!(codes_of(&lane, &fn_id).await.1, 0);
    lane.link.set(LinkState::Up);
    assert!(lane.ticks(10).await);
    let now = describe(&lane, &fn_id).await;
    assert_eq!(node_mode(lane.db(), &fn_id).await, "ONLINE", "{now}");
    clean(&lane, "back").await;
    server_is_the_ledgers_chain(&lane, &fn_id, "back").await;
}

/// PRRO_GATE-03el, the count before the BEGIN (1024 cases on 06087626, seed 4729d7bc). One free
/// offline code — an outage sold down to the reserve and closed by its Z — and no refill; the next
/// shift opened online, the link goes down, the cashier closes the shift. The code is not enough for
/// the session's BEGIN and the Z: refused by name, the register not moved offline for it
/// (PRRO_GATE-66oy), nothing minted, nothing to deliver. The link back, the same request closes the
/// shift.
#[tokio::test]
async fn a_z_over_one_code_is_refused_by_name_and_leaves_nothing_to_deliver() {
    let mut lane = Lane::with_pool(1, gateway::Pool::Few).await;
    let fn_id = lane.fns()[0].clone();
    an_outage_sold_down_to_the_reserve(&mut lane, &fn_id).await;
    let z = lane.pos(0, "Z_REPORT", "z-1", NO_GOODS).await;
    assert!(z.as_ref().is_some_and(|z| z.done()), "{z:?}");
    back_without_a_refill(&mut lane, &fn_id, 1).await;
    let open = lane.pos(0, "SHIFT_OPEN", "open-2", NO_GOODS).await;
    assert!(open.as_ref().is_some_and(|a| a.code == "ACK"), "{open:?}");
    let before = describe(&lane, &fn_id).await;

    lane.link.set(LinkState::Refused);
    let z = lane
        .pos(0, "Z_REPORT", "z-2", NO_GOODS)
        .await
        .expect("no kill");
    assert_eq!(
        (z.status, z.code.as_str()),
        (503, "DPS_UNREACHABLE"),
        "{z:?}"
    );
    assert_eq!(
        describe(&lane, &fn_id).await,
        before,
        "nothing minted, nothing to deliver"
    );
    assert_eq!(codes_of(&lane, &fn_id).await.1, 1, "no code taken");

    lane.link.set(LinkState::Up);
    assert!(lane.ticks(1).await);
    let z = lane
        .pos(0, "Z_REPORT", "z-2", NO_GOODS)
        .await
        .expect("no kill");
    let now = describe(&lane, &fn_id).await;
    assert_eq!(z.code, "ACK", "the same request: {z:?}\nTRACE {now}");
    assert_eq!(node_mode(lane.db(), &fn_id).await, "ONLINE", "{now}");
    clean(&lane, "back").await;
}

/// The same through the lane (PRRO_GATE-03el): the Z refused over one free code left nothing in
/// delivery, so the witness demands that the register sell at once — a drop at the second call of
/// each round finds nothing to hold.
#[test]
fn witness_a_z_refused_over_an_empty_pool_leaves_something_in_delivery() {
    use lane::Op;
    let drop = Op::DropAt { n: 2, took: false };
    let codes_lost = link::CodesFault::Drop { took: false };
    lane::run_case(
        1,
        &[
            Op::Codes(gateway::Pool::Few),
            Op::LinkDown(lane::Down::Refused),
            A_SALE,
            A_SALE,
            A_SALE,
            Op::ZReport { reg: 0 },
            Op::LinkUp,
            Op::OnCodes {
                fault: codes_lost,
                down: false,
            },
            Op::Ticks(2),
            Op::LinkUp,
            Op::ShiftOpen { reg: 0 },
            Op::LinkDown(lane::Down::Refused),
            Op::ZReport { reg: 0 },
            drop.clone(),
            Op::Ticks(4),
            drop.clone(),
            Op::Ticks(4),
            drop,
            Op::Ticks(4),
            A_SALE,
        ],
    );
}

/// Night run 2026-12-22 (seeds dbf0646d…, 1eca948b…): with the shift closed and the link down a
/// shift open is refused; the program asks the SAME request again, its answer is lost (202), and
/// the gateway finishes the opening by itself. The witness must know the shift may have moved.
#[test]
fn witness_a_refused_shift_open_asked_again_may_complete() {
    use lane::{Down, Op};
    lane::run_case(
        1,
        &[
            Op::ZReport { reg: 0 },
            Op::LinkDown(Down::Refused),
            Op::ShiftOpen { reg: 0 },
            Op::LinkUp,
            Op::DropAt { n: 1, took: true },
            Op::ReplayLast { reg: 0 },
        ],
    );
}

/// The same for a Z refused, asked again under the next shift.
#[test]
fn witness_a_refused_z_asked_again_may_complete() {
    use lane::{Down, Op};
    lane::run_case(
        1,
        &[
            Op::ZReport { reg: 0 },
            Op::LinkDown(Down::Refused),
            Op::ZReport { reg: 0 },
            Op::LinkUp,
            Op::ShiftOpen { reg: 0 },
            Op::DropAt { n: 1, took: true },
            Op::Replay { reg: 0, i: 3 },
        ],
    );
}

/// The same request done when it is asked again: it moves the shift past the shift documents asked
/// after its refusal and before its second asking.
#[test]
fn witness_a_refused_shift_open_asked_again_is_the_newest() {
    use lane::{Down, Op};
    lane::run_case(
        1,
        &[
            Op::ZReport { reg: 0 },
            Op::LinkDown(Down::Refused),
            Op::ShiftOpen { reg: 0 },
            Op::LinkUp,
            Op::ShiftOpen { reg: 0 },
            Op::ZReport { reg: 0 },
            Op::Replay { reg: 0, i: 3 },
        ],
    );
}

/// P14, directed: a sale refused `503 NODE_WAITS_TAX_SERVICE` over another sale held after a lost
/// answer left no record — once the resolver has settled the hold, the same request is the sale. No
/// offline codes: with them the sale is issued offline over the hold.
#[tokio::test]
async fn p14_a_sale_refused_over_a_hold_goes_under_its_own_key_once_the_hold_is_settled() {
    use lane::Op;
    let ops = [
        Op::Codes(gateway::Pool::Empty),
        Op::DropAt { n: 1, took: true },
        A_SALE,
        A_SALE,
        Op::LinkUp,
        Op::Ticks(10),
        Op::ReplayLast { reg: 0 },
    ];
    let mut case = lane::Case::new(1, &ops, None).await;
    case.run().await;
    let idem = case.w.reqs.last().expect("requests").idem.clone();
    let given = case.answers_given(&idem);
    // The repeat, then the end of the case asking every key once more.
    assert_eq!(
        given,
        [
            (Some(503), "NODE_WAITS_TAX_SERVICE"),
            (Some(200), "ACK"),
            (Some(200), "ACK")
        ]
    );
}

/// The person's ruling by the truth on register 0's held document. It asks the tax service first (bd
/// `PRRO_GATE-dv7n`): with the link down it is refused.
const TRUTHFUL_RULING: lane::Op = lane::Op::Person {
    reg: 0,
    press: lane::person::Press::Rule { truthful: true },
};
const A_SALE: lane::Op = lane::Op::Doc {
    reg: 0,
    kind: lane::Kind::Sale,
};

/// A sale and the shift's Z issued offline; the link comes back and drops at the drain's `n`-th
/// wire call (2: the send of the session's BEGIN; 4: the sale's), which never reaches the server;
/// four rounds later — the drain interrupted, the register selling offline — the link is back, and
/// before the drain's next look, the ruling.
fn a_z_cancelled_by_a_ruling(n: usize) -> [lane::Op; 7] {
    use lane::Op;
    [
        Op::LinkDown(lane::Down::Refused),
        A_SALE,
        Op::ZReport { reg: 0 },
        Op::DropAt { n, took: false },
        Op::Ticks(4),
        Op::LinkUp,
        TRUTHFUL_RULING,
    ]
}

/// PERSON-1. A shop closes its shift offline; the link comes back and drops while the first sale
/// is delivered, after the tax service took the session's BEGIN. Support looks into the cabinet,
/// sees the sale is not there and answers the truth: "not accepted (offline)". The ruling cancels
/// the shift's Z with everything behind the sale and puts the shift in manual reconciliation; from
/// then on no button brought the register back (the senior cashier's Z:
/// `SHIFT_RELEASE_SESSION_REACHED_TAX_SERVICE`). Fixed: the drain finishes the session at the tax
/// service beside the shift, and then the senior cashier's Z closes it. The names are the findings'
/// and are kept.
#[test]
fn person_1_a_shift_whose_z_a_ruling_cancelled_has_no_way_out() {
    let (working, trace) = lane::person::after_every_remedy(&a_z_cancelled_by_a_ruling(4));
    assert_eq!(working, Ok(()), "\nTRACE   {trace}");
}

/// PERSON-2. The register is sent offline by a person after a Z, a shift is opened offline and a
/// sale made; the link drops at the first document of the delivery, the session's BEGIN. The
/// truthful "not accepted (offline)" cancels the shift's own opening with the sale and puts the
/// shift in manual reconciliation; from then on nothing brought the register back (the senior
/// cashier's Z: `SHIFT_RELEASE_SHIFT_OPEN_NOT_ACCEPTED`): the shop could not open a shift the tax
/// service never heard of, nor get rid of it. Fixed: a shift never opened, with nothing of it alive,
/// is closed with the ruling.
#[test]
fn person_2_a_shift_whose_opening_a_ruling_cancelled_has_no_way_out() {
    use lane::Op;
    let (working, trace) = lane::person::after_every_remedy(&[
        Op::ZReport { reg: 0 },
        Op::Person {
            reg: 0,
            press: lane::person::Press::GoOffline,
        },
        Op::ShiftOpen { reg: 0 },
        A_SALE,
        Op::DropAt { n: 2, took: false },
        Op::Ticks(4),
        Op::LinkUp,
        TRUTHFUL_RULING,
    ]);
    assert_eq!(working, Ok(()), "\nTRACE   {trace}");
}

/// The way out the product names for a shift whose own Z a ruling cancelled with nothing of the
/// session delivered: a senior cashier's Z releases the shift and closes it (admin-runbook §3.3).
#[test]
fn a_shift_whose_z_a_ruling_cancelled_is_closed_by_a_senior_cashiers_z() {
    let (working, trace) = lane::person::after_every_remedy(&a_z_cancelled_by_a_ruling(2));
    assert_eq!(working, Ok(()), "\nTRACE   {trace}");
    assert!(
        trace.contains("orphaned_shift_escalated=true"),
        "the shift was stopped by the ruling\nTRACE   {trace}"
    );
}

/// The person's steps through the lane, every property judged: the shift above, brought back by
/// the settle with the table's remedy.
#[test]
fn person_the_settle_brings_back_a_shift_whose_z_a_ruling_cancelled() {
    lane::run_case(1, &a_z_cancelled_by_a_ruling(2));
}

/// The same, a register the person sent offline over a silent link and never brought back: the
/// settle presses «Повернутися онлайн».
#[test]
fn person_the_settle_brings_back_a_register_sent_offline() {
    use lane::Op;
    lane::run_case(
        1,
        &[
            Op::Person {
                reg: 0,
                press: lane::person::Press::GoOffline,
            },
            Op::LinkDown(lane::Down::Silent),
            A_SALE,
        ],
    );
}

/// The same, a sale the tax service took and its answer lost: the truthful `accepted`, with the
/// tax service's own number.
#[test]
fn person_a_truthful_accepted_carries_the_servers_number() {
    use lane::Op;
    lane::run_case(
        1,
        &[
            Op::DropAt { n: 1, took: true },
            A_SALE,
            Op::LinkUp,
            TRUTHFUL_RULING,
        ],
    );
}

/// PERSON-3. The case of the senior cashier's Z above — the way out exists and works — but the
/// ruling is given while the drain is interrupted (the offline session back in `OPEN`, the register
/// selling): the link is back, the drain's next look has not come. What the person was told then, by
/// the ruling and by `resume-delivery` after it, was `DELIVERY_RESUME_NOT_A_DRAIN_STOP`: "this stop
/// was not made by the offline drain … contact support" — wrong on both counts. Fixed: the refusal is
/// judged by the shift, so both name `DELIVERY_RESUME_SHIFTS_DOCUMENT_CANCELLED` and the senior
/// cashier's Z.
#[test]
fn person_3_after_an_interrupted_drain_the_way_out_is_not_named() {
    let (working, trace) = lane::person::after_every_remedy(&a_z_cancelled_by_a_ruling(2));
    assert_eq!(working, Ok(()), "\nTRACE   {trace}");
    assert!(
        trace.contains("a Z-report by a senior cashier releases the shift")
            && !trace.contains("DELIVERY_RESUME_NOT_A_DRAIN_STOP"),
        "\nTRACE   the way out is not named:\nTRACE   {trace}"
    );
}

/// PERSON-4. The day's shift is opened online, the PC goes down between the tax service's answer
/// and its confirmation — the opening has its fiscal number, the ledger's row rests in `KVT1` —
/// and comes back without the link: a sale and the Z offline, the delivery interrupted at the
/// session's BEGIN, the truthful "not accepted (offline)". The senior cashier's Z, the way out of
/// this very state, was refused `SHIFT_RELEASE_SHIFT_OPEN_NOT_ACCEPTED`: "the shift's SHIFT_OPEN was
/// not accepted by the tax service" — it was. The confirmation the release waited for never came:
/// the convergence passes by a register that is not `ONLINE` or whose shift is in manual
/// reconciliation, and a restart (the last step here) does not make it either. The same with any
/// earlier document of the shift left so, the END of the session before included
/// (`SHIFT_RELEASE_DOCUMENT_NOT_RULED_OUT`). Fixed: a document with the tax service's number that
/// waits only for its confirmation is an accepted one for the release.
#[test]
fn person_4_an_unconfirmed_opening_shuts_the_senior_cashiers_way_out() {
    use lane::Op;
    let mut ops = vec![
        Op::ZReport { reg: 0 },
        Op::Kill { n: 2, took: false },
        Op::ShiftOpen { reg: 0 },
    ];
    ops.extend(a_z_cancelled_by_a_ruling(2));
    ops.extend([Op::LinkUp, Op::Reboot]);
    let (working, trace) = lane::person::after_every_remedy(&ops);
    assert_eq!(working, Ok(()), "\nTRACE   {trace}");
}

/// PERSON-6, fixed (bd `PRRO_GATE-p08e`; GitHub, the baseline of a mutation shard of #632). A sale
/// goes out over a half-open link and never arrives; support answers the truth, "not accepted", and
/// the shop goes on selling. The link goes, a sale and the Z offline, the delivery stops at the
/// session's BEGIN, the truthful "not accepted (offline)" cancels the Z. The way out is the senior
/// cashier's Z. It was refused `SHIFT_RELEASE_DOCUMENT_NOT_RULED_OUT` because of the FIRST sale,
/// ruled out long ago: the release knew a ruled-out document only by its offline number, and an
/// online one has none. Here after every remedy, and through the lane: the settle brings the
/// register back with the table's remedy, as without that first sale
/// (`a_shift_whose_z_a_ruling_cancelled_is_closed_by_a_senior_cashiers_z`).
#[test]
fn person_6_an_online_receipt_ruled_out_shuts_the_senior_cashiers_way_out() {
    let mut ops = vec![
        lane::Op::LinkDown(lane::Down::HalfOpen),
        A_SALE,
        lane::Op::LinkUp,
        TRUTHFUL_RULING,
    ];
    ops.extend(a_z_cancelled_by_a_ruling(2));
    let (working, trace) = lane::person::after_every_remedy(&ops);
    assert_eq!(working, Ok(()), "\nTRACE   {trace}");
    lane::run_case(1, &ops);
}

/// PERSON-5, fixed (bd `PRRO_GATE-4j3w`). The day's Z is sent online and never leaves; support
/// answers the truth, "not accepted", and the shop goes on selling (the shift is open). The link
/// goes, a sale and the Z again, offline; the delivery stops at the sale; support answers the truth
/// again, "not accepted (offline)": the sale is given up, the Z behind it cancelled. The first Z,
/// given up long ago, passed for the shift's live closing document, and the shift was `CLOSED`, the
/// register `ONLINE`, nobody told — while the tax service has no Z of that shift and holds it open.
/// Now the shift goes to manual reconciliation as it does without the first Z — this is PERSON-1 —
/// and closes as there: by the senior cashier's Z, once the drain has finished the session.
#[test]
fn person_5_a_shift_is_closed_with_no_z_at_the_tax_service() {
    use lane::Op;
    let mut ops = vec![
        Op::DropAt { n: 1, took: false },
        Op::ZReport { reg: 0 },
        Op::LinkUp,
        TRUTHFUL_RULING,
    ];
    ops.extend(a_z_cancelled_by_a_ruling(4));
    for ops in [&ops[..], &a_z_cancelled_by_a_ruling(4)] {
        let (working, trace) = lane::person::after_every_remedy(ops);
        assert_eq!(working, Ok(()), "\nTRACE   {trace}");
        assert!(
            trace.contains("orphaned_shift_escalated=true") && trace.contains("the shift: CLOSED"),
            "\nTRACE   {trace}"
        );
    }
    lane::run_case(1, &ops);
}

/// PERSON-5 one step on: the register `CLOSED` and `ONLINE`, the link up, then `more`.
fn after_a_shift_closed_with_no_z(more: &[lane::Op]) -> Vec<lane::Op> {
    use lane::Op;
    let mut ops = vec![
        Op::DropAt { n: 1, took: false },
        Op::ZReport { reg: 0 },
        Op::LinkUp,
        TRUTHFUL_RULING,
    ];
    ops.extend(a_z_cancelled_by_a_ruling(4));
    ops.extend([Op::LinkUp, Op::Ticks(3)]);
    ops.extend_from_slice(more);
    ops
}

/// PERSON-5, the next morning — fixed with the one definition of "ruled out" (see PERSON-8 below;
/// the names are the findings' and are kept). It was: the tax service still held the shift the
/// gateway called `CLOSED`, so the next shift's opening was refused `-2 shift is already open` (P6:
/// the refusal's Critical row). Now the shift is in manual reconciliation, not `CLOSED`, and the
/// opening is refused here before anything is sent.
#[test]
fn person_5_the_next_shift_is_refused_by_the_tax_service() {
    lane::run_case(
        1,
        &after_a_shift_closed_with_no_z(&[lane::Op::ShiftOpen { reg: 0 }]),
    );
}

/// The same, the opening's first send lost — fixed likewise. It was: the opening held, every resend
/// refused `-2`, the register in `STOP_MODE` for good (P5). `harness_link` found it at 1024 cases
/// without a seed (2026-12-24, on 2acb8263, cc
/// 7394c5dfc8ac7a3720352ad0092ff14ee8ba2c6d5c1313120fe51c9e08940afd, shrunk to a long case with
/// rounded receipts among its steps; it needs none, as here), and again on 2026-12-25 (PERSON-8).
#[test]
fn person_5_the_next_shifts_lost_opening_stops_the_register_for_good() {
    let opening = [
        lane::Op::DropAt { n: 1, took: false },
        lane::Op::ShiftOpen { reg: 0 },
    ];
    lane::run_case(1, &after_a_shift_closed_with_no_z(&opening));
}

/// PERSON-8 (bd `PRRO_GATE-azii`), fixed with the one definition of "ruled out". It was PERSON-5 and
/// the next morning: an online Z ruled "not accepted" was still counted as a live closing document,
/// so after the second, offline Z was ruled out too the drain closed the shift `CLOSED` with no Z
/// at the tax service, which held it open; a new opening lost on its way was then held for good —
/// every resend refused `-2` "shift is already open" (`harness_link` at a random seed, 2026-12-25,
/// cc 763d46fd3dc723df6af66d5e396f608e00981b1972c55854369ab9a2b45fd536, in the corpus). Now the
/// shift whose closing documents are all dead goes to manual reconciliation, the opening is
/// refused before anything is sent, and the senior cashier's Z closes the shift here and there.
/// The name is the finding's and is kept.
#[test]
fn person_8_a_shift_open_over_a_shift_closed_with_no_z_is_held_for_good() {
    use lane::Op;
    lane::run_case(
        1,
        &[
            Op::DropAt { n: 1, took: false },
            Op::ZReport { reg: 0 },
            Op::LinkUp,
            TRUTHFUL_RULING,
            Op::LinkDown(lane::Down::Refused),
            Op::ZReport { reg: 0 },
            Op::DropAt { n: 2, took: false },
            Op::Ticks(1),
            Op::LinkUp,
            TRUTHFUL_RULING,
            Op::Ticks(1),
            Op::DropAt { n: 1, took: false },
            Op::ShiftOpen { reg: 0 },
        ],
    );
}

/// A sale issued offline and printed; the drain sends it, the tax service takes it, the answer is
/// lost and the link with it. The link is back; support rules it "not accepted", which is not true.
fn a_printed_sale_wrongly_ruled_out(press: lane::person::Press) -> [lane::Op; 6] {
    use lane::Op;
    [
        Op::LinkDown(lane::Down::Refused),
        A_SALE,
        Op::DropAt { n: 4, took: true },
        Op::Ticks(2),
        Op::LinkUp,
        Op::Person { reg: 0, press },
    ]
}

const DELIVER_THE_REST_A_LIE: lane::person::Press =
    lane::person::Press::DeliverRest { truthful: false };
const NOT_ACCEPTED_A_LIE: lane::person::Press = lane::person::Press::Rule { truthful: false };

/// An online sale the tax service took, its answer lost; the same lie.
const AN_ONLINE_SALE_WRONGLY_RULED_OUT: [lane::Op; 4] = [
    lane::Op::DropAt { n: 1, took: true },
    A_SALE,
    lane::Op::LinkUp,
    lane::Op::Person {
        reg: 0,
        press: NOT_ACCEPTED_A_LIE,
    },
];

/// P12 over an untruthful ruling (2400 cases, seed 0e218b8f): support rules "not accepted — deliver
/// the rest" over a printed receipt the tax service holds. The gateway stored the ruling, asking the
/// tax service nothing, and from then on the replay of the receipt's key was refused. Fixed, with
/// the four below (bd `PRRO_GATE-dv7n`): every ruling asks first, and the lie is refused.
#[test]
fn p12_a_printed_sale_wrongly_ruled_out_deliver_the_rest_is_not_refused() {
    let ops = a_printed_sale_wrongly_ruled_out(DELIVER_THE_REST_A_LIE);
    lane::run_case_masked(1, &ops, false);
}

/// The same, the ruling "not accepted (offline)".
#[test]
fn p12_a_printed_sale_wrongly_ruled_out_is_not_refused() {
    let ops = a_printed_sale_wrongly_ruled_out(NOT_ACCEPTED_A_LIE);
    lane::run_case_masked(1, &ops, false);
}

/// The same over an online sale held after a lost answer, the ruling "not accepted".
#[test]
fn p12_an_online_sale_wrongly_ruled_out_is_not_refused() {
    lane::run_case_masked(1, &AN_ONLINE_SALE_WRONGLY_RULED_OUT, false);
}

/// The same lie after a restart (2400 cases, seed f09b82e2): the start's inbox reaper made the row
/// `DONE` while the receipt rested `OFFLINE_LOCAL_ACK`; the replay refused it as the others.
#[test]
fn p12_a_printed_sale_wrongly_ruled_out_after_a_restart_is_not_refused() {
    lane::run_case_masked(1, &after_a_restart(NOT_ACCEPTED_A_LIE), false);
}

/// [`a_printed_sale_wrongly_ruled_out`], the gateway started again before the drain.
fn after_a_restart(press: lane::person::Press) -> Vec<lane::Op> {
    let mut ops = a_printed_sale_wrongly_ruled_out(press).to_vec();
    ops.insert(2, lane::Op::Reboot);
    ops
}

/// The lie reaches the document BEFORE it (1024 cases, two registers, seed 4d4290ac). An online sale is
/// taken, its confirmation lost (202, `SENT`); the drain sends the next document, the tax service
/// takes it, the answer is lost; support rules that one "not accepted". The sale's own question
/// (`boot_phase::dispatch_sent_via_probe`) was answered with that document: its number was in no
/// submitted row of ours, so it was read as a foreign check, and the sale — nobody ruled on it — went
/// to manual reconciliation, the replay of its key refused. Now the ruling is refused, and the sale
/// is confirmed (and a document ruled out all the same is known by its content: rule G10,
/// `sent_probe_answer_behind.rs`).
#[test]
fn p12_a_sale_before_a_document_wrongly_ruled_out_is_not_refused() {
    lane::run_case_masked(1, &a_sale_before_a_document_wrongly_ruled_out(), false);
}

fn a_sale_before_a_document_wrongly_ruled_out() -> Vec<lane::Op> {
    use lane::Op;
    vec![
        Op::DropAt { n: 2, took: false },
        A_SALE,
        A_SALE,
        Op::DropAt { n: 2, took: true },
        Op::Ticks(1),
        Op::LinkUp,
        Op::Person {
            reg: 0,
            press: NOT_ACCEPTED_A_LIE,
        },
        Op::Ticks(1),
    ]
}

/// PERSON-7 (GitHub's run of 2026-12-24 on another branch, seed 4d3451e7 of its generator, made
/// small): the drain's first document is sent, the question that confirms it gets no answer, and a
/// half-open link fails the drain until its back-off is half an hour — no document is HELD, so the
/// button is not refused; the register sells offline. The person presses "go online" with the link
/// down: it sold nothing until the back-off was over (fixed, `PRRO_GATE-65ft`).
#[test]
fn person_7_go_online_inside_the_drains_back_off_does_not_stop_the_sales() {
    use lane::Op;
    lane::run_case(
        1,
        &[
            Op::LinkDown(lane::Down::Refused),
            A_SALE,
            Op::DropAt { n: 3, took: false },
            Op::Ticks(1),
            Op::LinkDown(lane::Down::HalfOpen),
            Op::Ticks(35),
            Op::LinkDown(lane::Down::Silent),
            A_SALE,
            Op::Person {
                reg: 0,
                press: lane::person::Press::GoOnline,
            },
            Op::Ticks(10),
            A_SALE,
        ],
    );
}

/// PERSON-7, measured from one moment — `OFFLINE`, selling, the drain's back-off open — with the
/// link `then` and the button pressed or not: how many rounds until a sale is accepted. `None`: not
/// within 40.
async fn rounds_until_a_sale(then: LinkState, press: bool) -> (Option<usize>, String) {
    let mut lane = Lane::new(1).await;
    let fn_id = lane.fns()[0].clone();
    open_online(&mut lane).await;
    lane.link.set(LinkState::Refused);
    sale_done(&mut lane, "offline-1").await;
    lane.link.drop_at(3, false);
    lane.ticks(1).await;
    lane.link.set(LinkState::HalfOpen);
    lane.ticks(35).await;
    lane.link.set(then);
    let mut said = vec![format!(
        "link {then:?}, pressed {press}: {}; the drain due: {}",
        describe(&lane, &fn_id).await,
        lane.gw().app.drain_due(&fn_id).await
    )];
    if press {
        let pressed = lane
            .press(prro::operator_actions::ActionRequest::GoOnline {
                fiscal_number: fn_id.clone(),
                reason: "the link is back".into(),
            })
            .await;
        said.push(pressed.map(|p| p.report).unwrap_or_default());
    }
    for round in 0..=40 {
        let a = lane
            .pos(0, "SELL", &format!("sale-{round}"), CASH_SALE)
            .await
            .expect("no kill");
        said.push(format!(
            "round {round}: {} {}, {}, the drain due: {}",
            a.status,
            a.code,
            node_mode(lane.db(), &fn_id).await,
            lane.gw().app.drain_due(&fn_id).await
        ));
        if a.done() {
            return (Some(round), said.join("\nTRACE   "));
        }
        assert_eq!(a.code, "NODE_GOING_ONLINE", "{}", said.join("\nTRACE   "));
        lane.ticks(1).await;
    }
    (None, said.join("\nTRACE   "))
}

/// Without the press the register sells at once, the link down or back; with it, one round later:
/// the next drain tick runs inside the back-off, once. (Before the fix: 26 rounds, the link down or
/// BACK.)
#[tokio::test]
async fn go_online_inside_the_drains_back_off_costs_one_round() {
    for then in [LinkState::Refused, LinkState::Up] {
        // The control: the same moment, no press.
        let (rounds, story) = rounds_until_a_sale(then, false).await;
        assert_eq!(rounds, Some(0), "\nTRACE   {story}");
        let (rounds, story) = rounds_until_a_sale(then, true).await;
        assert_eq!(rounds, Some(1), "\nTRACE   {story}");
    }
}

/// Each lie is refused — after a restart too, over the row the reaper made `DONE` — by the tax
/// service's answer with the link up, for want of one with it down; and P12 finds nothing. (The name
/// is of the time P12 had a mask for them.)
#[tokio::test]
async fn p12_knows_a_document_wrongly_ruled_out_by_each_ruling() {
    let cases: [(Vec<lane::Op>, &str); 5] = [
        (
            a_printed_sale_wrongly_ruled_out(DELIVER_THE_REST_A_LIE).into(),
            "ruling deliver-the-rest",
        ),
        (
            a_printed_sale_wrongly_ruled_out(NOT_ACCEPTED_A_LIE).into(),
            "ruling not-accepted-offline",
        ),
        (
            AN_ONLINE_SALE_WRONGLY_RULED_OUT.into(),
            "ruling not-accepted",
        ),
        (
            after_a_restart(DELIVER_THE_REST_A_LIE),
            "ruling deliver-the-rest",
        ),
        (
            after_a_restart(NOT_ACCEPTED_A_LIE),
            "ruling not-accepted-offline",
        ),
    ];
    for (ops, ruling) in cases {
        for (up, end) in [
            (true, "link up: refused (exit 65)"),
            (false, "link down: refused (exit 75)"),
        ] {
            let mut ops = ops.clone();
            ops.retain(|op| up || !matches!(op, lane::Op::LinkUp));
            let mut case = lane::Case::new(1, &ops, None).await;
            case.run().await;
            let said: Vec<_> = (case.person.counts.iter())
                .filter(|(what, _)| what.starts_with("untruthful"))
                .collect();
            assert!(
                matches!(said.as_slice(), [(what, 1)] if what.contains(ruling) && what.ends_with(end)),
                "{ruling}: {said:?}"
            );
            assert!(case.p12_seen.is_empty(), "{:#?}", case.p12_seen);
        }
    }
}

/// The sale before it was a known case of P12, by a name of its own: it stood in manual
/// reconciliation, nobody having ruled on it. With the ruling refused it is confirmed, and no
/// document waits for a person.
#[tokio::test]
async fn p12_knows_the_sale_before_a_document_wrongly_ruled_out() {
    let ops = a_sale_before_a_document_wrongly_ruled_out();
    let mut case = lane::Case::new(1, &ops, None).await;
    case.run().await;
    let undecided: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM fiscal_documents WHERE state = 'REQUIRES_MANUAL_RECONCILIATION'",
    )
    .fetch_one(case.lane.db())
    .await
    .unwrap();
    assert_eq!(undecided, 0);
    let sale = (case.w.reqs.iter())
        .find(|r| r.command == "SELL")
        .expect("the sale");
    let given = case.answers_given(&sale.idem);
    assert_eq!(given.first(), Some(&(Some(202), "IN_PROGRESS")));
    assert_eq!(given.last(), Some(&(Some(200), "ACK")), "{given:?}");
    assert!(case.p12_seen.is_empty(), "{:#?}", case.p12_seen);
}

/// The same steps, the drain's document never taken and the ruling true: no request is refused.
#[test]
fn p12_a_sale_before_a_document_truthfully_ruled_out_is_answered() {
    let mut ops = a_sale_before_a_document_wrongly_ruled_out();
    ops[3] = lane::Op::DropAt { n: 2, took: false };
    ops[6] = TRUTHFUL_RULING;
    let hits = lane::run_case_masked(1, &ops, false);
    assert!(hits.is_empty(), "{hits:#?}");
}

/// Cash rounding over the link, every property judged (P15 among them): each of its paths once —
/// online with change, returned, in a Z, the same request again and with another rounding, the six
/// wrong requests and the freed key; offline and delivered; held after a lost answer; never left and
/// re-issued offline; signed on the old tip and re-chained after a lost codes answer. The generated
/// cases of a PR's size meet them by chance; this holds them all.
#[test]
fn rounding_meets_each_of_its_paths_over_the_link() {
    use lane::{Down, Op};
    use rounded_request::{RoundedReceipt, WrongRounding};
    let paid = |is_return, goods_kop, rounding_kop, over_kop, card_kop, wrong| Op::Rounded {
        reg: 0,
        receipt: RoundedReceipt {
            is_return,
            goods_kop,
            rounding_kop,
            over_kop,
            split_kop: 0,
            card_kop,
            wrong,
        },
    };
    let ask =
        |is_return, goods, rounding, over, wrong| paid(is_return, goods, rounding, over, 0, wrong);
    let sale = |goods, rounding| ask(false, goods, rounding, 0, None);
    let wrong = |w, goods, rounding| ask(false, goods, rounding, 0, Some(w));
    let codes_lost = Op::OnCodes {
        fault: link::CodesFault::Drop { took: true },
        down: false,
    };
    let cases: [Vec<Op>; 5] = [
        vec![
            ask(false, 23_837, 13, 150, None),
            Op::ReplayLast { reg: 0 },
            Op::OtherRounding { reg: 0 },
            ask(true, 23_837, 13, 0, None),
            wrong(WrongRounding::TooLarge, 2_007, -57),
            wrong(WrongRounding::WithoutCash, 2_007, 3),
            paid(false, 6_051, 10, 0, 1_001, None),
            paid(
                false,
                2_007,
                10,
                0,
                2_100,
                Some(WrongRounding::CardAboveGoods),
            ),
            wrong(WrongRounding::TotalNotPositive, 37, -37),
            wrong(WrongRounding::NotTenKopecks, 2_007, 4),
            wrong(WrongRounding::NotSupported, 2_007, 3),
            sale(2_007, 3),
            Op::ZReport { reg: 0 },
        ],
        vec![
            Op::LinkDown(Down::Refused),
            sale(5_051, -1),
            ask(true, 5_051, -1, 0, None),
            Op::ZReport { reg: 0 },
            Op::LinkUp,
            Op::Ticks(3),
        ],
        vec![Op::DropAt { n: 1, took: true }, sale(5_051, -1)],
        vec![
            Op::RefuseAt { n: 1 },
            sale(5_051, -1),
            Op::ReplayLast { reg: 0 },
        ],
        vec![
            Op::Codes(gateway::Pool::Few),
            Op::LinkDown(Down::Refused),
            A_SALE,
            Op::LinkUp,
            codes_lost,
            Op::Ticks(6),
            sale(5_051, -1),
            sale(23_837, 13),
            Op::LinkUp,
            Op::Ticks(3),
        ],
    ];
    for ops in &cases {
        lane::run_case(1, ops);
    }
    let unmet: Vec<&&str> = (lane::rounding::ROUNDING_REACH.iter())
        .filter(|name| lane::reached(name) == 0)
        .collect();
    assert!(unmet.is_empty(), "never met: {unmet:?}");
}

/// The ledger oracle is clean.
async fn clean(lane: &Lane, at: &str) {
    let violations = scan(lane.db()).await;
    assert!(
        violations.is_empty(),
        "{at}: the ledger oracle: {violations:#?}"
    );
}

/// The documents the server of `fn_id` issued an id for, in its order: `(document id, its id)`.
fn at_server(lane: &Lane, fn_id: &str) -> Vec<(String, String)> {
    lane.link
        .peer(fn_id)
        .wire_issues()
        .into_iter()
        .map(|w| (w.document_id.unwrap_or_default(), w.id))
        .collect()
}

/// What the server holds for `fn_id` is the ledger's chain: every document it took is a row of
/// the ledger in an issued state, once, in the ledger's order; and every `ACK` row is at the server
/// under the number the ledger records.
async fn server_is_the_ledgers_chain(lane: &Lane, fn_id: &str, at: &str) {
    let docs = ledger(lane.db(), fn_id).await;
    let held = at_server(lane, fn_id);
    let mut last_lnd = 0;
    let mut seen = std::collections::HashSet::new();
    for (doc_id, id) in &held {
        assert!(seen.insert(doc_id.clone()), "{at}: registered twice: {id}");
        let doc = docs
            .iter()
            .find(|d| &d.document_id == doc_id)
            .unwrap_or_else(|| panic!("{at}: the server holds {id}, not a row of the ledger"));
        assert!(
            !matches!(doc.state.as_str(), "ABORTED" | "CANCELLED" | "REJECTED"),
            "{at}: the server holds a document the ledger did not issue: {doc:?}"
        );
        assert!(
            doc.lnd > last_lnd,
            "{at}: out of the ledger's order: {doc:?}"
        );
        last_lnd = doc.lnd;
    }
    for d in docs.iter().filter(|d| d.state == "ACK") {
        let found = held.iter().find(|(doc_id, _)| doc_id == &d.document_id);
        let Some((_, id)) = found else {
            panic!("{at}: an ACK row the server does not hold: {d:?}");
        };
        let number = d.server_fiscal_no.clone().or(d.offline_code.clone());
        assert_eq!(
            number.as_deref(),
            Some(id.as_str()),
            "{at}: the number of {d:?}"
        );
    }
}

/// Open register 0's shift online.
async fn open_online(lane: &mut Lane) {
    let a = lane
        .pos(0, "SHIFT_OPEN", "open-1", NO_GOODS)
        .await
        .expect("no kill");
    assert!(a.done() && a.code == "ACK", "{a:?}");
}

/// A sale of register 0 that must be done.
async fn sale_done(lane: &mut Lane, idem: &str) -> gateway::Answer {
    let a = lane.pos(0, "SELL", idem, CASH_SALE).await.expect("no kill");
    assert!(a.done(), "{idem}: {a:?}");
    a
}

async fn describe(lane: &Lane, fn_id: &str) -> String {
    let docs: Vec<String> = ledger(lane.db(), fn_id)
        .await
        .into_iter()
        .map(|d| format!("{}:{}:{}", d.lnd, d.doc_type, d.state))
        .collect();
    format!("{} {docs:?}", node_mode(lane.db(), fn_id).await)
}

/// The server lives for the whole case: two documents online; a clean restart (the
/// supervisor's start) keeps them, a sale after it chains on; a kill at the next send — the
/// request taken, the process dead — and the next start; rounds after it: the register ONLINE,
/// every document at the server once, in the ledger's order.
#[tokio::test]
async fn plumbing_the_server_survives_steps_restarts_and_kills() {
    let mut lane = Lane::new(1).await;
    let fn_id = lane.fns()[0].clone();
    open_online(&mut lane).await;
    sale_done(&mut lane, "sale-1").await;
    assert_eq!(at_server(&lane, &fn_id).len(), 2);
    server_is_the_ledgers_chain(&lane, &fn_id, "online").await;
    clean(&lane, "online").await;

    lane.reboot().await;
    assert_eq!(lane.boots, 2);
    assert_eq!(at_server(&lane, &fn_id).len(), 2, "kept across the restart");
    clean(&lane, "after the restart").await;
    sale_done(&mut lane, "sale-2").await;
    assert_eq!(at_server(&lane, &fn_id).len(), 3);
    server_is_the_ledgers_chain(&lane, &fn_id, "after the restart").await;

    lane.link.kill_at(1, true);
    let killed = lane.pos(0, "SELL", "sale-3", CASH_SALE).await;
    assert!(killed.is_none(), "the process died: {killed:?}");
    assert_eq!((lane.kills, lane.boots), (1, 3));
    assert!(!lane.link.kill_armed());
    assert_eq!(
        at_server(&lane, &fn_id).len(),
        4,
        "the request reached the server"
    );
    eprintln!("after the kill: {}", describe(&lane, &fn_id).await);
    clean(&lane, "after the kill").await;
    assert!(lane.ticks(3).await);
    eprintln!("three rounds later: {}", describe(&lane, &fn_id).await);
    clean(&lane, "the rounds after the kill").await;
    assert_eq!(node_mode(lane.db(), &fn_id).await, "ONLINE");
    server_is_the_ledgers_chain(&lane, &fn_id, "the rounds after the kill").await;
    assert_eq!(at_server(&lane, &fn_id).len(), 4);
}

/// A kill mark the step does not reach is cleared after it.
#[tokio::test]
async fn plumbing_a_kill_mark_beyond_the_step_is_cleared() {
    let mut lane = Lane::new(1).await;
    open_online(&mut lane).await;
    lane.link.kill_at(6, false);
    sale_done(&mut lane, "sale-1").await;
    assert!(!lane.link.kill_armed(), "cleared after the step");
    assert_eq!(lane.kills, 0);
}

/// The automatic offline entry reads the link: with the link `Refused` a sale is issued offline
/// at once; the link up, the rounds (the probe, the drain) deliver the session — its BEGIN, the
/// sale, its END — in the ledger's order.
#[tokio::test]
async fn plumbing_link_down_sells_offline_and_the_rounds_bring_it_back() {
    let mut lane = Lane::new(1).await;
    let fn_id = lane.fns()[0].clone();
    open_online(&mut lane).await;
    lane.link.set(LinkState::Refused);
    let a = sale_done(&mut lane, "offline-1").await;
    assert_eq!(a.code, "OFFLINE_LOCAL_ACK", "{a:?}");
    assert_eq!(node_mode(lane.db(), &fn_id).await, "OFFLINE");
    assert_eq!(
        at_server(&lane, &fn_id).len(),
        1,
        "nothing reached the server"
    );
    clean(&lane, "offline").await;

    lane.link.set(LinkState::Up);
    assert!(lane.ticks(3).await);
    eprintln!("back: {}", describe(&lane, &fn_id).await);
    clean(&lane, "back").await;
    assert_eq!(node_mode(lane.db(), &fn_id).await, "ONLINE");
    assert_eq!(at_server(&lane, &fn_id).len(), 4, "open, BEGIN, sale, END");
    server_is_the_ledgers_chain(&lane, &fn_id, "back").await;
}

/// A backlog of three; the drop mark at the second wire call from now — the round's probe is the
/// first, the drain's send of the session's BEGIN the second (the request taken, its answer lost):
/// the link is `Up` until then and `Silent` from that call on; the server holds what reached it;
/// the link up again, the rounds finish the drain — every document once, in order.
#[tokio::test]
async fn plumbing_drop_at_loses_the_answer_of_the_nth_call() {
    let mut lane = Lane::new(1).await;
    let fn_id = lane.fns()[0].clone();
    open_online(&mut lane).await;
    lane.link.set(LinkState::Refused);
    for i in 1..=3 {
        sale_done(&mut lane, &format!("offline-{i}")).await;
    }
    let calls = lane.link.calls();
    lane.link.drop_at(2, true);
    assert_eq!(lane.link.state(), LinkState::Up, "up until the drop");
    assert!(lane.ticks(1).await);
    assert!(lane.link.calls() >= calls + 2, "the drop's call was made");
    assert_eq!(lane.link.drops(), 1);
    assert_eq!(
        lane.link.state(),
        LinkState::Silent,
        "silent from the drop on"
    );
    eprintln!("after the drop: {}", describe(&lane, &fn_id).await);
    clean(&lane, "the drop").await;
    server_is_the_ledgers_chain(&lane, &fn_id, "the drop").await;

    let after_drop = describe(&lane, &fn_id).await;
    lane.link.set(LinkState::Up);
    assert!(lane.ticks(10).await);
    clean(&lane, "back").await;
    let probe: Vec<String> = sqlx::query_scalar(
        "SELECT event_type || ' ' || COALESCE(event_payload_json, '') FROM audit_log \
         WHERE event_type LIKE 'RETURN_ONLINE_PROBE%' OR event_type LIKE 'OFFLINE_DRAIN%' \
         ORDER BY audit_id DESC LIMIT 4",
    )
    .fetch_all(lane.db())
    .await
    .unwrap();
    assert_eq!(
        node_mode(lane.db(), &fn_id).await,
        "ONLINE",
        "\nTRACE after the drop: {after_drop}\nTRACE back: {}\nTRACE the server's session open: \
         {}\nTRACE {}",
        describe(&lane, &fn_id).await,
        lane.link.peer(&fn_id).server_session_open(),
        probe.join("\nTRACE "),
    );
    server_is_the_ledgers_chain(&lane, &fn_id, "back").await;
    assert_eq!(
        at_server(&lane, &fn_id).len(),
        6,
        "open, BEGIN, three sales, END"
    );
}

/// The half-open link: the reachability check says yes, the status question is answered, nothing
/// else; nothing reaches the server.
#[tokio::test]
async fn plumbing_half_open_answers_only_the_status_question() {
    let mut lane = Lane::new(1).await;
    let fn_id = lane.fns()[0].clone();
    open_online(&mut lane).await;
    lane.link.set(LinkState::Refused);
    sale_done(&mut lane, "offline-1").await;
    lane.link.set(LinkState::HalfOpen);
    assert!(lane.link.reachable());
    let (status, sends) = (
        lane.link.served(CallKind::Status),
        lane.link.served(CallKind::Send),
    );
    assert!(lane.ticks(2).await);
    assert!(
        lane.link.served(CallKind::Status) > status,
        "the status answered"
    );
    assert_eq!(
        lane.link.served(CallKind::Send),
        sends,
        "no send reached the server"
    );
    assert_eq!(
        at_server(&lane, &fn_id).len(),
        1,
        "nothing reached the server"
    );
    assert_eq!(lane.link.state(), LinkState::HalfOpen);
    eprintln!("half-open: {}", describe(&lane, &fn_id).await);
    clean(&lane, "half-open").await;
}

/// A register sells offline over an online sale whose answer was lost, the link half-open; with
/// `next_shift` it also closes the shift and opens the next one there. Then a clean restart and an
/// hour of rounds, the link as it was. Gives the node's mode, the next sale's answer, and the
/// reasons recorded for not going offline again; the link comes back at the end and the register
/// sells.
async fn a_restart_over_a_lost_answer(next_shift: bool) -> (String, String, Vec<String>) {
    let mut lane = Lane::new(1).await;
    let fn_id = lane.fns()[0].clone();
    open_online(&mut lane).await;
    lane.link.set(LinkState::HalfOpen);
    let lost = lane
        .pos(0, "SELL", "lost", CASH_SALE)
        .await
        .expect("no kill");
    assert!(!lost.done(), "{lost:?}");
    assert!(lane.ticks(10).await);
    assert_eq!(node_mode(lane.db(), &fn_id).await, "OFFLINE");
    sale_done(&mut lane, "offline-1").await;
    if next_shift {
        for (command, idem) in [("Z_REPORT", "z"), ("SHIFT_OPEN", "open-2")] {
            let a = lane.pos(0, command, idem, NO_GOODS).await.expect("no kill");
            assert!(a.done(), "{command}: {a:?}");
        }
        sale_done(&mut lane, "offline-2").await;
    }

    lane.reboot().await;
    assert!(lane.ticks(60).await);
    let mode = node_mode(lane.db(), &fn_id).await;
    let sale = lane
        .pos(0, "SELL", "after-the-restart", CASH_SALE)
        .await
        .expect("no kill");
    let why: Vec<String> = sqlx::query_scalar(
        "SELECT json_extract(event_payload_json, '$.why') FROM audit_log \
         WHERE event_type = 'AUTO_GO_OFFLINE_NOT_ENTERED' ORDER BY audit_id",
    )
    .fetch_all(lane.db())
    .await
    .unwrap();
    clean(&lane, "after the restart").await;

    lane.link.set(LinkState::Up);
    assert!(lane.ticks(lane::B).await);
    sale_done(&mut lane, "the-link-is-back").await;
    clean(&lane, "the link is back").await;
    (mode, sale.code, why)
}

/// The restart puts the classic stop back, and the first pass that cannot ask the tax service
/// sends the register offline again: it goes on selling.
#[tokio::test]
async fn a_restart_over_a_lost_answer_goes_on_selling_offline() {
    let (mode, sale, why) = a_restart_over_a_lost_answer(false).await;
    assert_eq!(
        (mode.as_str(), sale.as_str()),
        ("OFFLINE", "OFFLINE_LOCAL_ACK")
    );
    assert!(why.is_empty(), "{why:?}");
}

/// The same with the next shift opened during the outage: back in its own offline session the
/// register's shift is not judged (bd `PRRO_GATE-9dvx`; found by `harness_link_registration`).
#[tokio::test]
async fn a_restart_over_a_lost_answer_goes_on_selling_in_a_shift_opened_offline() {
    let (mode, sale, why) = a_restart_over_a_lost_answer(true).await;
    assert_eq!(
        (mode.as_str(), sale.as_str()),
        ("OFFLINE", "OFFLINE_LOCAL_ACK")
    );
    assert!(why.is_empty(), "{why:?}");
}

/// A kill at the second wire call of a round: the round's process dies, the next start runs; the
/// rounds after it finish the drain — every document once, in order.
#[tokio::test]
async fn plumbing_a_kill_inside_a_round_starts_the_gateway_again() {
    let mut lane = Lane::new(1).await;
    let fn_id = lane.fns()[0].clone();
    open_online(&mut lane).await;
    lane.link.set(LinkState::Refused);
    for i in 1..=2 {
        sale_done(&mut lane, &format!("offline-{i}")).await;
    }
    lane.link.set(LinkState::Up);
    lane.link.kill_at(2, true);
    assert!(!lane.ticks(1).await, "the round's process died");
    assert_eq!((lane.kills, lane.boots), (1, 2));
    eprintln!(
        "after the kill in a round: {}",
        describe(&lane, &fn_id).await
    );
    clean(&lane, "after the kill").await;
    server_is_the_ledgers_chain(&lane, &fn_id, "after the kill").await;
    assert!(lane.ticks(10).await);
    eprintln!("back: {}", describe(&lane, &fn_id).await);
    clean(&lane, "back").await;
    assert_eq!(node_mode(lane.db(), &fn_id).await, "ONLINE");
    server_is_the_ledgers_chain(&lane, &fn_id, "back").await;
    assert_eq!(
        at_server(&lane, &fn_id).len(),
        5,
        "open, BEGIN, two sales, END"
    );
}

/// The audit rows that tell what became of a codes request, oldest first.
async fn codes_story(lane: &Lane) -> String {
    let rows: Vec<String> = sqlx::query_scalar(
        "SELECT severity || ' ' || event_type || ' ' || COALESCE(event_payload_json, '') \
         FROM audit_log WHERE event_type LIKE '%REPLENISH%' OR event_type LIKE '%CODES%' \
            OR event_type LIKE 'TIP_GUARD%' OR event_type LIKE '%RECHAIN%' \
            OR severity = 'CRITICAL' ORDER BY audit_id",
    )
    .fetch_all(lane.db())
    .await
    .unwrap();
    rows.join("\nTRACE   ")
}

/// A shift opened online and a one-sale outage delivered: the pool is short, the service asks for
/// codes in the round that finishes the delivery or in one after it, and `fault` meets the request.
/// Gives the rounds it took.
async fn a_codes_request_under(lane: &mut Lane, fault: Option<link::CodesFault>) -> usize {
    open_online(lane).await;
    lane.link.set(LinkState::Refused);
    sale_done(lane, "outage-1").await;
    lane.link.set(LinkState::Up);
    if let Some(fault) = fault {
        lane.link.on_codes(fault);
    }
    for round in 1..=8 {
        // A kill mark is for one step only.
        if let Some(fault @ link::CodesFault::Kill { .. }) = fault {
            lane.link.on_codes(fault);
        }
        lane.ticks(1).await;
        // A request that could not open its connection leaves the link `Refused` behind it.
        let never_left = matches!(fault, Some(link::CodesFault::Refuse))
            && lane.link.state() == LinkState::Refused;
        if lane.link.served(CallKind::Codes) > 0 || never_left {
            return round;
        }
    }
    panic!(
        "no codes request in eight rounds\nTRACE   {}",
        codes_story(lane).await
    );
}

/// The register's codes: `(in its table, of them unused)`.
async fn codes_of(lane: &Lane, fn_id: &str) -> (i64, i64) {
    sqlx::query_as(
        "SELECT COUNT(*), COUNT(*) FILTER (WHERE consumed_at IS NULL) FROM offline_codes \
         WHERE fiscal_number = ?",
    )
    .bind(fn_id)
    .fetch_one(lane.db())
    .await
    .unwrap()
}

/// The automatic request for offline codes in the round, answered by the server from its own
/// state: the register's whole unused stock (the four it still holds) topped up to the size asked
/// for with fresh ones, the server's tip moved, the next sale chained on it. The register adds the
/// fresh ones only.
#[tokio::test]
async fn plumbing_the_loop_asks_for_codes_and_the_server_gives_fresh_ones() {
    let mut lane = Lane::with_pool(1, gateway::Pool::Few).await;
    let fn_id = lane.fns()[0].clone();
    a_codes_request_under(&mut lane, None).await;
    let calls = lane.link.take_codes_calls();
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert_eq!(calls[0].given, gateway::ASK_FOR as usize, "{calls:?}");
    assert_eq!(calls[0].shift_state, "OPENED", "{calls:?}");
    let peer = lane.link.peer(&fn_id);
    let (issued, used) = (peer.issued_codes(), peer.used_codes());
    let distinct: std::collections::HashSet<&String> = issued.iter().collect();
    assert_eq!(distinct.len(), issued.len(), "{issued:?}");
    let few = gateway::FEW_CODES;
    let held = (issued[..few].iter())
        .filter(|c| calls[0].codes.contains(c))
        .count();
    let fresh = issued.len() - few;
    assert!(held > 0 && fresh > 0, "{calls:?}");
    assert_eq!(held + fresh, calls[0].given, "{calls:?}");
    assert!(calls[0].codes.iter().all(|c| !used.contains(c)), "{used:?}");
    let (rows, unused) = codes_of(&lane, &fn_id).await;
    assert_eq!(
        (rows as usize, unused as usize),
        (few + fresh, held + fresh),
        "{}",
        codes_story(&lane).await
    );
    let a = sale_done(&mut lane, "after").await;
    assert_eq!(a.code, "ACK", "{a:?}");
    clean(&lane, "after the codes").await;
}

/// The one request after an adoption, through the lane: the register worked under another program and
/// is adopted before its first shift, with no codes; the server gives them before the shift is open
/// (P10 admits it), and an outage right after the shift open is sold through. Later the register is
/// adopted again with its shift closed: the server's latest document is its own, so nothing is asked.
#[test]
fn the_one_codes_request_after_an_adoption_is_made_with_the_shift_closed() {
    use lane::Op;
    lane::run_case(
        1,
        &[
            Op::Codes(gateway::Pool::Empty),
            Op::OtherProgramBefore { reg: 0 },
            Op::LinkDown(lane::Down::Refused),
            A_SALE,
            Op::LinkUp,
            Op::Ticks(4),
            Op::ZReport { reg: 0 },
            Op::Person {
                reg: 0,
                press: lane::person::Press::AdoptRegister,
            },
            Op::Ticks(2),
            Op::ShiftOpen { reg: 0 },
            A_SALE,
        ],
    );
    assert_eq!(lane::reached("codes: the one request after an adoption"), 1);
}

/// The answer of a taken request lost, the link down, two sales on the OLD tip, the link up: the
/// drain finds the request as the tax service's latest check, re-chains the tail and delivers it.
#[tokio::test]
async fn plumbing_a_lost_codes_answer_and_the_tail_re_chained() {
    let mut lane = Lane::with_pool(1, gateway::Pool::Few).await;
    let fn_id = lane.fns()[0].clone();
    a_codes_request_under(&mut lane, Some(link::CodesFault::Drop { took: true })).await;
    let a = sale_done(&mut lane, "offline-1").await;
    assert_eq!(a.code, "OFFLINE_LOCAL_ACK", "{a:?}");
    lane.link.set(LinkState::Up);
    assert!(lane.ticks(10).await);
    let story = codes_story(&lane).await;
    assert_eq!(
        node_mode(lane.db(), &fn_id).await,
        "ONLINE",
        "{}\nTRACE   {story}",
        describe(&lane, &fn_id).await
    );
    assert!(
        story.contains("OFFLINE_TAIL_RECHAINED"),
        "\nTRACE   {story}"
    );
    clean(&lane, "re-chained").await;
    server_is_the_ledgers_chain(&lane, &fn_id, "re-chained").await;
}

/// Where the person finds the register after the process died at a TAKEN codes request.
#[derive(Clone, Copy, PartialEq, Eq)]
enum AfterTheKill {
    /// The link up at the start.
    LinkUp,
    /// The link down at the start; a sale offline; the link back.
    OfflineSale,
    /// The link down at the start, then back; a sale online.
    OnlineSale,
    /// No death: only the request's answer lost; a sale online over a half-open link; the link back.
    AnswerLostThenHalfOpenSale,
}

/// The process dies at the automatic codes request, the server took it; six rounds of the link up
/// later the person does `acts` one by one (a button, or `sale` / `z` from the POS). Gives the last
/// sale's answer code, the register's mode, and the story.
async fn after_a_kill_at_a_taken_codes_request(
    after: AfterTheKill,
    acts: &[&str],
) -> (String, String, String) {
    use prro::operator_actions::ActionRequest;
    let mut said = Vec::new();
    let mut last_sale = String::new();
    let (down, up_before_the_sale) = (
        after != AfterTheKill::LinkUp,
        after == AfterTheKill::OnlineSale,
    );
    let mode;
    {
        let mut lane = Lane::with_pool(1, gateway::Pool::Few).await;
        let fn_id = lane.fns()[0].clone();
        if after == AfterTheKill::AnswerLostThenHalfOpenSale {
            a_codes_request_under(&mut lane, Some(link::CodesFault::Drop { took: true })).await;
            lane.link.set(LinkState::HalfOpen);
        } else {
            lane.link.down_after_a_codes_kill(down);
            a_codes_request_under(&mut lane, Some(link::CodesFault::Kill { took: true })).await;
            assert_eq!(lane.kills, 1);
        }
        said.push(format!(
            "after the request: {}",
            describe(&lane, &fn_id).await
        ));
        if up_before_the_sale {
            lane.link.set(LinkState::Up);
        }
        let a = lane.pos(0, "SELL", "after", CASH_SALE).await;
        said.push(format!("a sale: {a:?}"));
        lane.link.set(LinkState::Up);
        lane.ticks(6).await;
        said.push(format!("6 rounds: {}", describe(&lane, &fn_id).await));
        let fiscal_number = fn_id.clone();
        let reason = "probe".to_string();
        for name in acts.iter().copied() {
            if name == "z" {
                // A SENIOR cashier's, as `Press::SeniorCashiersZ`.
                use prro::db::repositories::cashier_roles::{replace_for_register, CashierRole};
                let role = CashierRole {
                    fiscal_number: fn_id.clone(),
                    cashier_id: lane.registers[0].cashier.clone(),
                    senior: true,
                    dps_status: Some(1),
                    matched_by: "SKI".into(),
                    refreshed_at: "2026-12-23T00:00:00Z".into(),
                };
                replace_for_register(lane.db(), &fn_id, &[role])
                    .await
                    .unwrap();
                let idem = format!("z-{}", said.len());
                let a = lane.pos(0, "Z_REPORT", &idem, NO_GOODS).await;
                said.push(format!("a Z: {a:?} -> {}", describe(&lane, &fn_id).await));
                continue;
            }
            if name == "sale" {
                lane.ticks(6).await;
                let idem = format!("again-{}", said.len());
                let a = lane.pos(0, "SELL", &idem, CASH_SALE).await;
                last_sale = a.as_ref().map(|a| a.code.clone()).unwrap_or_default();
                said.push(format!("a sale: {a:?}"));
                said.push(describe(&lane, &fn_id).await);
                continue;
            }
            let held: Option<(String, bool)> = sqlx::query_as(
                "SELECT lower(hex(r.reservation_id)), fd.offline_fiscal_no IS NOT NULL \
                 FROM node_state ns JOIN delivery_reservation r \
                      ON r.reservation_id = ns.active_delivery_reservation_id \
                 JOIN fiscal_documents fd ON fd.document_id = r.document_id \
                 WHERE ns.fiscal_number = ?",
            )
            .bind(&fn_id)
            .fetch_optional(lane.db())
            .await
            .unwrap();
            let fiscal_number = fiscal_number.clone();
            let reason = reason.clone();
            let rule = |resolution: &str| {
                held.as_ref()
                    .map(|(reservation, _)| ActionRequest::ResolveOperatorPending {
                        fiscal_number: fn_id.clone(),
                        reservation_id: reservation.clone(),
                        resolution: resolution.to_string(),
                        accepted_fiscal_number: None,
                        mac_seed: None,
                    })
            };
            let action = match name {
                "recheck-tip" => Some(ActionRequest::RecheckTip { fiscal_number }),
                "adopt-register" => Some(ActionRequest::AdoptRegister {
                    fiscal_number,
                    next_z_number: None,
                    dry_run: false,
                    resume_after_other_program: true,
                }),
                "check-held" => Some(ActionRequest::CheckHeld { fiscal_number }),
                "retry-delivery" => Some(ActionRequest::RetryDelivery { fiscal_number }),
                "resume-delivery" => Some(ActionRequest::ResumeDelivery { fiscal_number }),
                "reset-stop-mode" => Some(ActionRequest::ResetStopMode {
                    fiscal_number,
                    reason,
                }),
                "deliver-rest" => rule("not-accepted-offline-deliver-rest"),
                // The seed the tax service's latest check gives: the hash of its content — the
                // server's own tip (its `-12` names it too). Nothing held: no reservation to name.
                "mac-reseed" => Some(ActionRequest::ResolveOperatorPending {
                    fiscal_number: fn_id.clone(),
                    reservation_id: held
                        .as_ref()
                        .map_or_else(|| "00".repeat(16), |(reservation, _)| reservation.clone()),
                    resolution: "mac-reseed".into(),
                    accepted_fiscal_number: None,
                    mac_seed: lane
                        .link
                        .peer(&fn_id)
                        .tip()
                        .map(|t| t.iter().map(|b| format!("{b:02x}")).collect()),
                }),
                _ => rule(if held.as_ref().is_some_and(|h| h.1) {
                    "not-accepted-offline"
                } else {
                    "not-accepted"
                }),
            };
            let Some(action) = action else { continue };
            let report = lane.press(action).await.map(|p| p.report);
            said.push(format!(
                "{name}: {} -> {}",
                report.unwrap_or_default().replace("\nTRACE", ""),
                describe(&lane, &fn_id).await
            ));
        }
        mode = node_mode(lane.db(), &fn_id).await;
        let settled: Vec<String> = sqlx::query_scalar(
            "SELECT json_extract(event_payload_json, '$.outcome') || ' by ' \
                    || json_extract(event_payload_json, '$.trigger') \
             FROM audit_log WHERE event_type = 'OFFLINE_CODES_REQUEST_CLEARED' ORDER BY audit_id",
        )
        .fetch_all(lane.db())
        .await
        .unwrap();
        said.push(format!("the lost answer settled: {settled:?}"));
        said.push(codes_story(&lane).await);
    }
    let cut: Vec<String> = said
        .iter()
        .flat_map(|l| {
            let chars: Vec<char> = l.chars().take(800).collect();
            chars
                .chunks(260)
                .map(|c| c.iter().collect::<String>())
                .collect::<Vec<_>>()
        })
        .collect();
    (last_sale, mode, cut.join("\nTRACE   "))
}

/// CODES-2, the link up at the start. The PC dies at the automatic request for offline codes, after
/// the tax service took it. Before bd `PRRO_GATE-ch3j` nothing in the ledger explained the tax
/// service's tip, the start's tip guard blocked the register, and nothing the product offers brought
/// it back. Now the request's intent is on record before the call: the start makes it a lost answer,
/// finds the tax service's latest check to be it, and the register sells.
#[tokio::test]
async fn codes_2_a_kill_at_a_taken_codes_request_blocks_the_register() {
    let acts = [
        "recheck-tip",
        "adopt-register",
        "check-held",
        "mac-reseed",
        // The sale before the Z: the register sells now, so the Z closes the shift.
        "sale",
        "z",
    ];
    let (sale, mode, story) =
        after_a_kill_at_a_taken_codes_request(AfterTheKill::LinkUp, &acts).await;
    assert_eq!(
        (sale.as_str(), mode.as_str()),
        ("ACK", "ONLINE"),
        "\nTRACE   {story}"
    );
}

/// CODES-2, the link down at the start and a sale made offline. Before bd `PRRO_GATE-ch3j` the drain
/// could not explain the tax service's tip and the session's BEGIN was refused for the chain and
/// held, with no way out but the customer's receipt cancelled. Now the start's lost answer explains
/// it: the drain re-chains the tail onto the request and delivers it.
#[tokio::test]
async fn codes_2_a_kill_at_a_taken_codes_request_holds_the_offline_tail() {
    let acts = [
        "retry-delivery",
        "mac-reseed",
        "deliver-rest",
        "resume-delivery",
        "sale",
    ];
    let (sale, mode, story) =
        after_a_kill_at_a_taken_codes_request(AfterTheKill::OfflineSale, &acts).await;
    assert_eq!(
        (sale.as_str(), mode.as_str()),
        ("ACK", "ONLINE"),
        "\nTRACE   {story}"
    );
}

/// CODES-2 with an online sale after it, the link down at the start and back before the sale. The
/// sale used to be held for the chain until a `mac-reseed` (and was not registered itself). Now the
/// start marked the register, the sale's own step settles the request first, and nothing is left for
/// the person's two buttons.
#[tokio::test]
async fn a_kill_at_a_taken_codes_request_then_an_online_sale_is_freed_by_mac_reseed() {
    let acts = ["retry-delivery", "mac-reseed", "sale", "sale"];
    let (sale, mode, story) =
        after_a_kill_at_a_taken_codes_request(AfterTheKill::OnlineSale, &acts).await;
    assert_eq!(
        (sale.as_str(), mode.as_str()),
        ("ACK", "ONLINE"),
        "\nTRACE   {story}"
    );
    assert!(
        story.contains("the lost answer settled: [\"processed by before_document\"]")
            && story
                .matches("Some(Answer { status: 200, code: \"ACK\"")
                .count()
                == 3,
        "the sale after the death, and the two more\nTRACE   {story}"
    );
}

/// What was CODES-4 (bd `PRRO_GATE-7xpb`). The answer of a taken codes request is lost; before
/// anything can ask the tax service again, a receipt is sold over a half-open link: it is signed on
/// the old seed, never arrives, and is held. When the link is back the tax service's latest check is
/// OUR request, and the held resolver used to wait for a person over it. Now it sends the receipt
/// once more, is refused for the chain with both hashes named, and takes it out: nothing is left for
/// the person's three buttons, and the next receipt is chained on the request.
#[tokio::test]
async fn codes_4_a_receipt_held_behind_our_own_lost_codes_request() {
    let (sale, mode, story) = after_a_kill_at_a_taken_codes_request(
        AfterTheKill::AnswerLostThenHalfOpenSale,
        &["check-held", "retry-delivery", "mac-reseed", "sale"],
    )
    .await;
    assert_eq!(
        (sale.as_str(), mode.as_str()),
        ("ACK", "ONLINE"),
        "\nTRACE   {story}"
    );
}

/// The same, and the person who would have ruled it "not accepted" — the way out before bd
/// `PRRO_GATE-7xpb`, hence the name — finds nothing held: the resolver took the receipt out and
/// settled the lost answer in the same transaction. The next receipts are chained on the request.
#[tokio::test]
async fn a_receipt_held_behind_our_own_lost_codes_request_is_ruled_not_accepted() {
    let (sale, mode, story) = after_a_kill_at_a_taken_codes_request(
        AfterTheKill::AnswerLostThenHalfOpenSale,
        &["not-accepted", "sale", "sale"],
    )
    .await;
    assert_eq!(
        (sale.as_str(), mode.as_str()),
        ("ACK", "ONLINE"),
        "\nTRACE   {story}"
    );
    assert!(
        story.contains("the lost answer settled: [\"processed by held_document\"]"),
        "\nTRACE   {story}"
    );
}

/// The receipt behind our own lost request through the lane, by a second road: the request's answer
/// is lost because the process died at it (the link gone with it; the start made it a lost answer),
/// the receipt is sold over a half-open link. The settle used to give one truthful ruling here
/// (hence the name); now the resolver takes the receipt out, and nobody rules.
#[test]
fn codes_4_after_a_death_at_the_request_is_ruled_once_in_the_settle() {
    use lane::Op;
    lane::run_case(
        1,
        &[
            Op::Codes(gateway::Pool::Few),
            Op::LinkDown(lane::Down::Refused),
            A_SALE,
            Op::LinkUp,
            Op::OnCodes {
                fault: link::CodesFault::Kill { took: true },
                down: true,
            },
            Op::Ticks(6),
            Op::LinkDown(lane::Down::HalfOpen),
            A_SALE,
        ],
    );
    assert_eq!(taken_out_and_ruled(), (1, 0));
}

/// Of the receipts behind our own lost codes request: taken out by the resolver, ruled by a person.
fn taken_out_and_ruled() -> (usize, usize) {
    use lane::codes::{BEHIND_A_PERSONS, BEHIND_TAKEN_OUT};
    (
        lane::counted(BEHIND_TAKEN_OUT),
        lane::counted(BEHIND_A_PERSONS),
    )
}

/// The answer lost at a drop, the receipt sold over the half-open link, then `after`.
fn a_receipt_behind_our_lost_request(after: &[lane::Op]) {
    use lane::Op;
    let mut ops = vec![
        Op::Codes(gateway::Pool::Few),
        Op::LinkDown(lane::Down::Refused),
        A_SALE,
        Op::LinkUp,
        Op::OnCodes {
            fault: link::CodesFault::Drop { took: true },
            down: false,
        },
        Op::Ticks(6),
        Op::LinkDown(lane::Down::HalfOpen),
        A_SALE,
    ];
    ops.extend_from_slice(after);
    lane::run_case(1, &ops);
}

/// The rule through the lane: the resolver takes the receipt out, and nobody rules.
#[test]
fn a_receipt_behind_our_lost_request_is_taken_out_by_the_resolver() {
    a_receipt_behind_our_lost_request(&[]);
    assert_eq!(taken_out_and_ruled(), (1, 0));
}

/// A restart with the link up changes nothing: the register is stopped over the receipt, the boot tip
/// guard passes a stopped register by, so the request is still the resolver's to settle.
#[test]
fn a_receipt_behind_our_lost_request_is_taken_out_after_a_start() {
    a_receipt_behind_our_lost_request(&[lane::Op::LinkUp, lane::Op::Reboot]);
    assert_eq!(taken_out_and_ruled(), (1, 0));
}

/// A Z sold offline over the receipt counted it: the receipt is a person's, whatever the server's
/// latest check is.
#[test]
fn a_receipt_behind_our_lost_request_counted_by_a_z_is_a_persons() {
    let z = lane::Op::ZReport { reg: 0 };
    a_receipt_behind_our_lost_request(&[lane::Op::Ticks(10), z]);
    assert_eq!(taken_out_and_ruled(), (0, 1));
}

/// The PC dies at the question a sale asks first while a lost codes answer is outstanding
/// (`settle_before_document`): the request is in the inbox, no document of it exists. Then the start,
/// the same request asked again, and a sale with a new key. `fault`: how the codes request was
/// lost. Gives the reaper's rows and the story.
async fn a_kill_at_the_question_before_the_document(
    fault: link::CodesFault,
) -> (Vec<String>, Vec<String>, String) {
    let mut lane = Lane::with_pool(1, gateway::Pool::Few).await;
    let fn_id = lane.fns()[0].clone();
    a_codes_request_under(&mut lane, Some(fault)).await;
    lane.link.set(LinkState::Up);
    let mut said = vec![describe(&lane, &fn_id).await];
    lane.link.kill_at(1, false);
    let mut answers = Vec::new();
    for idem in ["dies", "dies", "new"] {
        let a = lane.pos(0, "SELL", idem, CASH_SALE).await;
        answers.push(a.as_ref().map(|a| a.code.clone()).unwrap_or_default());
        said.push(format!(
            "{idem}: {a:?} -> {}",
            describe(&lane, &fn_id).await
        ));
    }
    assert_eq!(lane.kills, 1, "\nTRACE   {}", said.join("\nTRACE   "));
    let reaped: Vec<String> = sqlx::query_scalar(
        "SELECT severity || ' ' || event_type || ' ' || COALESCE(event_payload_json, '') \
         FROM audit_log WHERE event_type LIKE 'INBOX_REAPER%' ORDER BY audit_id",
    )
    .fetch_all(lane.db())
    .await
    .unwrap();
    said.extend(reaped.iter().cloned());
    (reaped, answers, said.join("\nTRACE   "))
}

/// What was CODES-5 (2400 cases on 34f41565, seed 3f840654; fixed, bd `PRRO_GATE-dc34`). The PC
/// dies while a sale waits for the answer that settles a lost codes request: nothing was
/// fiscalised, and the start writes a Warning (`INBOX_REAPER_STOPPED_BEFORE_DOCUMENT`), no Critical
/// row, for an ordinary power cut.
#[tokio::test]
async fn codes_5_a_kill_at_the_question_before_a_document_is_a_critical_row() {
    let (reaped, _, story) =
        a_kill_at_the_question_before_the_document(link::CodesFault::Drop { took: true }).await;
    assert!(
        reaped.iter().all(|r| !r.starts_with("CRITICAL")),
        "\nTRACE   {story}"
    );
}

/// What was CODES-5's second road (1024 cases of `harness_link_multi_fn` on ffa36242, seed
/// c84a0de8): the codes request never LEFT — its connection could not be opened. That is no lost
/// answer (`OFFLINE_CODES_REQUEST_NOT_SENT`), so the next online sale asks no question first: the PC
/// dies at the sale's own send, and no Critical row is written.
#[tokio::test]
async fn codes_5_a_kill_at_the_question_after_a_request_that_never_left_is_a_critical_row() {
    let (reaped, _, story) =
        a_kill_at_the_question_before_the_document(link::CodesFault::Refuse).await;
    assert!(
        reaped.iter().all(|r| !r.starts_with("CRITICAL")),
        "\nTRACE   {story}"
    );
}

/// What such a death costs: the same request is refused for good, a new one sells.
#[tokio::test]
async fn a_request_that_died_before_its_document_is_refused_and_a_new_one_sells() {
    let (_, answers, story) =
        a_kill_at_the_question_before_the_document(link::CodesFault::Drop { took: true }).await;
    assert_eq!(answers, ["", "INBOX_REJECTED", "ACK"], "\nTRACE   {story}");
}

/// The death at the question through the lane, over a half-open link (P4 judges a sale asked so):
/// no Critical row (P6 admits none), the killed request excused, its replay refused by name, a new
/// sale judged as any.
#[test]
fn a_death_at_the_question_writes_no_critical_row_after_a_lost_answer() {
    a_death_at_the_question_through_the_lane(link::CodesFault::Drop { took: true });
}

/// The same story with a codes request that never left: there is no question to die at, the death is
/// at the sale's own send.
#[test]
fn a_death_at_the_question_writes_no_critical_row_after_a_request_that_never_left() {
    a_death_at_the_question_through_the_lane(link::CodesFault::Refuse);
}

/// The same by a third road: the process died at the codes request, the link gone with it, and the
/// start made the request a lost answer.
#[test]
fn a_death_at_the_question_writes_no_critical_row_after_a_death_at_the_request() {
    a_death_at_the_question_through_the_lane(link::CodesFault::Kill { took: true });
}

fn a_death_at_the_question_through_the_lane(fault: link::CodesFault) {
    use lane::Op;
    let down = matches!(fault, link::CodesFault::Kill { .. });
    let mut ops = vec![
        Op::Codes(gateway::Pool::Few),
        Op::LinkDown(lane::Down::Refused),
        A_SALE,
        Op::LinkUp,
        Op::OnCodes { fault, down },
        Op::Ticks(6),
        Op::LinkDown(lane::Down::HalfOpen),
    ];
    if down {
        // P4 demands a sale by then, so the lane's own kill has to be excused.
        ops.push(Op::Ticks(10));
    }
    ops.extend([
        Op::Kill { n: 1, took: false },
        A_SALE,
        Op::ReplayLast { reg: 0 },
        Op::LinkUp,
        A_SALE,
    ]);
    lane::run_case(1, &ops);
}

/// CODES-1. The link drops the answer of the automatic request for offline codes, and the journal
/// gets two Critical rows, though the register goes on selling and settles it by itself.
#[tokio::test]
#[ignore = "CODES-1: a known finding, not fixed"]
async fn codes_1_a_lost_codes_answer_is_a_critical_row() {
    let mut lane = Lane::with_pool(1, gateway::Pool::Few).await;
    a_codes_request_under(&mut lane, Some(link::CodesFault::Drop { took: true })).await;
    let critical: Vec<String> =
        sqlx::query_scalar("SELECT event_type FROM audit_log WHERE severity = 'CRITICAL'")
            .fetch_all(lane.db())
            .await
            .unwrap();
    assert!(critical.is_empty(), "\nTRACE   {critical:?}");
}

/// A document (`SELL`, or the `SHIFT_OPEN` of the next shift) killed at the question about it, in
/// `KVT1` since the start; then 10 rounds, the first of them asking for codes.
async fn a_codes_request_over_a_kvt1_document(doc: &str) -> (Lane, Vec<String>) {
    let mut lane = Lane::with_pool(1, gateway::Pool::Few).await;
    let fn_id = lane.fns()[0].clone();
    open_online(&mut lane).await;
    lane.link.set(LinkState::Refused);
    sale_done(&mut lane, "outage-1").await;
    lane.link.set(LinkState::Up);
    // The request's own moment is the first round the register is back; a death at it (it never
    // left) puts the next one to the round after the document's death.
    for _ in 0..8 {
        if lane.kills > 0 {
            break;
        }
        lane.link.on_codes(link::CodesFault::Kill { took: false });
        lane.ticks(1).await;
    }
    let mut said = vec![format!(
        "kills {}: {}",
        lane.kills,
        describe(&lane, &fn_id).await
    )];
    let payload = if doc == "SELL" { CASH_SALE } else { NO_GOODS };
    if doc == "SHIFT_OPEN" {
        let z = lane.pos(0, "Z_REPORT", "z-0", NO_GOODS).await;
        said.push(format!("the Z of the shift before: {z:?}"));
    }
    // At the question about the document, right after its send. A sale has one call more in front:
    // the death at the codes request is a lost answer, and the register's next document asks about
    // it first. (The `SHIFT_OPEN` comes after a Z, whose acceptance settled it.)
    lane.link.kill_at(if doc == "SELL" { 3 } else { 2 }, true);
    let a = lane.pos(0, doc, "killed", payload).await;
    said.push(format!("the {doc}: {a:?}"));
    said.push(describe(&lane, &fn_id).await);
    lane.ticks(10).await;
    said.push(format!("10 rounds: {}", describe(&lane, &fn_id).await));
    (lane, said)
}

/// CODES-3, fixed (rule G9 of the one reading of the tax service's answer): the document in `KVT1`
/// under our own codes request needs no cure any more — the request was built on the document, so the
/// tax service holds it, and the pass itself brings it to `ACK` and says so by its row. The test
/// keeps the name of the finding's time: a cash-in cured it then; now one after it changes nothing.
/// No tick counts towards the five-tick bound, and the shift of a `SHIFT_OPEN` stays open.
#[tokio::test]
async fn a_codes_request_over_a_kvt1_document_is_cured_by_a_cash_in() {
    for doc in ["SELL", "SHIFT_OPEN"] {
        let (mut lane, mut said) = a_codes_request_over_a_kvt1_document(doc).await;
        let fn_id = lane.fns()[0].clone();
        let now = describe(&lane, &fn_id).await;
        assert!(
            !now.contains("KVT1") && confirmed_under_a_newer_check(&lane).await == 1,
            "the {doc} is not confirmed under the codes request\nTRACE   {}\nTRACE   {}",
            said.join("\nTRACE   "),
            codes_story(&lane).await
        );
        let counted: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM audit_log WHERE event_type LIKE 'CONVERGE_SUPERSEDED_SHIFT%'",
        )
        .fetch_one(lane.db())
        .await
        .unwrap();
        let shift: String =
            sqlx::query_scalar("SELECT shift_state FROM node_state WHERE fiscal_number = ?")
                .bind(&fn_id)
                .fetch_one(lane.db())
                .await
                .unwrap();
        said.push(format!(
            "ticks counted towards the bound: {counted}; the shift {shift}"
        ));
        let cash = r#"{"direction":"SALE","goods":[],"payments":[],"totals":{"sale_kopecks":5000,"return_kopecks":0}}"#;
        let a = lane.pos(0, "SERVICE_IN", "cash-in", cash).await;
        lane.ticks(3).await;
        said.push(format!("a cash-in: {a:?}"));
        let after = describe(&lane, &fn_id).await;
        said.push(after.clone());
        let z = lane.pos(0, "Z_REPORT", "z-end", NO_GOODS).await;
        said.push(format!("the Z: {z:?}"));
        assert!(
            counted == 0
                && shift == "OPENED"
                && !after.contains("KVT1")
                && z.is_some_and(|z| z.done()),
            "{doc}\nTRACE   {}",
            said.join("\nTRACE   ")
        );
        clean(&lane, doc).await;
    }
}

/// The documents in `KVT1` brought to `ACK` because the tax service's latest check was built on them.
async fn confirmed_under_a_newer_check(lane: &Lane) -> i64 {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM audit_log WHERE event_type = 'KVT1_HELD_BY_NEWER_CHAIN_CHECK'",
    )
    .fetch_one(lane.db())
    .await
    .unwrap()
}

/// CODES-3, fixed (rule G9 of the one reading). The pool is short after an outage; the PC dies at
/// the question about a sale the tax service has just taken, the start brings the sale to `KVT1`,
/// and the automatic request for codes is made before the next pass that confirms documents. From
/// then on the tax service's latest check is OUR request, which has no document and no id of ours:
/// the pass read it as a foreign check, the sale rested `KVT1`, and the shift's Z waited for it
/// until another document was sold. Now the pass reads it as our request, and the Z goes through.
#[tokio::test]
async fn codes_3_a_codes_request_shuts_the_confirmation_of_a_kvt1_receipt() {
    let (mut lane, mut said) = a_codes_request_over_a_kvt1_document("SELL").await;
    let fn_id = lane.fns()[0].clone();
    let z = lane.pos(0, "Z_REPORT", "z-1", NO_GOODS).await;
    said.push(format!("the Z: {z:?}"));
    said.push(describe(&lane, &fn_id).await);
    said.push(codes_story(&lane).await);
    assert!(
        confirmed_under_a_newer_check(&lane).await == 1 && z.is_some_and(|z| z.done()),
        "\nTRACE   {}",
        said.join("\nTRACE   ")
    );
    clean(&lane, "codes 3").await;
}

/// CODES-3 twice over (2400 cases on 52300e6a, seed 6acda9cf): the receipt resting in `KVT1` is shut
/// behind a codes request the PC died at; the next sale settles that request first and is accepted
/// (until bd `PRRO_GATE-ch3j` it was held, and a person put the chain right). It would confirm the
/// receipt, but it also lifts the stop of the automatic request — the pool is still short, the next
/// request is the tax service's latest check before the pass that confirms. Since rule G9 that pass
/// confirms the receipt under the request too.
/// Gives how the receipt stands after the first sale and after the second, and the story.
async fn a_cure_sale_and_the_next_codes_request() -> (bool, bool, String) {
    let mut lane = Lane::with_pool(1, gateway::Pool::Few).await;
    let fn_id = lane.fns()[0].clone();
    open_online(&mut lane).await;
    lane.link.set(LinkState::Refused);
    sale_done(&mut lane, "outage-1").await;
    lane.link.set(LinkState::Up);
    for _ in 0..8 {
        if lane.kills > 0 {
            break;
        }
        lane.link.on_codes(link::CodesFault::Kill { took: false });
        lane.ticks(1).await;
    }
    let mut said = vec![describe(&lane, &fn_id).await];
    // The question about the dead codes request, the send, the question about the sale.
    lane.link.kill_at(3, true);
    let a = lane.pos(0, "SELL", "rests", CASH_SALE).await;
    said.push(format!(
        "a sale: {a:?} -> {}",
        describe(&lane, &fn_id).await
    ));
    // The PC dies at the next request, taken, and starts with the link down.
    let kills = lane.kills;
    lane.link.down_after_a_codes_kill(true);
    lane.link.on_codes(link::CodesFault::Kill { took: true });
    lane.ticks(1).await;
    said.push(format!(
        "kills {kills} -> {}: {}",
        lane.kills,
        describe(&lane, &fn_id).await
    ));
    lane.link.set(LinkState::Up);
    let mut rests = Vec::new();
    for idem in ["first", "second"] {
        let a = lane.pos(0, "SELL", idem, CASH_SALE).await;
        lane.ticks(10).await;
        let now = describe(&lane, &fn_id).await;
        rests.push(now.contains("SELL:KVT1"));
        said.push(format!("the {idem} sale: {a:?}, 10 rounds: {now}"));
    }
    said.push(codes_story(&lane).await);
    (rests[0], rests[1], said.join("\nTRACE   "))
}

/// While CODES-3 stood, the first sale did not cure it when a codes request followed, and the second
/// did (hence the name). Fixed (rule G9): after the first nothing rests in `KVT1`.
#[tokio::test]
async fn a_cure_sale_followed_by_a_codes_request_needs_a_second_one() {
    let (after_one, after_two, story) = a_cure_sale_and_the_next_codes_request().await;
    assert_eq!((after_one, after_two), (false, false), "\nTRACE   {story}");
    // The first sale is accepted itself, and it lifted the stop of the automatic request.
    let first = (story.lines())
        .find(|l| l.contains("the first sale"))
        .unwrap_or_default();
    assert!(
        first.matches(":KVT1").count() == 0
            && first.contains("code: \"ACK\"")
            && story.contains("AUTO_REPLENISH_RESUMED"),
        "\nTRACE   {story}"
    );
}

/// REST-1. The person says "not accepted — deliver the rest" of a receipt the tax service HOLDS.
/// The drain's look read the tax service's latest check, found it was that very receipt — what the
/// tail was signed on — and rightly sent the tail as it was; but the ledger kept the receipt
/// superseded, and its chain was broken from then on. Fixed (bd `PRRO_GATE-dv7n`): the ruling asks
/// first and is refused, the receipt is accepted and the tail delivered behind it.
#[tokio::test]
async fn rest_1_deliver_the_rest_over_a_receipt_the_tax_service_holds() {
    let mut lane = Lane::new(1).await;
    let fn_id = lane.fns()[0].clone();
    open_online(&mut lane).await;
    lane.link.set(LinkState::Refused);
    sale_done(&mut lane, "held").await;
    sale_done(&mut lane, "behind").await;
    lane.link.drop_at(4, true);
    lane.ticks(2).await;
    let reservation_id: String = sqlx::query_scalar(
        "SELECT lower(hex(active_delivery_reservation_id)) FROM node_state WHERE fiscal_number = ?",
    )
    .bind(&fn_id)
    .fetch_one(lane.db())
    .await
    .unwrap();
    let mut said = vec![describe(&lane, &fn_id).await];
    lane.link.set(LinkState::Up);
    let ruled = lane
        .press(
            prro::operator_actions::ActionRequest::ResolveOperatorPending {
                fiscal_number: fn_id.clone(),
                reservation_id,
                resolution: "not-accepted-offline-deliver-rest".into(),
                accepted_fiscal_number: None,
                mac_seed: None,
            },
        )
        .await
        .expect("no kill");
    assert_eq!(ruled.exit_code, 65, "{ruled:?}");
    let named = "NOT_ACCEPTED_BUT_TAX_SERVICE_HOLDS_IT";
    assert!(ruled.report.contains(named), "{ruled:?}");
    lane.ticks(5).await;
    said.push(describe(&lane, &fn_id).await);
    let a = lane.pos(0, "SELL", "after", CASH_SALE).await;
    said.push(format!("a sale: {a:?}"));
    lane.reboot().await;
    lane.ticks(3).await;
    said.push(format!("a restart: {}", describe(&lane, &fn_id).await));
    said.push(format!("at the server: {:?}", at_server(&lane, &fn_id)));
    let left: (String, bool, Option<String>) = sqlx::query_as(
        "SELECT state, chain_superseded_at IS NOT NULL, server_fiscal_no FROM fiscal_documents \
         WHERE fiscal_number = ? AND lnd = 3",
    )
    .bind(&fn_id)
    .fetch_one(lane.db())
    .await
    .unwrap();
    assert!(
        left.0 == "ACK" && !left.1 && left.2.is_some(),
        "the receipt (state, superseded, number): {left:?}\nTRACE   {}",
        said.join("\nTRACE   ")
    );
    let violations = scan(lane.db()).await;
    assert!(
        violations.is_empty(),
        "\nTRACE   {violations:?}\nTRACE   {}",
        said.join("\nTRACE   ")
    );
}

/// Three outages of a register with few codes, the automatic request on. In each the cashier sells
/// until refused, three receipts at most. `ruled`: the first receipt is lost on its way when the
/// link is back, and the person says so, truthfully ("not accepted": it and the receipts behind it
/// are given up). Then twenty rounds of the link up — the service asks for codes. Gives each
/// outage's receipts taken, the free codes before each outage and at the end, and the story.
async fn three_outages_of_a_small_pool(ruled: bool) -> (Vec<usize>, Vec<i64>, String) {
    use prro::operator_actions::ActionRequest;
    let mut lane = Lane::with_pool(1, gateway::Pool::Few).await;
    let fn_id = lane.fns()[0].clone();
    open_online(&mut lane).await;
    let (mut sold, mut free, mut said) = (Vec::new(), Vec::new(), Vec::new());
    for outage in 1..=3 {
        free.push(codes_of(&lane, &fn_id).await.1);
        lane.link.set(LinkState::Refused);
        let mut taken = 0;
        for i in 1..=3 {
            let idem = format!("outage-{outage}-{i}");
            let a = lane.pos(0, "SELL", &idem, CASH_SALE).await;
            if a.as_ref().is_some_and(|a| a.code == "OFFLINE_LOCAL_ACK") {
                taken += 1;
            } else {
                said.push(format!("{idem}: {a:?}"));
                break;
            }
        }
        sold.push(taken);
        if ruled && taken > 0 {
            // The status, the look before the first send, the BEGIN; the first receipt is lost.
            lane.link.drop_at(4, false);
            lane.ticks(2).await;
            lane.link.set(LinkState::Up);
            let reservation: Option<String> = sqlx::query_scalar(
                "SELECT lower(hex(active_delivery_reservation_id)) FROM node_state \
                 WHERE fiscal_number = ? AND active_delivery_reservation_id IS NOT NULL",
            )
            .bind(&fn_id)
            .fetch_optional(lane.db())
            .await
            .unwrap();
            let pressed = lane
                .press(ActionRequest::ResolveOperatorPending {
                    fiscal_number: fn_id.clone(),
                    reservation_id: reservation.unwrap_or_default(),
                    resolution: "not-accepted-offline".into(),
                    accepted_fiscal_number: None,
                    mac_seed: None,
                })
                .await;
            assert_eq!(
                pressed.as_ref().map(|p| p.exit_code),
                Some(0),
                "outage {outage}: {:?}\nTRACE   {}\nTRACE   {}",
                pressed.map(|p| p.report),
                describe(&lane, &fn_id).await,
                said.join("\nTRACE   ")
            );
        }
        lane.link.set(LinkState::Up);
        lane.ticks(20).await;
        said.push(format!(
            "outage {outage}: {taken} sold, {:?} codes (all, unused) after: {}",
            codes_of(&lane, &fn_id).await,
            describe(&lane, &fn_id).await
        ));
        clean(&lane, "the outage").await;
    }
    free.push(codes_of(&lane, &fn_id).await.1);
    said.push(codes_story(&lane).await);
    (sold, free, said.join("\nTRACE   "))
}

/// The codes of receipts the tax service took are made up for by the next request: every outage
/// sells as the first did.
#[tokio::test]
async fn the_codes_of_delivered_receipts_are_made_up_for() {
    let (sold, _, story) = three_outages_of_a_small_pool(false).await;
    assert_eq!(sold, [3, 3, 3], "\nTRACE   {story}");
}

/// CODES-6. The codes of receipts given up by a ruling "not accepted" are spent in the gateway for
/// good (`offline_codes.consumed_at` never goes back) and unused at the tax service: every request
/// returns them, inside the size asked for, and the gateway skips them as codes it has a row of.
/// Before bd `PRRO_GATE-3ckw` the pool shrank with every ruling (the three outages sold 3, 0 and 0
/// receipts, `OFFLINE_CODE_RESERVE_HELD`); now a request asks for such codes on top of the usable
/// ones wanted, and every outage sells as the first did.
///
/// The lane itself never went red on it: P4 excuses a refusal of a pool too short for the receipt
/// (`Case::the_pool_is_short`), whatever made it short.
#[tokio::test]
async fn codes_6_the_codes_of_receipts_ruled_out_shrink_the_pool_for_good() {
    let (sold, free, story) = three_outages_of_a_small_pool(true).await;
    assert_eq!(sold, [3, 3, 3], "free: {free:?}\nTRACE   {story}");
}

/// Three registers in one gateway over one database and one link: each its own server.
#[tokio::test]
async fn plumbing_three_registers_one_link_their_own_servers() {
    let mut lane = Lane::new(3).await;
    for reg in 0..3 {
        let a = lane
            .pos(reg, "SHIFT_OPEN", &format!("open-{reg}"), NO_GOODS)
            .await
            .expect("no kill");
        assert!(a.done(), "{a:?}");
        let a = lane
            .pos(reg, "SELL", &format!("sale-{reg}"), CASH_SALE)
            .await
            .expect("no kill");
        assert!(a.done(), "{a:?}");
    }
    for fn_id in lane.fns() {
        assert_eq!(at_server(&lane, &fn_id).len(), 2, "{fn_id}");
        server_is_the_ledgers_chain(&lane, &fn_id, "three registers").await;
    }
    clean(&lane, "three registers").await;
}
