//! "Not accepted — deliver the rest" over an offline document while a shift closed offline stands
//! beside the next one (bd `PRRO_GATE-dary`): a receipt the tax service definitely refuses is given
//! up, everything behind it — the shift's Z as printed, the next shift's opening, its receipts — is
//! re-chained and delivered, and both shifts end as after any outage. "Cancel the rest" stays
//! refused there, and so does giving up the Z of the shift that stands closed.
//!
//! The cash: in CARRY the next shift opened with the drawer of the first, the refused receipt's cash
//! in it. That opening is never rewritten; the ruling names the Z that counted the receipt, and the
//! ledger oracle accepts exactly the named receipt's cash.
//!
//! Real doors only: the ingress and the write path, the supervisor's loops, the action runner, the
//! boot, the admin page, a stub tax service that checks the `<MAC>` chain. The oracle is asked after
//! every step. Made-up names.

mod admin_ui_common;
mod common;
mod drain_stop_common;
mod operator_actions_common;

use std::time::Duration;

use drain_stop_common::*;
use prro::db::invariant_scan::{assert_clean, scan, Violation};
use prro::db::models::ids::ShiftId;
use prro::db::repositories::cash_carry_settings::CashCarryMode;
use prro::operator_actions::{self, ActionReport, ActionRequest, Entry};
use prro::runtime::supervisor::{
    convergence_tick_for_testing, drain_tick_for_testing, probe_tick_for_testing,
    HeldProbeLoopForTesting,
};
use prro::services::cash_ledger::reconcile_opening_anchor;
use serde_json::{json, Value};
use sqlx::SqlitePool;

const OPEN: &str = "SHIFT_OPEN";
const SELL: &str = "SELL";
const Z: &str = "Z_REPORT";
const DELIVER_REST: &str = "not-accepted-offline-deliver-rest";
const CANCEL_REST: &str = "not-accepted-offline";
const RECHAINED: &str = "OFFLINE_TAIL_RECHAINED";
const COMPLETION: &str = "OPERATOR_COMPLETION";
/// The cash of one [`CASH_SALE`].
const KOP: i64 = 1500;
const MODES: [CashCarryMode; 2] = [CashCarryMode::Carry, CashCarryMode::Reset];

const RETURN: &str = r#"{"direction":"RETURN","goods":[{"name":"Item","quantity_milli":1000,"price_kopecks":1500,"tax_group_1":1,"tax_group_2":0,"article_code":1}],"payments":[{"type":"CASH","amount_kopecks":1500}],"totals":{"sale_kopecks":0,"return_kopecks":1500}}"#;
const SERVICE_IN: &str = r#"{"direction":"SALE","goods":[],"payments":[],"totals":{"sale_kopecks":90000,"return_kopecks":0}}"#;
const SERVICE_OUT: &str = r#"{"direction":"SALE","goods":[],"payments":[],"totals":{"sale_kopecks":0,"return_kopecks":100}}"#;
const ADVANCE: &str = r#"{"direction":"SALE","goods":[],"payments":[{"type":"CASHLESS_1","amount_kopecks":1000,"acquirer_slip":{"payment_form_index":2,"merchant_id":"M-1","terminal_id":"T-1","operation_type":"PURCHASE","pan":"**** 4242","approval_code":"APPR1","payment_system":"Visa","transaction_code":"RRN-1","fee_kopecks":0,"cashier_signature_placeholder":false,"cardholder_signature_placeholder":false}}],"totals":{"sale_kopecks":0,"return_kopecks":0}}"#;

/// The document the tax service refuses: its command, its body, what it does to the drawer.
type Held = (&'static str, &'static str, i64);
const SALE: Held = (SELL, CASH_SALE, KOP);
const EVERY_KIND: [Held; 5] = [
    SALE,
    ("RETURN", RETURN, -KOP),
    ("SERVICE_IN", SERVICE_IN, 90_000),
    ("SERVICE_OUT", SERVICE_OUT, -100),
    ("CASH_ADVANCE_EPZ", ADVANCE, -1000),
];

/// The key of the document the tax service refuses.
const HELD: &str = "held";

// ─── the backlog ─────────────────────────────────────────────────────────────

/// One shift of the backlog: its cashier and, after its first cash sale, what it issued.
#[derive(Clone, Copy)]
struct Day {
    cashier: &'static str,
    /// The document the tax service will refuse is among this shift's receipts.
    held: Option<Held>,
    /// The command the shift was closed by offline; `None` — it is the one open now.
    closed_by: Option<&'static str>,
}

fn day(cashier: &'static str, held: Option<Held>) -> Day {
    let closed_by = Some(Z);
    Day {
        cashier,
        held,
        closed_by,
    }
}

fn open(day: Day) -> Day {
    Day {
        closed_by: None,
        ..day
    }
}

