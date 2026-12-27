//! A Z over THE receipt the register sells offline over (`z_builder::z_gate`, operator's decision
//! 2026-12-27; bd `PRRO_GATE-hdgz`): an ONLINE one whose answer was lost, or an OFFLINE one whose
//! delivery was interrupted. Both forms through the real ingress core, write path, automatic Z,
//! held-probe loop, drain and rulings, over a stub tax service that keeps what it took:
//! - the Z passes at any age of the shift, counts the receipt, names it in its one Warning row, and
//!   from then on every sum of the shift counts it, once;
//! - what becomes of the shifts when the receipt is taken, when it is sent again, when it is
//!   definitely refused and ruled "not accepted";
//! - every neighbour of the rule, where the Z waits as it always did.
//!
//! The online form with the next shift, both fates and the 36 h, is in
//! `next_shift_during_an_outage.rs`; a receipt with its number is `z_over_24h_offline.rs`. Made-up
//! register and names; nothing leaves the machine.

mod admin_ui_common;
mod common;
mod drain_stop_common;
mod operator_actions_common;

use std::time::Duration;

use drain_stop_common::*;
use prro::db::invariant_scan::{assert_clean, scan};
use prro::db::models::enums::DocState;
use prro::db::models::ids::ShiftId;
use prro::db::repositories::cash_carry_settings::CashCarryMode;
use prro::db::repositories::fiscal_documents::{
    counted_in_shift_sums, counted_shift_receipts, is_ruled_out,
};
use prro::operator_actions::{report, ActionReport, ActionRequest, Entry};
use prro::runtime::ingress::convert::aggregate_z_payload_for_shift;
use prro::runtime::ingress::z_builder::{z_gate, ZGate};
use prro::runtime::supervisor::{
    convergence_tick_for_testing, drain_tick_for_testing, probe_tick_for_testing,
    HeldProbeLoopForTesting,
};
use prro::services::cash_ledger::{cash_on_hand_for_fn, reconcile_opening_anchor};
use prro::services::reconciliation::RuntimeView;
use prro::services::time_budget::SystemClock;
use prro::services::write_path::AutoZOutcome;
use serde_json::{json, Value};
use sqlx::SqlitePool;

const OPEN: &str = "SHIFT_OPEN";
const SELL: &str = "SELL";
const Z: &str = "Z_REPORT";
const OVER: &str = "Z_OVER_UNCONFIRMED_DOCUMENT";
/// The cash of one [`CASH_SALE`]; the shift of a fixture has three of them.
const KOP: i64 = 1500;

/// How the receipt `disputed` came to rest `SENDING`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Form {
    /// Issued online, its answer lost.
    Online,
    /// Issued offline, the answer to its delivery lost.
    Offline,
}

const FORMS: [Form; 2] = [Form::Online, Form::Offline];

