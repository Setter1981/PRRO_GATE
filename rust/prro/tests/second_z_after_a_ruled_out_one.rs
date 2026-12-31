//! A shift closed offline by its SECOND Z, after its first one was ruled "not accepted", with the
//! next shift opened in the same outage. When the link is back everything is delivered, the second
//! Z and the session's END included, and the drain's last step closes the first shift, the session,
//! and puts the register `ONLINE`. It used to count the ruled-out Z among that shift's closing
//! documents: refused on every tick, the register `GOING_ONLINE` for good, with nothing but a line in
//! the log. Found by `harness_link_multi_fn` (`cc 5f203092…`).
//!
//! The gateway runs as the link lane runs it: requests through the ingress, the supervisor's real
//! loops, the simulated tax server.

#[allow(dead_code)]
mod admin_ui_common;
#[allow(dead_code)]
mod common;
#[allow(dead_code)]
mod drain_stop_common;

#[allow(dead_code)]
#[path = "invariant_fuzzer/cash_line.rs"]
mod cash_line;
#[allow(dead_code)]
#[path = "invariant_fuzzer/rounded_request.rs"]
mod rounded_request;

#[allow(dead_code)]
#[path = "invariant_fuzzer_link/gateway.rs"]
mod gateway;
#[allow(dead_code)]
#[path = "invariant_fuzzer_link/lane.rs"]
mod lane;
#[allow(dead_code)]
#[path = "invariant_fuzzer_link/link.rs"]
mod link;
#[allow(dead_code)]
#[path = "invariant_fuzzer_link/read_fault.rs"]
mod read_fault;
#[allow(dead_code)]
#[path = "invariant_fuzzer_link/reads.rs"]
mod reads;

use gateway::{ledger, node_mode, scan, Lane, CASH_SALE, NO_GOODS};
use link::LinkState;
use sqlx::SqlitePool;

const REFUSED: &str = "OFFLINE_DRAIN_FINALIZE_REFUSED";

/// The shift's Z sent online over a link that breaks (it never reached the tax service), the
/// truthful "not accepted"; then an outage: a sale and the shift's next Z, issued offline.
fn a_second_z_offline_after_the_first_was_ruled_out() -> Vec<lane::Op> {
    use lane::Op;
    vec![
        Op::DropAt { n: 1, took: false },
        Op::ZReport { reg: 0 },
        Op::LinkUp,
        Op::Person {
            reg: 0,
            press: lane::person::Press::Rule { truthful: true },
        },
        Op::LinkDown(lane::Down::Refused),
        Op::Doc {
            reg: 0,
            kind: lane::Kind::Sale,
        },
        Op::ZReport { reg: 0 },
    ]
}

/// The next shift is opened in the same outage.
#[test]
fn a_shift_closed_offline_by_its_second_z_is_closed_beside_the_next_shift() {
    let mut ops = a_second_z_offline_after_the_first_was_ruled_out();
    ops.push(lane::Op::ShiftOpen { reg: 0 });
    let (working, trace) = lane::person::after_every_remedy(&ops);
    assert_eq!(working, Ok(()), "\nTRACE   {trace}");
}

/// The same with no next shift: the register came back before the fix too.
#[test]
fn a_shift_closed_offline_by_its_second_z_is_closed() {
    let ops = a_second_z_offline_after_the_first_was_ruled_out();
    let (working, trace) = lane::person::after_every_remedy(&ops);
    assert_eq!(working, Ok(()), "\nTRACE   {trace}");
}