/// The register after a long outage: the first shift opened online, everything else offline, `days`
/// one after another, the last one open or closed; the link back, nothing sent yet. Returns the
/// shifts, oldest first.
async fn outage(mode: CashCarryMode, days: &[Day]) -> (Gateway, Vec<ShiftId>) {
    let g = gateway(Seam::Open).await;
    let pool = g.app.db();
    g.tax.check_the_chain();
    prro::admin_w4_z0::set_cash_carry_by(pool, FN, mode, None)
        .await
        .expect("the cash mode");
    let mut shifts = Vec::new();
    for (n, day) in days.iter().enumerate() {
        let n = n + 1;
        if n == 1 {
            issue_online(&g, day.cashier, OPEN, "open-1", NO_GOODS).await;
            go_offline(&g, 30).await;
        } else {
            issue(&g, day.cashier, OPEN, &format!("open-{n}"), NO_GOODS).await;
        }
        shifts.push(current(pool).await);
        issue(&g, day.cashier, SELL, &format!("sale-{n}"), CASH_SALE).await;
        if let Some((command, payload, _)) = day.held {
            issue(&g, day.cashier, command, HELD, payload).await;
            issue(&g, day.cashier, SELL, &format!("late-{n}"), CASH_SALE).await;
        }
        if let Some(command) = day.closed_by {
            issue(&g, day.cashier, command, &format!("z-{n}"), NO_GOODS).await;
        }
        assert_clean(pool).await;
    }
    link_back(&g).await;
    (g, shifts)
}

/// The drain delivers the backlog up to the document of request `idem`, which is refused: the
/// register stopped, every shift that is not closed in manual reconciliation.
async fn refused_at(g: &Gateway, idem: &str) {
    let pool = g.app.db();
    let ahead: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM fiscal_documents WHERE fiscal_number = ?1 \
           AND state = 'OFFLINE_LOCAL_ACK' \
           AND lnd < (SELECT d.lnd FROM fiscal_documents d \
                      JOIN ingress_inbox i ON i.request_id = d.request_id \
                      WHERE i.idempotency_key = ?2 AND d.fiscal_number = ?1)",
    )
    .bind(FN)
    .bind(idem)
    .fetch_one(pool)
    .await
    .unwrap();
    g.tax.reject_send_in(usize::try_from(ahead).unwrap());
    stop(g).await;
    assert_eq!(doc_state(pool, idem).await, "SENDING", "fixture");
    assert_clean(pool).await;
    let_the_window_pass(pool).await;
}

// ─── the steps ───────────────────────────────────────────────────────────────

async fn act(g: &Gateway, request: ActionRequest) -> ActionReport {
    let command = request.command();
    let result = runner(g)
        .run_in_service(request.parse().unwrap(), Entry::AdminPage)
        .await;
    let report = operator_actions::report(command, &result);
    eprintln!("TRACE {command}: {report:?}");
    report
}

async fn rule(g: &Gateway, resolution: &str) -> ActionReport {
    let reservation_id = pending_reservation_hex(g.app.db()).await;
    act(
        g,
        ActionRequest::ResolveOperatorPending {
            fiscal_number: FN.into(),
            reservation_id,
            resolution: resolution.into(),
            accepted_fiscal_number: None,
            mac_seed: None,
        },
    )
    .await
}

/// «Передати ще раз».
async fn retry(g: &Gateway) -> ActionReport {
    let fiscal_number = FN.into();
    act(g, ActionRequest::RetryDelivery { fiscal_number }).await
}

/// The ruling is refused with `named` in its answer, exit 65, and changed nothing.
async fn refused_by_name(g: &Gateway, resolution: &str, named: &str) {
    let pool = g.app.db();
    let before = ledger(pool).await;
    let report = rule(g, resolution).await;
    assert_eq!(report.exit_code, 65, "{resolution}: {report:?}");
    let said = report.stderr.join("\n");
    assert!(said.contains(named), "{resolution}: {said}");
    assert_eq!(ledger(pool).await, before, "{resolution}: nothing changed");
    assert!(audit_rows(pool, COMPLETION).await.is_empty());
    assert_clean(pool).await;
}

/// "Deliver the rest": the held document alone goes to a person, and the shifts are back where the
/// stop met them, in the same call — `states`, oldest first.
async fn ruled(g: &Gateway, states: &[&str]) {
    let report = rule(g, DELIVER_REST).await;
    assert_eq!(report.exit_code, 0, "{report:?}");
    assert_after_the_ruling(g, states).await;
}

async fn assert_after_the_ruling(g: &Gateway, states: &[&str]) {
    let pool = g.app.db();
    assert_eq!(node_mode(pool).await, "GOING_ONLINE");
    assert_eq!(shift_states(pool).await, states, "back from the stop");
    assert_eq!(projection(pool).await.0, *states.last().unwrap());
    assert_clean(pool).await;
}