impl Form {
    fn kind(self) -> &'static str {
        match self {
            Form::Online => "HELD_ONLINE",
            Form::Offline => "HELD_OFFLINE",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fate {
    Taken,
    NotTaken,
}

const FATES: [Fate; 2] = [Fate::Taken, Fate::NotTaken];

/// One pass of the supervisor's held-probe loop, from a fresh loop state.
async fn held_pass(g: &Gateway) {
    let mut held_loop = HeldProbeLoopForTesting::default();
    held_loop.tick(&g.app, &g.registry, &[FN.to_string()]).await;
}

/// A shift opened online with three cash sales; the middle one, `disputed`, rests `SENDING` with no
/// answer, the link is gone, and the register sells offline over it.
async fn sells_over(form: Form, fate: Fate, mode: CashCarryMode) -> Gateway {
    let g = gateway(Seam::Open).await;
    g.tax.check_the_chain();
    g.tax.refuse_copies();
    let pool = g.app.db();
    prro::admin_w4_z0::set_cash_carry_by(pool, FN, mode, None)
        .await
        .expect("the cash mode");
    issue_online(&g, CASHIER_A, OPEN, "open-1", NO_GOODS).await;
    let lose = |ahead: usize| match fate {
        Fate::Taken => g.tax.lose_answer_in(ahead),
        Fate::NotTaken => g.tax.drop_send_in(ahead),
    };
    match form {
        Form::Online => {
            issue_online(&g, CASHIER_A, SELL, "sell-1", CASH_SALE).await;
            let codes: Vec<String> = (0..20).map(|i| format!("ZOH-{i}")).collect();
            prro::admin::seed_dps_offline_codes(pool, FN, &codes)
                .await
                .expect("seed codes");
            lose(0);
            let lost = drive(&g, CASHIER_A, SELL, "disputed", CASH_SALE).await;
            assert_eq!(lost.status, 202, "fixture: {lost:?}");
        }
        Form::Offline => {
            go_offline(&g, 20).await;
            for idem in ["sell-1", "disputed", "off-1"] {
                issue(&g, CASHIER_A, SELL, idem, CASH_SALE).await;
            }
            link_back(&g).await;
            lose(2); // the BEGIN, the first sale, the second
            stop(&g).await;
        }
    }
    g.tax.last_chk_down(true);
    assert_eq!(node_mode(pool).await, "STOP_MODE", "fixture");
    held_pass(&g).await;
    assert_eq!(node_mode(pool).await, "OFFLINE", "fixture");
    assert_eq!(doc_state(pool, "disputed").await, "SENDING", "fixture");
    if form == Form::Online {
        issue(&g, CASHIER_A, SELL, "off-1", CASH_SALE).await;
    }
    assert_clean(pool).await;
    g
}

/// `hours` go by for the shift (its SHIFT_OPEN is numbered: its time may move).
async fn shift_is_open_for(pool: &SqlitePool, hours: i64) {
    let opened_at = (chrono::Utc::now() - chrono::Duration::hours(hours)).to_rfc3339();
    sqlx::query(
        "UPDATE fiscal_documents SET business_ts = ? WHERE doc_type = 'SHIFT_OPEN' \
         AND shift_id = (SELECT current_shift_id FROM node_state WHERE fiscal_number = ?)",
    )
    .bind(opened_at)
    .bind(FN)
    .execute(pool)
    .await
    .unwrap();
}

/// One round of the supervisor's loops, a drain that is due among them.
async fn round(g: &Gateway) {
    let fns = [FN.to_string()];
    let due = Duration::from_secs(3600);
    held_pass(g).await;
    g.app.advance_drain_backoff_for_testing(FN, due).await;
    probe_tick_for_testing(&g.app, &g.registry, &fns).await;
    g.app.advance_drain_backoff_for_testing(FN, due).await;
    drain_tick_for_testing(&g.app, &g.registry, &fns).await;
    convergence_tick_for_testing(&g.app, &g.registry, &fns).await;
    assert_clean(g.app.db()).await;
}

/// The link is back for good: `ONLINE`, every document accepted, in order, each once.
async fn all_is_delivered(g: &Gateway) {
    let pool = g.app.db();
    g.tax.last_chk_down(false);
    let_the_window_pass(pool).await;
    for _ in 0..4 {
        round(g).await;
    }
    assert_eq!(node_mode(pool).await, "ONLINE");
    let rows: Vec<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT doc_type, state, server_fiscal_no FROM fiscal_documents \
         WHERE fiscal_number = ? ORDER BY lnd",
    )
    .bind(FN)
    .fetch_all(pool)
    .await
    .unwrap();
    for (doc_type, state, _) in &rows {
        assert_eq!(state, "ACK", "{doc_type}: {rows:?}");
    }
    let numbers: Vec<String> = rows.into_iter().map(|r| r.2.unwrap()).collect();
    assert_eq!(numbers, g.tax.accepted(), "in order");
    g.tax.assert_nothing_registered_twice();
}

/// `(document_id hex, lnd)` of the document of request `idem`.
async fn document(pool: &SqlitePool, idem: &str) -> (String, i64) {
    sqlx::query_as(
        "SELECT lower(hex(fd.document_id)), fd.lnd FROM fiscal_documents fd \
         JOIN ingress_inbox i ON i.request_id = fd.request_id \
         WHERE i.idempotency_key = ? AND fd.fiscal_number = ?",
    )
    .bind(idem)
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// The stored body of the document of request `idem`.
async fn payload(pool: &SqlitePool, idem: &str) -> String {
    sqlx::query_scalar(
        "SELECT fd.payload_json FROM fiscal_documents fd \
         JOIN ingress_inbox i ON i.request_id = fd.request_id WHERE i.idempotency_key = ?",
    )
    .bind(idem)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// `(sales, their cash)` of a Z's body.
fn sums(body: &str) -> (i64, i64) {
    let body: Value = serde_json::from_str(body).unwrap();
    (
        body["sell_count"].as_i64().unwrap(),
        body["payments"][0]["sum_in_kop"].as_i64().unwrap(),
    )
}

/// …and of the shift as its X and the admin page work them out now.
async fn sums_now(pool: &SqlitePool, shift: ShiftId) -> (i64, i64) {
    let now = aggregate_z_payload_for_shift(pool, FN, shift)
        .await
        .expect("the shift's sums");
    sums(&now.payload_json)
}

/// Constructed: columns of the document of request `idem`, `set` an SQL fragment.
async fn set_document(pool: &SqlitePool, idem: &str, set: &str) {
    sqlx::query(&format!(
        "UPDATE fiscal_documents SET {set} WHERE lower(hex(document_id)) = ?"
    ))
    .bind(document(pool, idem).await.0)
    .execute(pool)
    .await
    .unwrap();
}

/// Constructed: the node's mode.
async fn set_mode(pool: &SqlitePool, mode: &str) {
    sqlx::query("UPDATE node_state SET mode = ? WHERE fiscal_number = ?")
        .bind(mode)
        .bind(FN)
        .execute(pool)
        .await
        .unwrap();
}

/// The gate's own answer for the current shift.
async fn gate(g: &Gateway) -> ZGate {
    let pool = g.app.db();
    let shift = current(pool).await;
    z_gate(pool, &SystemClock, FN, shift).await.expect("a gate")
}

/// The gate says "wait", naming exactly the documents of `idems`.
async fn the_gate_waits_for(g: &Gateway, idems: &[&str], why: &str) {
    let ZGate::Pending { blocking } = gate(g).await else {
        panic!("{why}: the Z passed");
    };
    let mut named = Vec::new();
    for idem in idems {
        named.push(document(g.app.db(), idem).await.0);
    }
    let blocking: Vec<String> = blocking
        .iter()
        .map(|(id, _)| id.as_bytes().iter().map(|b| format!("{b:02x}")).collect())
        .collect();
    assert_eq!(blocking, named, "{why}");
}

/// The Z of request `idem` was issued over `disputed`: its totals, its one Warning row.
async fn went_over(g: &Gateway, form: Form, idem: &str) {
    let pool = g.app.db();
    assert_eq!(sums(&payload(pool, idem).await), (3, 3 * KOP), "{form:?}");
    let (id, lnd) = document(pool, "disputed").await;
    let rows = audit_rows(pool, OVER).await;
    assert_eq!(rows.len(), 1, "{form:?}: {rows:?}");
    assert_eq!(
        rows[0].1["z_document_id"],
        document(pool, idem).await.0.as_str()
    );
    assert_eq!(
        rows[0].1["documents"],
        json!([{
            "document_id": id,
            "state": "SENDING",
            "lnd": lnd,
            "server_fiscal_no": null,
            "kind": form.kind(),
        }]),
        "{form:?}"
    );
}

async fn action(g: &Gateway, request: ActionRequest) -> ActionReport {
    let command = request.command();
    let action = request.parse().expect("well formed");
    let result = runner(g)
        .run_in_service(action, Entry::ControlChannel)
        .await;
    let said = report(command, &result);
    eprintln!("TRACE {command}: {said:?}");
    said
}

async fn rule(g: &Gateway, resolution: &str) -> ActionReport {
    let reservation_id = pending_reservation_hex(g.app.db()).await;
    action(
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

/// What the register's maintenance page says.
async fn maintenance_page(g: &Gateway) -> String {
    use admin_ui_common::{get, send, visible_text};
    let router = admin_router(g, runner(g));
    let (cookie, _csrf) = operator_actions_common::sign_in(&router).await;
    let path = format!("/kasa/{FN}/obsluhovuvannia");
    let r = send(&router, get(&path, Some(&cookie))).await;
    assert_eq!(r.status.as_u16(), 200);
    visible_text(&r.body)
}

/// The newest `OPERATOR_COMPLETION` row's body.
async fn ruling(pool: &SqlitePool) -> Value {
    audit_rows(pool, "OPERATOR_COMPLETION")
        .await
        .pop()
        .expect("a ruling")
        .1
}

// ─── the Z let through ───────────────────────────────────────────────────────

/// The offline form: an evening Z passes over the sale the interrupted drain left without an answer,
/// the next shift opens beside the closed one, sells and closes. The link is back: the sale is
/// settled first — taken, or the same bytes sent once more — then everything is delivered in order,
/// each document once, and both shifts end `CLOSED`.
#[tokio::test]
async fn over_a_sale_an_interrupted_drain_holds_the_evening_z_passes_and_the_next_shift_opens() {
    for fate in FATES {
        let g = sells_over(Form::Offline, fate, CashCarryMode::Reset).await;
        let pool = g.app.db();
        let first = current(pool).await;
        issue(&g, CASHIER_A, Z, "z-1", NO_GOODS).await;
        went_over(&g, Form::Offline, "z-1").await;
        assert_eq!(row_state(pool, first).await, CLPD);
        assert_clean(pool).await;

        issue(&g, CASHIER_B, OPEN, "open-2", NO_GOODS).await;
        let second = current(pool).await;
        issue(&g, CASHIER_B, SELL, "sell-2", CASH_SALE).await;
        issue(&g, CASHIER_B, Z, "z-2", NO_GOODS).await;
        assert_eq!(sums(&payload(pool, "z-2").await), (1, KOP), "{fate:?}");
        assert_clean(pool).await;

        let bytes = stored_signed(pool, "disputed").await;
        all_is_delivered(&g).await;
        assert_eq!(stored_signed(pool, "disputed").await, bytes, "{fate:?}");
        let sent = if fate == Fate::Taken { 1 } else { 2 };
        assert_eq!(wire_attempts(pool, "disputed").await, sent, "{fate:?}");
        assert_eq!(row_state(pool, first).await, "CLOSED", "{fate:?}");
        assert_eq!(row_state(pool, second).await, "CLOSED", "{fate:?}");
        issue_online(&g, CASHIER_A, OPEN, "open-3", NO_GOODS).await;
        assert_clean(pool).await;
    }
}

/// The automatic Z at 24 h passes by the same gate and does not say it waits.
#[tokio::test]
async fn the_automatic_z_passes_over_it_too() {
    for form in FORMS {
        let g = sells_over(form, Fate::NotTaken, CashCarryMode::Reset).await;
        let pool = g.app.db();
        shift_is_open_for(pool, 25).await;
        let ctx = signing_ctx_for(CASHIER_A);
        let sign = fn_sign();
        let view = RuntimeView {
            dps: &*g.tax,
            signing_ctx: &ctx,
            fn_sign: &sign,
        };
        let outcome = g
            .app
            .auto_z_close_over_limit_for_fn(FN, &SystemClock, &view)
            .await
            .expect("an automatic Z tick");
        assert_eq!(outcome, AutoZOutcome::Issued, "{form:?}");
        let made: String = sqlx::query_scalar(
            "SELECT payload_json FROM fiscal_documents WHERE doc_type = 'Z_REPORT'",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(sums(&made), (3, 3 * KOP), "{form:?}");
        let named = &audit_rows(pool, OVER).await[0].1["documents"];
        assert_eq!(named[0]["kind"], form.kind());
        assert!(audit_rows(pool, "AUTO_Z_QUIESCENCE_PENDING")
            .await
            .is_empty());
        assert_eq!(projection(pool).await.0, CLPD);
        assert_clean(pool).await;
    }
}

/// `SHIFT_CLOSE` shares the gate.
#[tokio::test]
async fn a_shift_close_passes_over_it_too() {
    for form in FORMS {
        let g = sells_over(form, Fate::Taken, CashCarryMode::Reset).await;
        issue(&g, CASHIER_A, "SHIFT_CLOSE", "close", NO_GOODS).await;
        let named = &audit_rows(g.app.db(), OVER).await[0].1["documents"];
        assert_eq!(named[0]["kind"], form.kind());
        assert_clean(g.app.db()).await;
    }
}

/// A mix of the kinds passes, and each is named by its own: `sell-1` put back to wait for its
/// confirmation. (Constructed: in one shift a numbered sale and a held one take two outages.)
#[tokio::test]
async fn a_numbered_sale_beside_the_held_one_passes_too_and_each_is_named_by_its_kind() {
    let g = sells_over(Form::Online, Fate::Taken, CashCarryMode::Reset).await;
    let pool = g.app.db();
    set_document(pool, "sell-1", "state = 'SENT'").await;
    issue(&g, CASHIER_A, Z, "z-1", NO_GOODS).await;
    assert_eq!(sums(&payload(pool, "z-1").await), (3, 3 * KOP));
    let named = audit_rows(pool, OVER).await.remove(0).1;
    let kinds: Vec<&Value> = (named["documents"].as_array().unwrap().iter())
        .map(|d| &d["kind"])
        .collect();
    assert_eq!(kinds, ["NUMBERED", "HELD_ONLINE"]);
}

// ─── the shift's sums ────────────────────────────────────────────────────────

/// Every sum of the shift — the Z's, the X's and the admin page's, the drawer the next shift opens
/// with, the cash its guard lets out, what the scan works out again — counts the held sale from the
/// Z on, once, and goes on counting it once when the tax service has taken it. Before the Z an
/// online one without an answer is in none of them.
#[tokio::test]
async fn every_sum_of_the_shift_counts_the_held_sale_once() {
    for form in FORMS {
        for fate in FATES {
            let why = format!("{form:?} {fate:?}");
            let g = sells_over(form, fate, CashCarryMode::Carry).await;
            let pool = g.app.db();
            let first = current(pool).await;
            let before = if form == Form::Online { 2 } else { 3 };
            assert_eq!(sums_now(pool, first).await, (before, before * KOP), "{why}");
            assert_eq!(cash_on_hand_for_fn(pool, FN).await.unwrap(), before * KOP);

            issue(&g, CASHIER_A, Z, "z-1", NO_GOODS).await;
            went_over(&g, form, "z-1").await;
            assert_eq!(sums_now(pool, first).await, (3, 3 * KOP), "{why}");
            assert_eq!(cash_on_hand_for_fn(pool, FN).await.unwrap(), 3 * KOP);

            issue(&g, CASHIER_B, OPEN, "open-2", NO_GOODS).await;
            let drawer = Some((3 * KOP, 3 * KOP));
            let anchor = || async { reconcile_opening_anchor(pool, FN).await.unwrap() };
            assert_eq!(anchor().await, drawer, "{why}");
            assert_eq!(cash_on_hand_for_fn(pool, FN).await.unwrap(), 3 * KOP);
            assert_clean(pool).await;

            all_is_delivered(&g).await;
            assert_eq!(row_state(pool, first).await, "CLOSED", "{why}");
            assert_eq!(sums(&payload(pool, "z-1").await), (3, 3 * KOP), "{why}");
            assert_eq!(sums_now(pool, first).await, (3, 3 * KOP), "{why}");
            assert_eq!(anchor().await, drawer, "{why}");
            let closed_with: i64 =
                sqlx::query_scalar("SELECT cash_balance_kop FROM shifts ORDER BY rowid LIMIT 1")
                    .fetch_one(pool)
                    .await
                    .unwrap();
            assert_eq!(closed_with, 3 * KOP, "{why}");
            assert_clean(pool).await;
        }
    }
}

/// The SQL half of the predicate (`NAMED_BY_A_STANDING_Z_SQL`, through the one read) and its Rust
/// half (`counted_in_shift_sums`) say the same for every state of the receipt and every state of the
/// Z: a `SENDING` receipt is counted while the Z that names it stands — not ruled out, not never
/// owed — and any other state decides by itself. (Constructed states.)
#[tokio::test]
async fn the_sums_of_a_shift_count_a_held_receipt_only_under_a_standing_z() {
    let g = sells_over(Form::Online, Fate::Taken, CashCarryMode::Reset).await;
    let pool = g.app.db();
    let shift = current(pool).await;
    issue(&g, CASHIER_A, Z, "z-1", NO_GOODS).await;
    let mut conn = pool.acquire().await.unwrap();
    // What the schema's own checks refuse is not a state of the ledger.
    let mut asked = 0;
    for z_state in DocState::ALL {
        for (marked, z_number) in [(false, None), (true, None), (false, Some("DPS-Z"))] {
            let set = sqlx::query(
                "UPDATE fiscal_documents SET state = ?, server_fiscal_no = ?, \
                        chain_superseded_at = CASE WHEN ? THEN datetime('now') END \
                 WHERE doc_type = 'Z_REPORT'",
            )
            .bind(z_state.as_str())
            .bind(z_number)
            .bind(marked)
            .execute(&mut *conn)
            .await;
            if set.is_err() {
                continue;
            }
            let never_owed = matches!(z_state, DocState::Cancelled | DocState::Aborted)
                || (*z_state == DocState::Rejected && z_number.is_none());
            let stands = !is_ruled_out(z_state.as_str(), marked) && !never_owed;
            for state in DocState::ALL {
                for number in [None, Some("DPS-R")] {
                    let set = sqlx::query(
                        "UPDATE fiscal_documents SET state = ?, server_fiscal_no = ? \
                         WHERE document_id = (SELECT fd.document_id FROM fiscal_documents fd \
                               JOIN ingress_inbox i ON i.request_id = fd.request_id \
                               WHERE i.idempotency_key = 'disputed')",
                    )
                    .bind(state.as_str())
                    .bind(number)
                    .execute(&mut *conn)
                    .await;
                    if set.is_err() {
                        continue;
                    }
                    asked += 1;
                    let counted = counted_shift_receipts(&mut conn, FN, shift, None)
                        .await
                        .unwrap()
                        .len();
                    let expected = counted_in_shift_sums(state.as_str(), None, number, stands);
                    assert_eq!(
                        counted,
                        2 + usize::from(expected),
                        "receipt {state:?} {number:?}, Z {z_state:?} {z_number:?} ruled={marked}"
                    );
                }
            }
        }
    }
    assert!(asked > 500, "{asked}");
}

// ─── the receipt the tax service does not take ───────────────────────────────

/// The online form: after the link is back the resend is definitely refused and a person rules "not
/// accepted". The Z and the drawer the next shift opened with stay as they were; the ruling's one
/// row names the Z that carries the sale; the scan accepts exactly its cash; everything else is
/// delivered and the first shift is closed.
#[tokio::test]
async fn refused_and_ruled_not_accepted_the_z_and_the_drawer_stay_and_the_ruling_names_the_z() {
    let g = sells_over(Form::Online, Fate::NotTaken, CashCarryMode::Carry).await;
    let pool = g.app.db();
    let first = current(pool).await;
    issue(&g, CASHIER_A, Z, "z-1", NO_GOODS).await;
    issue(&g, CASHIER_B, OPEN, "open-2", NO_GOODS).await;
    let z_was = payload(pool, "z-1").await;

    g.tax.last_chk_down(false);
    let_the_window_pass(pool).await;
    g.tax.reject_send_in(0);
    held_pass(&g).await;
    assert_eq!(node_mode(pool).await, "STOP_MODE");
    assert_eq!(doc_state(pool, "disputed").await, "SENDING");
    assert_clean(pool).await;

    let_the_window_pass(pool).await;
    let said = rule(&g, "not-accepted").await;
    assert_eq!(said.exit_code, 0, "{said:?}");
    assert_eq!(doc_state(pool, "disputed").await, RMR);
    let (id, lnd) = document(pool, "disputed").await;
    let z_number: i64 =
        sqlx::query_scalar("SELECT z_report_number FROM fiscal_documents WHERE doc_type = ?")
            .bind(Z)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(
        ruling(pool).await["z_carries_ruled_out"],
        json!([{
            "z_document_id": document(pool, "z-1").await.0,
            "z_report_number": z_number,
            "ruled_out_document_id": id,
            "ruled_out_lnd": lnd,
            "ruled_out_doc_type": "SELL",
            "ruled_out_total_kop": KOP,
        }])
    );
    // The stored drawer has its cash, the journal does not, and the scan knows why.
    let apart = Some((2 * KOP, 3 * KOP));
    assert_eq!(reconcile_opening_anchor(pool, FN).await.unwrap(), apart);
    assert_eq!(scan(pool).await.unwrap(), vec![]);

    for _ in 0..4 {
        round(&g).await;
    }
    assert_eq!(node_mode(pool).await, "ONLINE");
    assert_eq!(row_state(pool, first).await, "CLOSED");
    assert_eq!(doc_state(pool, "z-1").await, "ACK");
    assert_eq!(payload(pool, "z-1").await, z_was, "never rewritten");
    assert_eq!(sums_now(pool, first).await, (2, 2 * KOP));
    assert_eq!(reconcile_opening_anchor(pool, FN).await.unwrap(), apart);
    assert_eq!(cash_on_hand_for_fn(pool, FN).await.unwrap(), 3 * KOP);
    issue_online(&g, CASHIER_B, SELL, "again", CASH_SALE).await;
    assert_clean(pool).await;
}

/// The same with the ruling before the next shift: the drawer is stored when the Z is delivered,
/// without the sale's cash, and there is nothing for the scan to accept.
#[tokio::test]
async fn ruled_not_accepted_before_the_next_shift_the_drawer_is_stored_without_it() {
    let g = sells_over(Form::Online, Fate::NotTaken, CashCarryMode::Carry).await;
    let pool = g.app.db();
    let first = current(pool).await;
    issue(&g, CASHIER_A, Z, "z-1", NO_GOODS).await;
    g.tax.last_chk_down(false);
    let_the_window_pass(pool).await;
    g.tax.reject_send_in(0);
    held_pass(&g).await;
    let_the_window_pass(pool).await;
    assert_eq!(rule(&g, "not-accepted").await.exit_code, 0);
    for _ in 0..4 {
        round(&g).await;
    }
    assert_eq!(row_state(pool, first).await, "CLOSED");
    assert_eq!(sums(&payload(pool, "z-1").await), (3, 3 * KOP));
    issue_online(&g, CASHIER_B, OPEN, "open-2", NO_GOODS).await;
    assert_eq!(
        reconcile_opening_anchor(pool, FN).await.unwrap(),
        Some((2 * KOP, 2 * KOP))
    );
    assert_clean(pool).await;
}

/// A "not accepted" with no Z over the sale names none: the field is not there.
#[tokio::test]
async fn a_ruling_with_no_z_over_the_sale_names_none() {
    let g = sells_over(Form::Online, Fate::NotTaken, CashCarryMode::Reset).await;
    let pool = g.app.db();
    g.tax.last_chk_down(false);
    let_the_window_pass(pool).await;
    g.tax.reject_send_in(0);
    held_pass(&g).await;
    let_the_window_pass(pool).await;
    assert_eq!(rule(&g, "not-accepted").await.exit_code, 0);
    assert_eq!(ruling(pool).await.get("z_carries_ruled_out"), None);
}

/// The offline form refused by the drain, as a refusal in the drain is today: the register stops.
/// With the Z the last document, a person rules "deliver the rest": the Z is delivered as printed
/// and the ruling names it.
#[tokio::test]
async fn an_offline_sale_refused_under_its_z_is_ruled_and_the_z_delivered_as_printed() {
    let g = sells_over(Form::Offline, Fate::NotTaken, CashCarryMode::Carry).await;
    let pool = g.app.db();
    let first = current(pool).await;
    issue(&g, CASHIER_A, Z, "z-1", NO_GOODS).await;
    g.tax.last_chk_down(false);
    let_the_window_pass(pool).await;
    g.tax.reject_send_in(0);
    held_pass(&g).await;
    assert_eq!(node_mode(pool).await, "STOP_MODE");
    let_the_window_pass(pool).await;
    let said = rule(&g, "not-accepted-offline-deliver-rest").await;
    assert_eq!(said.exit_code, 0, "{said:?}");
    let carries = ruling(pool).await["z_carries_ruled_out"].take();
    assert_eq!(carries[0]["ruled_out_total_kop"], KOP, "{carries}");
    for _ in 0..4 {
        round(&g).await;
    }
    assert_eq!(node_mode(pool).await, "ONLINE");
    assert_eq!(row_state(pool, first).await, "CLOSED");
    assert_eq!(doc_state(pool, "z-1").await, "ACK");
    assert_eq!(sums(&payload(pool, "z-1").await), (3, 3 * KOP));
    issue_online(&g, CASHIER_B, OPEN, "open-2", NO_GOODS).await;
    assert_eq!(
        reconcile_opening_anchor(pool, FN).await.unwrap(),
        Some((2 * KOP, 2 * KOP))
    );
    assert_clean(pool).await;
}

/// …and with the next shift open beside it: pinned as it is for any offline receipt refused across a
/// shift boundary (`shift_detached_drain.rs`, slice 3): both "not accepted" rulings are refused by
/// name, nothing changes; the cause removed, «Передати ще раз» delivers everything.
#[tokio::test]
async fn an_offline_sale_refused_with_the_next_shift_open_can_only_be_delivered() {
    let g = sells_over(Form::Offline, Fate::NotTaken, CashCarryMode::Reset).await;
    let pool = g.app.db();
    let first = current(pool).await;
    issue(&g, CASHIER_A, Z, "z-1", NO_GOODS).await;
    issue(&g, CASHIER_B, OPEN, "open-2", NO_GOODS).await;
    let second = current(pool).await;
    g.tax.last_chk_down(false);
    let_the_window_pass(pool).await;
    g.tax.reject_send_in(0);
    held_pass(&g).await;
    assert_eq!(node_mode(pool).await, "STOP_MODE");
    let_the_window_pass(pool).await;
    // What a person sees meanwhile: the status and the maintenance page name the stop.
    let attention = prro::runtime::ingress::server::build_status(pool, FN, None)
        .await
        .expect("the status")
        .attention;
    eprintln!("TRACE attention: {attention:?}");
    assert!(
        attention.contains(&"NODE_STOP_MODE".to_string()),
        "{attention:?}"
    );
    let page = maintenance_page(&g).await;
    let page: String = page.split_whitespace().collect::<Vec<_>>().join(" ");
    let text: Vec<char> = page.chars().collect();
    for part in text.chunks(160) {
        eprintln!("TRACE page: {}", part.iter().collect::<String>());
    }
    let (_, lnd) = document(pool, "disputed").await;
    assert!(page.contains(&format!("№ {lnd}")), "{page}");
    assert!(page.contains("Передати ще раз"), "{page}");

    let was = ledger(pool).await;
    for resolution in ["not-accepted-offline", "not-accepted-offline-deliver-rest"] {
        let said = rule(&g, resolution).await;
        assert_eq!(said.exit_code, 65, "{resolution}: {said:?}");
        assert!(
            said.stderr.join("\n").contains(
                "a not-accepted-offline ruling is refused: the register has 1 shift(s) closed \
                 offline and not yet delivered, after which the next shift was opened"
            ),
            "{resolution}: {said:?}"
        );
        assert_eq!(ledger(pool).await, was, "{resolution}");
    }
    // The cause removed.
    let said = action(
        &g,
        ActionRequest::RetryDelivery {
            fiscal_number: FN.into(),
        },
    )
    .await;
    assert_eq!(said.exit_code, 0, "{said:?}");
    all_is_delivered(&g).await;
    assert_eq!(row_state(pool, first).await, "CLOSED");
    assert_eq!(row_state(pool, second).await, "OPENED");
    issue_online(&g, CASHIER_B, SELL, "sell-2", CASH_SALE).await;
    issue_online(&g, CASHIER_B, Z, "z-2", NO_GOODS).await;
    assert_eq!(row_state(pool, second).await, "CLOSED");
    assert_clean(pool).await;
}

// ─── the Z that waits ────────────────────────────────────────────────────────

/// Any other mode than `OFFLINE`: the Z waits, `ONLINE` over 24 h too — that exemption is for a
/// numbered receipt. (Constructed modes; the gate asked itself — a stopped register refuses a Z
/// before it.)
#[tokio::test]
async fn on_a_register_that_is_not_offline_the_z_waits_for_the_held_sale() {
    for form in FORMS {
        let g = sells_over(form, Fate::Taken, CashCarryMode::Reset).await;
        let pool = g.app.db();
        shift_is_open_for(pool, 25).await;
        assert!(matches!(gate(&g).await, ZGate::Passed { .. }), "fixture");
        for mode in ["ONLINE", "GOING_ONLINE", "GOING_OFFLINE", "STOP_MODE"] {
            set_mode(pool, mode).await;
            the_gate_waits_for(&g, &["disputed"], &format!("{form:?} {mode}")).await;
        }
    }
}

/// A hold the tax service already answered for a person — its latest check is not ours: the Z waits
/// for the ruling. (The mark is real; the register put back `OFFLINE` is constructed: the service
/// stops it.)
#[tokio::test]
async fn a_hold_marked_for_a_person_holds_the_z() {
    for form in FORMS {
        let g = sells_over(form, Fate::NotTaken, CashCarryMode::Reset).await;
        let pool = g.app.db();
        g.tax.last_chk_down(false);
        let_the_window_pass(pool).await;
        g.tax.show_a_foreign_check();
        held_pass(&g).await;
        assert_eq!(node_mode(pool).await, "STOP_MODE", "{form:?}");
        set_mode(pool, "OFFLINE").await;
        the_gate_waits_for(&g, &["disputed"], &format!("{form:?}")).await;
    }
}

/// Another `SENDING` receipt is not that hold: it is on its way, and the Z waits for both.
/// (Constructed.)
#[tokio::test]
async fn a_receipt_on_its_way_holds_the_z() {
    let g = sells_over(Form::Online, Fate::Taken, CashCarryMode::Reset).await;
    let pool = g.app.db();
    set_document(pool, "sell-1", "state = 'SENDING', server_fiscal_no = NULL").await;
    the_gate_waits_for(&g, &["sell-1", "disputed"], "one on its way").await;
}

/// A shift's own opening held with no answer: the register does not sell over it, and no Z is made
/// over it. (A held Z: `next_shift_during_an_outage.rs`.)
#[tokio::test]
async fn over_a_held_shift_opening_no_z_is_made() {
    let g = gateway(Seam::Open).await;
    let pool = g.app.db();
    g.tax.lose_answer_in(0);
    let lost = drive(&g, CASHIER_A, OPEN, "open-1", NO_GOODS).await;
    assert_eq!(lost.status, 202, "{lost:?}");
    g.tax.last_chk_down(true);
    held_pass(&g).await;
    assert_eq!(node_mode(pool).await, "STOP_MODE", "not sold over");
    let was = ledger(pool).await;
    let asked = drive(&g, CASHIER_A, Z, "z-1", NO_GOODS).await;
    assert_ne!(asked.status, 200, "{asked:?}");
    assert_eq!(ledger(pool).await, was);
    assert!(audit_rows(pool, OVER).await.is_empty());
}