/// Every request of the outage answered, the link still down: the first shift closed offline by its
/// second Z, the next one opened beside it with a sale in it.
async fn both_shifts_issued_offline() -> (Lane, String) {
    let mut lane = Lane::new(1).await;
    let fn_id = lane.fns()[0].clone();
    for (command, idem, payload) in [
        ("SHIFT_OPEN", "open-1", NO_GOODS),
        ("SELL", "sale-1", CASH_SALE),
    ] {
        let a = lane.pos(0, command, idem, payload).await.expect("no kill");
        assert!(a.done(), "{idem}: {a:?}");
    }
    lane.link.drop_at(1, false);
    let lost = lane.pos(0, "Z_REPORT", "z-1", NO_GOODS).await;
    assert!(!lost.as_ref().is_some_and(|a| a.done()), "{lost:?}");
    lane.link.set(LinkState::Up);
    let reservation_id: String = sqlx::query_scalar(
        "SELECT lower(hex(active_delivery_reservation_id)) FROM node_state WHERE fiscal_number = ?",
    )
    .bind(&fn_id)
    .fetch_one(lane.db())
    .await
    .unwrap();
    let ruled = lane
        .press(
            prro::operator_actions::ActionRequest::ResolveOperatorPending {
                fiscal_number: fn_id.clone(),
                reservation_id,
                resolution: "not-accepted".into(),
                accepted_fiscal_number: None,
                mac_seed: None,
            },
        )
        .await
        .expect("no kill");
    assert_eq!(ruled.exit_code, 0, "{ruled:?}");
    lane.link.set(LinkState::Refused);
    for (command, idem, payload) in [
        ("SELL", "sale-2", CASH_SALE),
        ("Z_REPORT", "z-2", NO_GOODS),
        ("SHIFT_OPEN", "open-2", NO_GOODS),
        ("SELL", "sale-3", CASH_SALE),
    ] {
        let a = lane.pos(0, command, idem, payload).await.expect("no kill");
        assert_eq!(a.code, "OFFLINE_LOCAL_ACK", "{idem}: {a:?}");
    }
    assert_eq!(
        shifts(lane.db(), &fn_id).await,
        ["CLOSING_LOCAL_PENDING_DRAIN", "OPENED_LOCAL_PENDING_DRAIN"]
    );
    (lane, fn_id)
}

/// The states of the register's shifts, oldest first.
async fn shifts(pool: &SqlitePool, fn_id: &str) -> Vec<String> {
    states(
        pool,
        "SELECT state FROM shifts WHERE fiscal_number = ? ORDER BY rowid",
        fn_id,
    )
    .await
}

/// The states of the register's offline sessions, oldest first.
async fn sessions(pool: &SqlitePool, fn_id: &str) -> Vec<String> {
    states(
        pool,
        "SELECT state FROM offline_sessions WHERE fiscal_number = ? ORDER BY rowid",
        fn_id,
    )
    .await
}

async fn states(pool: &SqlitePool, sql: &str, fn_id: &str) -> Vec<String> {
    sqlx::query_scalar(sql)
        .bind(fn_id)
        .fetch_all(pool)
        .await
        .unwrap()
}

/// The register's rows of `event`: `(severity, payload)`, oldest first.
async fn rows(pool: &SqlitePool, fn_id: &str, event: &str) -> Vec<(String, serde_json::Value)> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT severity, event_payload_json FROM audit_log \
         WHERE entity_type = 'node_state' AND entity_id = ? AND event_type = ? ORDER BY audit_id",
    )
    .bind(fn_id)
    .bind(event)
    .fetch_all(pool)
    .await
    .unwrap();
    rows.into_iter()
        .map(|(severity, payload)| (severity, serde_json::from_str(&payload).unwrap()))
        .collect()
}