/// One round of the supervisor's loops, a drain that is due among them.
async fn round(g: &Gateway) {
    let fns = [FN.to_string()];
    let due = Duration::from_secs(3600);
    let_the_window_pass(g.app.db()).await;
    let mut held = HeldProbeLoopForTesting::default();
    held.tick(&g.app, &g.registry, &fns).await;
    g.app.advance_drain_backoff_for_testing(FN, due).await;
    probe_tick_for_testing(&g.app, &g.registry, &fns).await;
    g.app.advance_drain_backoff_for_testing(FN, due).await;
    drain_tick_for_testing(&g.app, &g.registry, &fns).await;
    convergence_tick_for_testing(&g.app, &g.registry, &fns).await;
    assert_clean(g.app.db()).await;
}

/// The register comes through by itself: every document but the one given up taken, once and in
/// order; the session closed, the register online, the shifts `states`, oldest first.
async fn comes_through(g: &Gateway, states: &[&str]) {
    let pool = g.app.db();
    for _ in 0..3 {
        round(g).await;
    }
    assert_eq!(node_mode(pool).await, "ONLINE");
    assert_eq!(session_states(pool).await, ["CLOSED"]);
    assert_eq!(shift_states(pool).await, states);
    assert_eq!(projection(pool).await.0, *states.last().unwrap());
    let rows: Vec<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT doc_type, state, server_fiscal_no FROM fiscal_documents \
         WHERE fiscal_number = ? AND chain_superseded_at IS NULL ORDER BY lnd",
    )
    .bind(FN)
    .fetch_all(pool)
    .await
    .unwrap();
    for (doc_type, state, _) in &rows {
        assert_eq!(state, "ACK", "{doc_type}: {rows:?}");
    }
    let numbers: Vec<String> = rows.into_iter().map(|r| r.2.unwrap()).collect();
    assert_eq!(numbers, g.tax.accepted(), "each once, in order");
    g.tax.assert_nothing_registered_twice();
}

/// The current shift sells online and closes; every Z that stands carries the next number.
async fn sells_and_closes(g: &Gateway, cashier: &str, z_numbers: &[i64]) {
    let pool = g.app.db();
    issue_online(g, cashier, SELL, "after", CASH_SALE).await;
    assert_eq!(doc_state(pool, "after").await, "ACK");
    issue_online(g, cashier, Z, "z-after", NO_GOODS).await;
    assert_eq!(shift_states(pool).await.last().unwrap(), "CLOSED");
    let stand: Vec<i64> = sqlx::query_scalar(
        "SELECT z_report_number FROM fiscal_documents WHERE fiscal_number = ? \
           AND doc_type IN ('Z_REPORT', 'SHIFT_CLOSE') AND chain_superseded_at IS NULL \
         ORDER BY lnd",
    )
    .bind(FN)
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(stand, z_numbers, "no gap");
    assert_clean(pool).await;
}

// ─── probes ──────────────────────────────────────────────────────────────────

async fn shift_states(pool: &SqlitePool) -> Vec<String> {
    shift_rows(pool).await.into_iter().map(|r| r.1).collect()
}

/// `cash_balance_kop`: the opening of a shift until it is closed.
async fn cash(pool: &SqlitePool, id: ShiftId) -> i64 {
    sqlx::query_scalar("SELECT cash_balance_kop FROM shifts WHERE shift_id = ?")
        .bind(id.as_bytes().to_vec())
        .fetch_one(pool)
        .await
        .unwrap()
}