/// The register works again: both shifts where they belong, the session closed, nothing of the
/// ledger out of order, and the next sale goes to the tax service.
async fn is_back(lane: &mut Lane, fn_id: &str) {
    let docs = ledger(lane.db(), fn_id).await;
    assert_eq!(node_mode(lane.db(), fn_id).await, "ONLINE", "{docs:#?}");
    assert_eq!(shifts(lane.db(), fn_id).await, ["CLOSED", "OPENED"]);
    assert_eq!(sessions(lane.db(), fn_id).await, ["CLOSED"]);
    let zs: Vec<(&str, bool)> = docs
        .iter()
        .filter(|d| d.doc_type == "Z_REPORT")
        .map(|d| (d.state.as_str(), d.superseded))
        .collect();
    assert_eq!(
        zs,
        [("REQUIRES_MANUAL_RECONCILIATION", true), ("ACK", false)]
    );
    let sale = lane
        .pos(0, "SELL", "sale-4", CASH_SALE)
        .await
        .expect("no kill");
    assert_eq!(sale.code, "ACK", "{sale:?}");
    let violations = scan(lane.db()).await;
    assert!(violations.is_empty(), "the ledger oracle: {violations:#?}");
}

/// The ledger after the link is back: the drain closes the first shift with its second Z.
#[tokio::test]
async fn the_drain_closes_the_shift_over_its_second_z() {
    let (mut lane, fn_id) = both_shifts_issued_offline().await;
    lane.link.set(LinkState::Up);
    lane.ticks(5).await;
    is_back(&mut lane, &fn_id).await;
    assert!(rows(lane.db(), &fn_id, REFUSED).await.is_empty());
}

/// A finalize that is refused is on record, once, however many ticks meet it. Driven through the
/// supervisor's loops with the one such state a real ledger can hold: the first Z ruled "not
/// accepted" by a version that did not mark an online document (before 2026-12-24) — the mark is
/// taken off it here. It is undecided, so the shift has two live closing documents. With the mark
/// back the next tick finishes the drain.
#[tokio::test]
async fn a_finalize_refused_on_every_tick_is_recorded_once() {
    let (mut lane, fn_id) = both_shifts_issued_offline().await;
    let (mark, number): (String, Option<i64>) = sqlx::query_as(
        "SELECT chain_superseded_at, z_report_number FROM fiscal_documents \
         WHERE fiscal_number = ? AND chain_superseded_at IS NOT NULL",
    )
    .bind(&fn_id)
    .fetch_one(lane.db())
    .await
    .unwrap();
    set_the_mark(lane.db(), &fn_id, None, None).await;
    lane.link.set(LinkState::Up);
    lane.ticks(5).await;
    let first = rows(lane.db(), &fn_id, REFUSED).await;
    lane.ticks(10).await;
    let after = rows(lane.db(), &fn_id, REFUSED).await;
    assert_eq!(after.len(), 1, "{after:#?}");
    assert_eq!(first, after);
    let (severity, row) = &after[0];
    assert_eq!(severity, "ERROR");
    assert_eq!(
        row["closing_documents"],
        serde_json::json!(["REQUIRES_MANUAL_RECONCILIATION", "ACK"]),
        "{row}"
    );
    assert_eq!(node_mode(lane.db(), &fn_id).await, "GOING_ONLINE");
    assert_eq!(sessions(lane.db(), &fn_id).await, ["DRAINING"]);

    set_the_mark(lane.db(), &fn_id, Some(&mark), number).await;
    lane.ticks(2).await;
    is_back(&mut lane, &fn_id).await;
    assert_eq!(rows(lane.db(), &fn_id, REFUSED).await.len(), 1);
}

/// The first Z's mark, and its number with it: the second Z carries the same one, and only a dead Z
/// may share it (`ux_fd_fn_zrn`, migration 057).
async fn set_the_mark(pool: &SqlitePool, fn_id: &str, mark: Option<&str>, number: Option<i64>) {
    let changed = sqlx::query(
        "UPDATE fiscal_documents SET chain_superseded_at = ?, z_report_number = ? \
         WHERE fiscal_number = ? AND doc_type = 'Z_REPORT' \
           AND state = 'REQUIRES_MANUAL_RECONCILIATION'",
    )
    .bind(mark)
    .bind(number)
    .bind(fn_id)
    .execute(pool)
    .await
    .unwrap()
    .rows_affected();
    assert_eq!(changed, 1);
}