/// The document of request `idem`, hex.
async fn document(pool: &SqlitePool, idem: &str) -> String {
    sqlx::query_scalar(
        "SELECT lower(hex(fd.document_id)) FROM fiscal_documents fd \
         JOIN ingress_inbox i ON i.request_id = fd.request_id WHERE i.idempotency_key = ?",
    )
    .bind(idem)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// `(document, number)` of every Z the one ruling says still counts the held document.
async fn named_zs(pool: &SqlitePool) -> Vec<(String, i64)> {
    let mut rows = audit_rows(pool, COMPLETION).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    let held = document(pool, HELD).await;
    let named = rows.remove(0).1["z_carries_ruled_out"].take();
    (named.as_array().unwrap().iter())
        .map(|z| {
            assert_eq!(z["ruled_out_document_id"], held.as_str(), "{named}");
            (
                z["z_document_id"].as_str().unwrap().to_string(),
                z["z_report_number"].as_i64().unwrap(),
            )
        })
        .collect()
}

/// The requests of the documents the one ruling kept, in order.
async fn kept(pool: &SqlitePool) -> Vec<String> {
    let mut rows = audit_rows(pool, COMPLETION).await;
    let kept = rows.remove(0).1["kept_tail"].take();
    let mut out = Vec::new();
    for doc in kept.as_array().unwrap() {
        out.push(
            sqlx::query_scalar(
                "SELECT i.idempotency_key FROM ingress_inbox i JOIN fiscal_documents d \
                 ON d.request_id = i.request_id WHERE lower(hex(d.document_id)) = ?",
            )
            .bind(doc["doc"].as_str().unwrap())
            .fetch_one(pool)
            .await
            .unwrap(),
        );
    }
    out
}

/// The maintenance page, its HTML.
async fn page(g: &Gateway) -> String {
    use admin_ui_common::{get, send};
    let router = admin_router(g, runner(g));
    let (cookie, _csrf) = operator_actions_common::sign_in(&router).await;
    let request = get(&format!("/kasa/{FN}/obsluhovuvannia"), Some(&cookie));
    let r = send(&router, request).await;
    assert_eq!(r.status.as_u16(), 200);
    r.body
}

const PAGE_DELIVER: &str = "Не прийнято ДПС — решту передати…";
const PAGE_CANCEL: &str = "Не прийнято ДПС — решту скасувати…";
const PAGE_PLAIN: &str = "Не прийнято ДПС…";
const PAGE_WHY_NOT_CANCEL: &str = "Скасувати решту не можна: на касі є зміна, закрита офлайн";

// ─── the refused receipt given up ────────────────────────────────────────────

/// The receipt is of the shift closed offline — a sale, a return, service cash, a cash advance, in
/// each cash mode. The shift's Z goes as printed and the ruling names it; the next shift's opening
/// keeps the drawer it was given; both shifts come through.
#[tokio::test]
async fn a_receipt_of_the_closed_shift_is_given_up_and_the_rest_delivered() {
    for mode in MODES {
        for held in EVERY_KIND {
            eprintln!("TRACE {mode:?} {}", held.0);
            let days = [day(CASHIER_A, Some(held)), open(day(CASHIER_B, None))];
            let (g, shifts) = outage(mode, &days).await;
            let pool = g.app.db();
            let opened_with = match mode {
                CashCarryMode::Carry => 2 * KOP + held.2,
                CashCarryMode::Reset => 0,
            };
            assert_eq!(cash(pool, shifts[1]).await, opened_with, "fixture");
            refused_at(&g, HELD).await;
            assert_eq!(shift_states(pool).await, [RMR, RMR], "the stop");

            ruled(&g, &[CLPD, OLPD]).await;
            assert_eq!(doc_state(pool, HELD).await, RMR);
            assert_eq!(kept(pool).await, ["late-1", "z-1", "open-2", "sale-2"]);
            let z = (document(pool, "z-1").await, 1);
            assert_eq!(named_zs(pool).await, [z], "the closed shift's Z");
            assert_eq!(audit_rows(pool, RESUMED).await.len(), 1);

            comes_through(&g, &["CLOSED", "OPENED"]).await;
            let rechained = audit_rows(pool, RECHAINED).await;
            assert_eq!(rechained.len(), 1, "{rechained:?}");
            assert_eq!(rechained[0].1["cause"], "ruling_not_accepted");
            assert_eq!(cash(pool, shifts[1]).await, opened_with, "never rewritten");
            assert_eq!(
                cash(pool, shifts[0]).await,
                2 * KOP,
                "the drawer it closed with"
            );
            sells_and_closes(&g, CASHIER_B, &[1, 2]).await;
        }
    }
}

/// The receipt is of the shift that is open now: the closed one is delivered already, no Z counts the
/// receipt.
#[tokio::test]
async fn a_receipt_of_the_open_shift_is_given_up_and_the_rest_delivered() {
    for mode in MODES {
        for held in EVERY_KIND {
            eprintln!("TRACE {mode:?} {}", held.0);
            let days = [day(CASHIER_A, None), open(day(CASHIER_B, Some(held)))];
            let (g, _) = outage(mode, &days).await;
            let pool = g.app.db();
            refused_at(&g, HELD).await;
            ruled(&g, &[CLPD, OLPD]).await;
            assert_eq!(kept(pool).await, ["late-2"]);
            assert_eq!(named_zs(pool).await, []);
            comes_through(&g, &["CLOSED", "OPENED"]).await;
            sells_and_closes(&g, CASHIER_B, &[1, 2]).await;
        }
    }
}

/// Two shifts stand closed beside the open one; the receipt is of either, or of the open one. In
/// CARRY its cash has gone through two drawers.
#[tokio::test]
async fn with_two_shifts_standing_closed_it_is_the_same() {
    for mode in MODES {
        for held in [EVERY_KIND[0], EVERY_KIND[1]] {
            for of in 0..3 {
                eprintln!("TRACE {mode:?} {} of shift {}", held.0, of + 1);
                let mut days = [
                    day(CASHIER_A, None),
                    day(CASHIER_B, None),
                    open(day(CASHIER_A, None)),
                ];
                days[of].held = Some(held);
                let (g, shifts) = outage(mode, &days).await;
                let pool = g.app.db();
                let opened_with = cash(pool, shifts[2]).await;
                refused_at(&g, HELD).await;
                ruled(&g, &[CLPD, CLPD, OLPD]).await;
                let zs = match of {
                    2 => vec![],
                    of => {
                        let n = of + 1;
                        let z = document(pool, &format!("z-{n}")).await;
                        vec![(z, i64::try_from(n).unwrap())]
                    }
                };
                assert_eq!(named_zs(pool).await, zs);
                comes_through(&g, &["CLOSED", "CLOSED", "OPENED"]).await;
                assert_eq!(cash(pool, shifts[2]).await, opened_with, "never rewritten");
                sells_and_closes(&g, CASHIER_A, &[1, 2, 3]).await;
            }
        }
    }
}

/// Both shifts closed offline when the drain meets the refusal: the second is the register's
/// current one and closes with the first.
#[tokio::test]
async fn both_shifts_closed_offline_are_closed_by_the_delivery() {
    for mode in MODES {
        for of in 0..2 {
            let mut days = [day(CASHIER_A, None), day(CASHIER_B, None)];
            days[of].held = Some(SALE);
            let (g, _) = outage(mode, &days).await;
            refused_at(&g, HELD).await;
            ruled(&g, &[CLPD, CLPD]).await;
            assert_eq!(named_zs(g.app.db()).await.len(), 1);
            comes_through(&g, &["CLOSED", "CLOSED"]).await;
            issue_online(&g, CASHIER_A, OPEN, "open-after", NO_GOODS).await;
            sells_and_closes(&g, CASHIER_A, &[1, 2, 3]).await;
        }
    }
}

/// The first shift closed by a `SHIFT_CLOSE`, which is signed as a Z and counted the receipt: named
/// as one.
#[tokio::test]
async fn a_shift_close_that_counted_the_receipt_is_named_too() {
    for mode in MODES {
        let mut first = day(CASHIER_A, Some(SALE));
        first.closed_by = Some("SHIFT_CLOSE");
        let (g, _) = outage(mode, &[first, open(day(CASHIER_B, None))]).await;
        let pool = g.app.db();
        refused_at(&g, HELD).await;
        ruled(&g, &[CLPD, OLPD]).await;
        let rows = audit_rows(pool, COMPLETION).await;
        let named = &rows[0].1["z_carries_ruled_out"];
        let close = document(pool, "z-1").await;
        assert_eq!(named[0]["z_document_id"], close.as_str(), "{named}");
        comes_through(&g, &["CLOSED", "OPENED"]).await;
        issue_online(&g, CASHIER_B, SELL, "after", CASH_SALE).await;
        assert_clean(pool).await;
    }
}

// ─── the ruling and what may come between ─────────────────────────────────────

/// The ruling's own transaction and no post-step after it: the process died between the two.
async fn rule_and_die(g: Gateway) -> Gateway {
    use prro::db::repositories::delivery_reservation::OperatorResolution;
    use prro::services::reconciliation::operator_completion::complete_operator_resolution;
    let reservation: Vec<u8> = sqlx::query_scalar(
        "SELECT reservation_id FROM delivery_reservation WHERE apply_state = 'PENDING_APPLY'",
    )
    .fetch_one(g.app.db())
    .await
    .unwrap();
    let reservation = <[u8; 16]>::try_from(reservation).unwrap();
    prro::db::tx::with_immediate(g.app.db(), move |tx| {
        Box::pin(async move {
            let ruling = OperatorResolution::NotAcceptedOfflineDeliverRest;
            complete_operator_resolution(tx, reservation, ruling)
                .await
                .map_err(anyhow::Error::from)
        })
    })
    .await
    .unwrap();
    g.restart().await
}

/// A restart between the ruling and the drain — after the whole ruling, or in the middle of it (the
/// shifts not returned yet): the drain takes it from there.
#[tokio::test]
async fn a_restart_between_the_ruling_and_the_drain_changes_nothing() {
    for mode in MODES {
        for of in 0..2 {
            for whole_ruling in [true, false] {
                let mut days = [day(CASHIER_A, None), open(day(CASHIER_B, None))];
                days[of].held = Some(SALE);
                let (g, _) = outage(mode, &days).await;
                refused_at(&g, HELD).await;
                let g = if whole_ruling {
                    ruled(&g, &[CLPD, OLPD]).await;
                    g.restart().await
                } else {
                    let g = rule_and_die(g).await;
                    let stopped = shift_states(g.app.db()).await;
                    assert_eq!(stopped, [RMR, RMR], "fixture: not returned");
                    g
                };
                comes_through(&g, &["CLOSED", "OPENED"]).await;
                sells_and_closes(&g, CASHIER_B, &[1, 2]).await;
            }
        }
    }
}

/// The delivery interrupted over the receipt of the first shift (its answer lost, the link gone):
/// the register sells offline over it, the first shift is closed and the next one opened, and a
/// person rules before the link is back. The Z names the receipt twice over — it went over an
/// unconfirmed document, and the ruling names it — and its cash is still one receipt's.
#[tokio::test]
async fn a_ruling_while_the_delivery_is_interrupted_is_the_same() {
    for mode in MODES {
        let g = gateway(Seam::Open).await;
        let pool = g.app.db();
        g.tax.check_the_chain();
        prro::admin_w4_z0::set_cash_carry_by(pool, FN, mode, None)
            .await
            .unwrap();
        issue_online(&g, CASHIER_A, OPEN, "open-1", NO_GOODS).await;
        go_offline(&g, 30).await;
        for idem in ["sale-1", HELD, "late-1"] {
            issue(&g, CASHIER_A, SELL, idem, CASH_SALE).await;
        }
        link_back(&g).await;
        g.tax.drop_send_in(2); // the BEGIN, the first sale, the held one
        stop(&g).await;
        g.tax.last_chk_down(true);
        let mut held_loop = HeldProbeLoopForTesting::default();
        held_loop.tick(&g.app, &g.registry, &[FN.to_string()]).await;
        assert_eq!(node_mode(pool).await, "OFFLINE", "fixture");
        assert_eq!(session_states(pool).await, ["OPEN"], "fixture");
        issue(&g, CASHIER_A, Z, "z-1", NO_GOODS).await;
        issue(&g, CASHIER_B, OPEN, "open-2", NO_GOODS).await;
        issue(&g, CASHIER_B, SELL, "sale-2", CASH_SALE).await;
        let_the_window_pass(pool).await;
        assert_clean(pool).await;

        // The tax service cannot be asked: the ruling waits. It can: the ruling stands.
        assert_eq!(rule(&g, DELIVER_REST).await.exit_code, 75);
        g.tax.last_chk_down(false);
        let report = rule(&g, DELIVER_REST).await;
        assert_eq!(report.exit_code, 0, "{report:?}");
        assert_eq!(shift_states(pool).await, [CLPD, OLPD]);
        assert_clean(pool).await;
        let z = (document(pool, "z-1").await, 1);
        assert_eq!(named_zs(pool).await, [z]);
        comes_through(&g, &["CLOSED", "OPENED"]).await;
        sells_and_closes(&g, CASHIER_B, &[1, 2]).await;
    }
}

// ─── what is still refused ───────────────────────────────────────────────────

/// "Cancel the rest" would cancel the next shift's opening: refused as it was, whichever shift the
/// receipt is of. The page offers only the ruling that is possible, and says why.
#[tokio::test]
async fn cancel_the_rest_is_still_refused_and_not_offered() {
    for of in 0..2 {
        let mut days = [day(CASHIER_A, None), open(day(CASHIER_B, None))];
        days[of].held = Some(SALE);
        let (g, _) = outage(CashCarryMode::Carry, &days).await;
        refused_at(&g, HELD).await;
        refused_by_name(&g, CANCEL_REST, "not built across a shift boundary").await;
        let html = page(&g).await;
        assert!(
            html.contains(PAGE_DELIVER) && !html.contains(PAGE_CANCEL),
            "{html}"
        );
        assert!(html.contains(PAGE_WHY_NOT_CANCEL), "{html}");
    }
}

/// The last document of the backlog is refused: there is no rest, and the page's one ruling is the
/// one the ledger allows.
#[tokio::test]
async fn with_nothing_behind_the_page_offers_the_ruling_that_is_possible() {
    let days = [day(CASHIER_A, None), open(day(CASHIER_B, None))];
    let (g, _) = outage(CashCarryMode::Carry, &days).await;
    refused_at(&g, "sale-2").await;
    let html = page(&g).await;
    assert!(html.contains(PAGE_PLAIN), "{html}");
    assert!(html.contains(DELIVER_REST), "{html}");
    assert!(!html.contains(PAGE_WHY_NOT_CANCEL), "{html}");
    refused_by_name(&g, CANCEL_REST, "not built across a shift boundary").await;
    ruled(&g, &[CLPD, OLPD]).await;
    comes_through(&g, &["CLOSED", "OPENED"]).await;
    sells_and_closes(&g, CASHIER_B, &[1, 2]).await;
}

/// What the page says before the ruling [`DELIVER_REST`] is given (the button pressed, not yet
/// confirmed), its HTML.
async fn asked_to_confirm(g: &Gateway) -> String {
    use admin_ui_common::{post, send};
    let router = admin_router(g, runner(g));
    let (cookie, csrf) = operator_actions_common::sign_in(&router).await;
    let reservation_id = pending_reservation_hex(g.app.db()).await;
    let form = [
        ("csrf", csrf.as_str()),
        ("reservation_id", reservation_id.as_str()),
        ("resolution", DELIVER_REST),
    ];
    let path = format!("/kasa/{FN}/obsluhovuvannia/resolve-operator-pending");
    let r = send(&router, post(&path, Some(&cookie), &form)).await;
    assert_eq!(r.status.as_u16(), 200, "{}", r.body);
    r.body
}

/// The page's one ruling beside a shift closed offline is "deliver the rest" also where there is no
/// rest: before it is given the page speaks of the document alone. With one document behind it the
/// page says what becomes of that one. Asking changes nothing.
#[tokio::test]
async fn the_page_speaks_of_a_rest_only_where_there_is_one() {
    const ALONE: &str = "буде записано як НЕ прийнятий ДПС; далі він чекає ручної звірки";
    const THE_REST: &str = "офлайн-документи цієї офлайн-сесії (їх";
    for (held, refused, rest) in [(None, "sale-2", 0), (Some(SALE), HELD, 1)] {
        let days = [day(CASHIER_A, None), open(day(CASHIER_B, held))];
        let (g, _) = outage(CashCarryMode::Carry, &days).await;
        refused_at(&g, refused).await;
        let before = ledger(g.app.db()).await;
        assert!(page(&g).await.contains(DELIVER_REST), "{rest}: offered");

        let html = asked_to_confirm(&g).await;
        assert_eq!(html.contains(ALONE), rest == 0, "{rest} behind: {html}");
        assert_eq!(html.contains(THE_REST), rest > 0, "{rest} behind: {html}");
        let counted = format!("{THE_REST} {rest}) — передано");
        assert_eq!(html.contains(&counted), rest > 0, "{rest} behind: {html}");
        assert_eq!(ledger(g.app.db()).await, before, "{rest}: only asked");
    }
}

/// The Z (or `SHIFT_CLOSE`) of the shift that stands closed: ruled out, it would open that shift
/// again beside the next one. Both rulings are refused by name, the page offers neither and says
/// what is left; the cause removed, «Передати ще раз» delivers everything.
#[tokio::test]
async fn the_z_of_the_closed_shift_is_never_given_up() {
    for closed_by in [Z, "SHIFT_CLOSE"] {
        let mut first = day(CASHIER_A, None);
        first.closed_by = Some(closed_by);
        let days = [first, open(day(CASHIER_B, None))];
        let (g, _) = outage(CashCarryMode::Carry, &days).await;
        refused_at(&g, "z-1").await;
        refused_by_name(&g, DELIVER_REST, "DELIVER_REST_OVER_DETACHED_SHIFT_CLOSE").await;
        refused_by_name(&g, CANCEL_REST, "not built across a shift boundary").await;
        let html = page(&g).await;
        for button in [PAGE_DELIVER, PAGE_CANCEL, PAGE_PLAIN] {
            assert!(!html.contains(button), "{button}: {html}");
        }
        assert!(
            html.contains("він закриває зміну, після якої вже"),
            "{html}"
        );
        assert!(html.contains("Усуньте причину відмови"), "{html}");

        assert_eq!(retry(&g).await.exit_code, 0);
        comes_through(&g, &["CLOSED", "OPENED"]).await;
        issue_online(&g, CASHIER_B, SELL, "after", CASH_SALE).await;
        assert_clean(g.app.db()).await;
    }
}

/// The next shift's opening and the session's BEGIN: "deliver the rest" is refused by the names it
/// always had, "cancel the rest" as across any boundary; the page offers neither.
#[tokio::test]
async fn an_opening_and_the_sessions_begin_are_only_sent_again() {
    for (idem, named) in [
        ("open-2", "DELIVER_REST_OVER_SHIFT_OPEN"),
        ("begin", "DELIVER_REST_OVER_SESSION_BEGIN"),
    ] {
        let days = [day(CASHIER_A, None), open(day(CASHIER_B, None))];
        let (g, _) = outage(CashCarryMode::Carry, &days).await;
        if idem == "begin" {
            g.tax.reject_send_in(0);
            stop(&g).await;
            let_the_window_pass(g.app.db()).await;
        } else {
            refused_at(&g, idem).await;
        }
        refused_by_name(&g, DELIVER_REST, named).await;
        refused_by_name(&g, CANCEL_REST, "not built across a shift boundary").await;
        let html = page(&g).await;
        assert!(
            !html.contains(PAGE_DELIVER) && !html.contains(PAGE_CANCEL),
            "{html}"
        );
        assert!(html.contains("Усуньте причину відмови"), "{html}");
        assert_eq!(retry(&g).await.exit_code, 0);
        comes_through(&g, &["CLOSED", "OPENED"]).await;
        sells_and_closes(&g, CASHIER_B, &[1, 2]).await;
    }
}

/// The Z of the register's CURRENT shift, another shift standing closed beside it: given up as
/// anywhere — the shift is open again, and its next Z carries the number. The ruling takes that shift
/// back itself, the closed one comes back with the post-step — or, the process dead between the two,
/// with the drain's next pass.
#[tokio::test]
async fn the_z_of_the_current_shift_is_given_up_beside_a_closed_one() {
    for mode in MODES {
        for whole_ruling in [true, false] {
            let days = [day(CASHIER_A, None), day(CASHIER_B, None)];
            let (g, _) = outage(mode, &days).await;
            refused_at(&g, "z-2").await;
            assert_eq!(shift_states(g.app.db()).await, [RMR, RMR], "the stop");
            let g = if whole_ruling {
                ruled(&g, &[CLPD, OLPD]).await;
                g
            } else {
                let g = rule_and_die(g).await;
                assert_eq!(shift_states(g.app.db()).await, [RMR, OLPD], "fixture");
                g
            };
            assert_eq!(doc_state(g.app.db(), "z-2").await, RMR);
            comes_through(&g, &["CLOSED", "OPENED"]).await;
            sells_and_closes(&g, CASHIER_B, &[1, 2]).await;
        }
    }
}

// ─── the ledger oracle ───────────────────────────────────────────────────────

/// Without a boundary there is nothing to accept: the drawer is stored when the Z is delivered, after
/// the ruling, and never had the receipt's cash.
#[tokio::test]
async fn within_one_shift_the_drawer_and_the_journal_are_not_apart() {
    for held in [EVERY_KIND[0], EVERY_KIND[1]] {
        let days = [day(CASHIER_A, Some(held))];
        let (g, _) = outage(CashCarryMode::Carry, &days).await;
        let pool = g.app.db();
        refused_at(&g, HELD).await;
        ruled(&g, &[CLPD]).await;
        assert_eq!(named_zs(pool).await.len(), 1);
        comes_through(&g, &["CLOSED"]).await;
        issue_online(&g, CASHIER_B, OPEN, "open-after", NO_GOODS).await;
        assert_eq!(
            reconcile_opening_anchor(pool, FN).await.unwrap(),
            Some((2 * KOP, 2 * KOP)),
            "{}",
            held.0
        );
        assert_clean(pool).await;
    }
}

/// Across it the oracle accepts the cash of exactly the receipt the ruling names, once. CRAFTED: the
/// name taken out of the ruling's row, put on another receipt, on a Z of another shift; named twice
/// in the row it is still one receipt.
#[tokio::test]
async fn the_oracle_accepts_only_the_named_receipts_cash_and_once() {
    for held in [EVERY_KIND[0], EVERY_KIND[1]] {
        let days = [
            day(CASHIER_A, Some(held)),
            day(CASHIER_B, None),
            open(day(CASHIER_A, None)),
        ];
        let (g, shifts) = outage(CashCarryMode::Carry, &days).await;
        let pool = g.app.db();
        refused_at(&g, HELD).await;
        ruled(&g, &[CLPD, CLPD, OLPD]).await;
        comes_through(&g, &["CLOSED", "CLOSED", "OPENED"]).await;
        let stored = cash(pool, shifts[2]).await;
        let apart = Some((stored - held.2, stored));
        assert_eq!(reconcile_opening_anchor(pool, FN).await.unwrap(), apart);

        let row = audit_rows(pool, COMPLETION).await.remove(0).1;
        let name = row["z_carries_ruled_out"][0].clone();
        let with = |field: &str, value: String| {
            let mut other = name.clone();
            other[field] = json!(value);
            other
        };
        let drift = Violation::CashAnchorDrift {
            fiscal_number: FN.into(),
            stored,
            re_derived: stored - held.2,
        };
        let another = with("ruled_out_document_id", document(pool, "sale-1").await);
        let another_z = with("z_document_id", document(pool, "z-2").await);
        for (what, names, expected) in [
            ("not named", vec![], vec![drift.clone()]),
            ("another receipt", vec![another], vec![drift.clone()]),
            ("another shift's Z", vec![another_z], vec![drift.clone()]),
            ("named twice", vec![name.clone(), name.clone()], vec![]),
            ("as written", vec![name.clone()], vec![]),
        ] {
            write_names(pool, &row, names).await;
            assert_eq!(scan(pool).await.unwrap(), expected, "{}: {what}", held.0);
        }
    }
}

/// CRAFTED: the ruling's row with `names` for its `z_carries_ruled_out`.
async fn write_names(pool: &SqlitePool, row: &Value, names: Vec<Value>) {
    let mut row = row.clone();
    row["z_carries_ruled_out"] = Value::Array(names);
    let written = sqlx::query("UPDATE audit_log SET event_payload_json = ? WHERE event_type = ?")
        .bind(row.to_string())
        .bind(COMPLETION)
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(written.rows_affected(), 1);
}
