//! A ruled session completes. The drain loses the answer of the LAST document of an offline
//! session (held `SENDING`, the register stopped, the shift NOT in manual reconciliation), and a
//! person rules it out (`NotAcceptedOffline`: the tax service does not have it). Nothing is left
//! to deliver, so the session must end as any delivered session does: its END sent, the session
//! `CLOSED`, the register `ONLINE` — the ruled-out document staying in manual reconciliation.
//! The same when later documents of the session were `CANCELLED` by the ruling, or `ABORTED`
//! before they were ever issued: nobody owes them to the tax service.
//! Before the fix the drain found an empty backlog, saw a document that is not `ACK`, and skipped
//! on every tick: `GOING_ONLINE` for good, every sale refused.
//!
//! The definite-refusal twin (the document REFUSED, the shift in manual reconciliation): the
//! ruling returns the shift too, so the register comes back the same way — or, where it cannot,
//! says by name why (the last sections).
//!
//! Real doors only: the ingress and the write path, the supervisor's drain and probe ticks, the
//! admin page's action runner, a stub tax service that checks the `<MAC>` chain by the bytes it
//! holds (`tests/drain_stop_common`). Made-up names; the ledger oracle clean after every step.

mod admin_ui_common;
mod common;
mod drain_stop_common;
mod operator_actions_common;

use drain_stop_common::*;
use prro::operator_actions::{self, ActionReport, ActionRequest, Entry};
use prro::runtime::supervisor::{
    drain_tick_for_testing, probe_tick_for_testing, HeldProbeLoopForTesting,
};
use sqlx::SqlitePool;

const SKIPPED: &str = "OFFLINE_DRAIN_SKIPPED_EMPTY_BACKLOG";
const MINUTE: std::time::Duration = std::time::Duration::from_secs(60);

/// The ledger oracle: clean.
async fn clean(pool: &SqlitePool) {
    prro::db::invariant_scan::assert_clean(pool).await;
}

/// Ten minutes of the supervisor's two loops (each ticks once a minute, in an order nothing
/// fixes), the drain's back-off passing with them.
async fn ten_minutes(g: &Gateway, probe_first: bool) {
    let fns = [FN.to_string()];
    for _ in 0..10 {
        g.app.advance_drain_backoff_for_testing(FN, MINUTE).await;
        if probe_first {
            probe_tick_for_testing(&g.app, &g.registry, &fns).await;
        }
        drain_tick_for_testing(&g.app, &g.registry, &fns).await;
        if !probe_first {
            probe_tick_for_testing(&g.app, &g.registry, &fns).await;
        }
        clean(g.app.db()).await;
    }
}

/// One action of the admin page through the service's runner.
async fn press(g: &Gateway, action: ActionRequest) -> ActionReport {
    let command = action.command();
    let result = runner(g)
        .run_in_service(action.parse().unwrap(), Entry::AdminPage)
        .await;
    let report = operator_actions::report(command, &result);
    eprintln!("TRACE {command}: {report:?}");
    report
}

/// The person's ruling on the held document — the tax service does not have it — pressed: what
/// the command line prints of it.
async fn ruled(g: &Gateway) -> ActionReport {
    ruled_as(g, "not-accepted-offline").await
}

/// …in the words of `resolution`: the session's END is issued online, so its is `not-accepted`.
async fn ruled_as(g: &Gateway, resolution: &str) -> ActionReport {
    let_the_window_pass(g.app.db()).await;
    press(
        g,
        ActionRequest::ResolveOperatorPending {
            fiscal_number: FN.into(),
            reservation_id: pending_reservation_hex(g.app.db()).await,
            resolution: resolution.into(),
            accepted_fiscal_number: None,
            mac_seed: None,
        },
    )
    .await
}

/// The ruling taken: the register `GOING_ONLINE`.
async fn rule_not_accepted(g: &Gateway) -> ActionReport {
    let report = ruled(g).await;
    assert_eq!(report.exit_code, 0, "{report:?}");
    assert_eq!(node_mode(g.app.db()).await, "GOING_ONLINE", "ruled");
    clean(g.app.db()).await;
    report
}

/// A shift opened online, the link lost, `sales` offline sales `offline-sell-1…`; the link back.
async fn backlog(g: &Gateway, sales: usize) {
    g.tax.check_the_chain();
    issue_online(g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
    go_offline(g, 10).await;
    for i in 1..=sales {
        let idem = format!("offline-sell-{i}");
        issue(g, CASHIER_A, "SELL", &idem, CASH_SALE).await;
    }
    link_back(g).await;
}

/// The backlog of `sales`, and the drain's send number `ahead` (0 = the session's BEGIN) lost on
/// its way: the register stopped, the shift not in manual reconciliation.
async fn lost_send(g: &Gateway, ahead: usize) {
    let shift = row_state(g.app.db(), current(g.app.db()).await).await;
    g.tax.drop_send_in(ahead);
    stop(g).await;
    assert_eq!(
        row_state(g.app.db(), current(g.app.db()).await).await,
        shift,
        "fixture: a lost answer does not move the shift"
    );
    clean(g.app.db()).await;
}

/// `(previous_hash, chain_superseded_at)` of the document of request `idem`.
async fn chain_of(pool: &SqlitePool, idem: &str) -> (Option<Vec<u8>>, Option<String>) {
    sqlx::query_as(
        "SELECT fd.previous_hash, fd.chain_superseded_at FROM fiscal_documents fd \
         JOIN ingress_inbox i ON i.request_id = fd.request_id \
         WHERE i.idempotency_key = ? AND fd.fiscal_number = ?",
    )
    .bind(idem)
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// `(state, previous_hash, server_fiscal_no)` of every session END of the register.
async fn ends(pool: &SqlitePool) -> Vec<(String, Option<Vec<u8>>, Option<String>)> {
    sqlx::query_as(
        "SELECT state, previous_hash, server_fiscal_no FROM fiscal_documents \
         WHERE fiscal_number = ? AND doc_type = 'OFFLINE_SESSION_END' ORDER BY lnd",
    )
    .bind(FN)
    .fetch_all(pool)
    .await
    .unwrap()
}

fn lower_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// What the register looks like, for the log.
async fn describe(g: &Gateway, when: &str) {
    let pool = g.app.db();
    eprintln!(
        "TRACE {when}: mode {} session {:?} shift {} skips {} ends {:?} accepted {:?}",
        node_mode(pool).await,
        session_states(pool).await,
        projection(pool).await.0,
        audit_rows(pool, SKIPPED).await.len(),
        ends(pool).await.iter().map(|e| &e.0).collect::<Vec<_>>(),
        g.tax.accepted(),
    );
}

/// The cached role of cashier A: senior.
async fn a_is_senior(g: &Gateway) {
    use prro::db::repositories::cashier_roles::{replace_for_register, CashierRole};
    replace_for_register(
        g.app.db(),
        FN,
        &[CashierRole {
            fiscal_number: FN.into(),
            cashier_id: CASHIER_A.into(),
            senior: true,
            dps_status: Some(1),
            matched_by: "SKI".into(),
            refreshed_at: "2026-12-09T20:00:00Z".into(),
        }],
    )
    .await
    .unwrap();
}

/// The register came back by itself after the ruling on `ruled`: `ONLINE`, the session `CLOSED`,
/// the ruled-out document still in manual reconciliation, one END — chained on the seed the
/// ruling rewound to, which is the content hash of the last check the tax service holds, and
/// taken by it by those bytes.
async fn back_online(g: &Gateway, ruled: &str) {
    let pool = g.app.db();
    describe(g, "after ten minutes").await;
    assert_eq!(node_mode(pool).await, "ONLINE", "the register is back");
    assert_eq!(session_states(pool).await, vec!["CLOSED"]);
    assert_eq!(doc_state(pool, ruled).await, RMR, "still a person's");
    let (rewound_to, superseded) = chain_of(pool, ruled).await;
    assert!(superseded.is_some(), "ruled out");

    let ends = ends(pool).await;
    assert_eq!(ends.len(), 1, "one END: {ends:?}");
    let (state, previous, number) = &ends[0];
    assert_eq!(state, "ACK");
    assert_eq!(previous, &rewound_to, "chained on the ruled-out's own link");
    let accepted = g.tax.accepted();
    assert_eq!(
        number.as_ref(),
        accepted.last(),
        "the last check the tax service took"
    );
    let envelopes = g.tax.envelopes.lock().unwrap().clone();
    let end = envelopes.last().unwrap();
    assert!(end.id_offline.is_empty(), "an online document");
    let content = prro_crypto::cms::signed_data::extract_econtent(&end.check_sign).unwrap();
    assert_eq!(mac_of(&content), lower_hex(rewound_to.as_ref().unwrap()));
    let finalized = audit_rows(pool, "OFFLINE_DRAIN_RECOVERED_FINALIZE").await;
    assert_eq!(finalized.len(), 1, "{finalized:?}");
    assert_eq!(finalized[0].1["entry_reason"], "ruled_out_document");
    clean(pool).await;
}

/// …and it works: a sale online and the shift's Z are accepted.
async fn back_online_and_working(g: &Gateway, ruled: &str) {
    let pool = g.app.db();
    back_online(g, ruled).await;
    assert_eq!(projection(pool).await.0, "OPENED");
    issue_online(g, CASHIER_A, "SELL", "online-after", CASH_SALE).await;
    clean(pool).await;
    issue_online(g, CASHIER_A, "Z_REPORT", "online-z", NO_GOODS).await;
    assert_eq!(projection(pool).await.0, "CLOSED");
    g.tax.assert_nothing_registered_twice();
    clean(pool).await;
}

// ─── the ruled session completes ────────────────────────────────────────────

/// R1. Three sales; the answer of the last one is lost, everything before it `ACK`; ruled out.
/// In either order of the supervisor's ticks the register comes back by itself.
#[tokio::test]
async fn r1_the_last_sale_ruled_out_after_accepted_ones_the_register_comes_back() {
    for probe_first in [false, true] {
        let g = gateway(Seam::Closed).await;
        let pool = g.app.db();
        backlog(&g, 3).await;
        lost_send(&g, 3).await;
        for i in 1..=2 {
            let idem = format!("offline-sell-{i}");
            assert_eq!(doc_state(pool, &idem).await, "ACK", "fixture");
        }
        rule_not_accepted(&g).await;
        ten_minutes(&g, probe_first).await;
        back_online_and_working(&g, "offline-sell-3").await;
    }
}

/// R2. The only sale of the session is ruled out: the tax service has the session's BEGIN alone,
/// so the END still tells it that the session is over.
#[tokio::test]
async fn r2_the_only_sale_ruled_out_the_register_comes_back() {
    for probe_first in [false, true] {
        let g = gateway(Seam::Closed).await;
        backlog(&g, 1).await;
        lost_send(&g, 1).await;
        rule_not_accepted(&g).await;
        ten_minutes(&g, probe_first).await;
        back_online_and_working(&g, "offline-sell-1").await;
    }
}

/// R3. The drain had been interrupted over the hold (the session `OPEN` again) and nothing was
/// sold meanwhile; ruled out: the session goes through `DRAINING` and is closed the same way.
#[tokio::test]
async fn r3_an_interrupted_session_ruled_out_comes_back() {
    for probe_first in [false, true] {
        let g = gateway(Seam::Closed).await;
        let pool = g.app.db();
        backlog(&g, 2).await;
        lost_send(&g, 2).await;
        g.tax.last_chk_down(true);
        HeldProbeLoopForTesting::default()
            .tick(&g.app, &g.registry, &[FN.to_string()])
            .await;
        assert_eq!(node_mode(pool).await, "OFFLINE", "fixture: interrupted");
        assert_eq!(session_states(pool).await, vec!["OPEN"], "fixture");
        g.tax.last_chk_down(false);
        rule_not_accepted(&g).await;
        assert_eq!(session_states(pool).await, vec!["OPEN"], "still OPEN");
        ten_minutes(&g, probe_first).await;
        back_online_and_working(&g, "offline-sell-2").await;
        assert_eq!(
            audit_rows(pool, "OFFLINE_SESSION_DRAIN_STARTED")
                .await
                .len(),
            2,
            "the drain's start, and the one after the interrupt"
        );
    }
}

/// R4. A restart between the ruling and the drain's next tick: the start (the seed's
/// reconstruction from the ledger, the check of the chain tip) keeps the rewound seed, and the
/// end state is the same.
#[tokio::test]
async fn r4_a_restart_between_the_ruling_and_the_finalize_ends_the_same() {
    let g = gateway(Seam::Closed).await;
    backlog(&g, 3).await;
    lost_send(&g, 3).await;
    rule_not_accepted(&g).await;
    let g = g.restart().await;
    describe(&g, "after the restart").await;
    clean(g.app.db()).await;
    ten_minutes(&g, false).await;
    back_online_and_working(&g, "offline-sell-3").await;
}

/// R5. The shift's own offline Z ruled out: the ruling took the shift back to its state before
/// the Z, so the finalize leaves a shift `OPENED` — not closed without a Z — and the Z is made
/// again online.
#[tokio::test]
async fn r5_a_ruled_out_z_leaves_the_shift_open_and_the_register_comes_back() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    g.tax.check_the_chain();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
    go_offline(&g, 10).await;
    issue(&g, CASHIER_A, "SELL", "offline-sell-1", CASH_SALE).await;
    issue(&g, CASHIER_A, "Z_REPORT", "offline-z", NO_GOODS).await;
    assert_eq!(projection(pool).await.0, CLPD, "fixture");
    link_back(&g).await;
    lost_send(&g, 2).await;
    rule_not_accepted(&g).await;
    ten_minutes(&g, false).await;
    back_online_and_working(&g, "offline-z").await;
}

/// R6. The shift's own offline opening ruled out: the ruling closed the shift, so the finalize
/// has no shift to move; the register comes back with no open shift and opens one online.
#[tokio::test]
async fn r6_a_ruled_out_shift_opening_the_register_comes_back_without_a_shift() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    g.tax.check_the_chain();
    // An earlier shift: the register's chain has begun.
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "first-open", NO_GOODS).await;
    issue_online(&g, CASHIER_A, "Z_REPORT", "first-z", NO_GOODS).await;
    go_offline(&g, 10).await;
    issue(&g, CASHIER_A, "SHIFT_OPEN", "offline-open", NO_GOODS).await;
    link_back(&g).await;
    lost_send(&g, 1).await;
    rule_not_accepted(&g).await;
    eprintln!(
        "TRACE after the ruling: projection {:?} shifts {:?}",
        projection(pool).await,
        shift_rows(pool).await
    );
    ten_minutes(&g, false).await;
    back_online(&g, "offline-open").await;
    assert_eq!(projection(pool).await.0, "CLOSED", "no shift was opened");
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
    issue_online(&g, CASHIER_A, "SELL", "online-after", CASH_SALE).await;
    issue_online(&g, CASHIER_A, "Z_REPORT", "online-z", NO_GOODS).await;
    g.tax.assert_nothing_registered_twice();
    clean(pool).await;
}

/// R6. …and its completion row says whose decision closed the shift: a ruled-out document — not a
/// session with no shift to confirm (`shift_to_confirm`, R12–R17), though it too has its END taken.
#[tokio::test]
async fn r6_the_completion_row_of_a_ruled_out_opening_does_not_say_there_was_no_shift() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    g.tax.check_the_chain();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "first-open", NO_GOODS).await;
    issue_online(&g, CASHIER_A, "Z_REPORT", "first-z", NO_GOODS).await;
    go_offline(&g, 10).await;
    issue(&g, CASHIER_A, "SHIFT_OPEN", "offline-open", NO_GOODS).await;
    link_back(&g).await;
    lost_send(&g, 1).await;
    rule_not_accepted(&g).await;
    ten_minutes(&g, false).await;
    back_online(&g, "offline-open").await;
    let row = audit_rows(pool, "OFFLINE_DRAIN_RECOVERED_FINALIZE")
        .await
        .remove(0)
        .1;
    assert!(row.get("shift_to_confirm").is_none(), "{row}");
}

/// The session was closed here and nothing of it was sent: no END, no send at all; `CLOSED` with
/// its own end mark (`closed_at`, no `aborted_at`), so the month counts its own length and not the
/// time since; the register `ONLINE`, a sale and the shift's Z accepted.
async fn closed_without_an_end(g: &Gateway, sends_before: usize) {
    use prro::services::time_budget::{compute_budgets_for_fn, FixedClock};
    let pool = g.app.db();
    describe(g, "after ten minutes").await;
    assert_eq!(node_mode(pool).await, "ONLINE");
    assert_eq!(session_states(pool).await, vec!["CLOSED"]);
    assert!(ends(pool).await.is_empty(), "no END");
    assert_eq!(g.tax.sends(), sends_before, "nothing sent");
    let (closed_at, aborted_at): (Option<String>, Option<String>) =
        sqlx::query_as("SELECT closed_at, aborted_at FROM offline_sessions")
            .fetch_one(pool)
            .await
            .unwrap();
    assert!(closed_at.is_some() && aborted_at.is_none());
    let now = chrono::Utc::now();
    let an_hour_later = FixedClock::new(now + chrono::Duration::hours(1));
    let month = compute_budgets_for_fn(pool, &an_hour_later, FN)
        .await
        .unwrap()
        .month_seconds
        .unwrap();
    assert!(month < 600, "its own length, not the hour since: {month} s");
    let next_months = FixedClock::new(now + chrono::Duration::days(40));
    assert_eq!(
        compute_budgets_for_fn(pool, &next_months, FN)
            .await
            .unwrap()
            .month_seconds,
        Some(0)
    );
    clean(pool).await;
    issue_online(g, CASHIER_A, "SELL", "online-after", CASH_SALE).await;
    issue_online(g, CASHIER_A, "Z_REPORT", "online-z", NO_GOODS).await;
    g.tax.assert_nothing_registered_twice();
    clean(pool).await;
}

/// R7. The session's BEGIN itself ruled out, the sales behind it `CANCELLED` by the ruling: the
/// tax service never learned of the session, so no END is sent — it is closed here and the
/// register comes back.
#[tokio::test]
async fn r7_a_ruled_out_begin_alone_closes_without_an_end() {
    for probe_first in [false, true] {
        let g = gateway(Seam::Closed).await;
        let pool = g.app.db();
        backlog(&g, 2).await;
        lost_send(&g, 0).await;
        rule_not_accepted(&g).await;
        for sale in ["offline-sell-1", "offline-sell-2"] {
            assert_eq!(doc_state(pool, sale).await, "CANCELLED", "fixture");
        }
        let sends = g.tax.sends();
        ten_minutes(&g, probe_first).await;
        let finalized = audit_rows(pool, "OFFLINE_DRAIN_RECOVERED_FINALIZE").await;
        assert_eq!(finalized.len(), 1, "{finalized:?}");
        assert_eq!(finalized[0].1["entry_reason"], "ruled_out_document");
        closed_without_an_end(&g, sends).await;
    }
}

/// R8. An offline sale the signer refused (a tax group the register's table does not know; the
/// real path of `delivery_resume.rs`'s D5): bound to the session, `ABORTED`, never issued. The
/// sale after it is lost and ruled out, the one behind that `CANCELLED`: the session completes
/// over all three.
#[tokio::test]
async fn r8_an_aborted_sale_of_the_session_does_not_hold_the_register() {
    for probe_first in [false, true] {
        let g = gateway(Seam::Closed).await;
        let pool = g.app.db();
        g.tax.check_the_chain();
        issue_online(&g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
        go_offline(&g, 10).await;
        issue(&g, CASHIER_A, "SELL", "offline-sell-1", CASH_SALE).await;
        let unknown_group = CASH_SALE.replace("\"tax_group_1\":1", "\"tax_group_1\":99");
        let refused = drive(&g, CASHIER_A, "SELL", "offline-sell-bad", &unknown_group).await;
        assert_ne!(refused.status, 200, "fixture: {refused:?}");
        issue(&g, CASHIER_A, "SELL", "offline-sell-3", CASH_SALE).await;
        issue(&g, CASHIER_A, "SELL", "offline-sell-4", CASH_SALE).await;
        assert_eq!(doc_state(pool, "offline-sell-bad").await, "ABORTED");
        assert!(in_the_session(pool, "offline-sell-bad").await, "fixture");
        link_back(&g).await;
        lost_send(&g, 2).await; // the BEGIN, sale 1, sale 3 ← lost
        rule_not_accepted(&g).await;
        assert_eq!(doc_state(pool, "offline-sell-1").await, "ACK", "fixture");
        assert_eq!(doc_state(pool, "offline-sell-4").await, "CANCELLED");
        ten_minutes(&g, probe_first).await;
        back_online_and_working(&g, "offline-sell-3").await;
        assert_eq!(doc_state(pool, "offline-sell-bad").await, "ABORTED");
    }
}

/// R9. The key fails at every offline sale: both attempts at the session's BEGIN are `ABORTED`
/// (bound to the session), the sales refused. Nothing was issued; the link back, the session is
/// closed here as one without documents is, no END. (With a working key the second attempt is
/// issued: `internal_request_keys.rs`.)
#[tokio::test]
async fn r9_a_session_whose_begin_was_aborted_closes_without_an_end() {
    for probe_first in [false, true] {
        let mut g = gateway(Seam::Closed).await;
        g.tax.check_the_chain();
        issue_online(&g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
        go_offline(&g, 10).await;
        let working = g.wp.clone();
        g.wp = broken_key::write_path(&g).await;
        let refused = drive(&g, CASHIER_A, "SELL", "offline-sell-1", CASH_SALE).await;
        assert_eq!(refused.code, "OFFLINE_SESSION_BEGIN_PENDING", "{refused:?}");
        let refused = drive(&g, CASHIER_A, "SELL", "offline-sell-2", CASH_SALE).await;
        assert_eq!(refused.code, "OFFLINE_SESSION_BEGIN_PENDING", "{refused:?}");
        g.wp = working;
        let pool = g.app.db();
        let of_the_session: Vec<(String, String)> = sqlx::query_as(
            "SELECT doc_type, state FROM fiscal_documents WHERE offline_session_id IS NOT NULL",
        )
        .fetch_all(pool)
        .await
        .unwrap();
        assert_eq!(
            of_the_session,
            vec![("OFFLINE_SESSION_BEGIN".into(), "ABORTED".into()); 2],
            "fixture"
        );
        clean(pool).await;
        link_back(&g).await;
        let sends = g.tax.sends();
        ten_minutes(&g, probe_first).await;
        let closed = audit_rows(pool, "OFFLINE_DRAIN_EMPTY_SESSION_CLOSED").await;
        assert_eq!(closed.len(), 1, "{closed:?}");
        closed_without_an_end(&g, sends).await;
    }
}

/// R10. The drain interrupted over the hold, a sale made meanwhile (it chains behind the held
/// one), then the held one ruled out: both sales behind it `CANCELLED`, the session — `OPEN` —
/// completes.
#[tokio::test]
async fn r10_an_interrupted_session_with_a_sale_made_meanwhile_comes_back() {
    for probe_first in [false, true] {
        let g = gateway(Seam::Closed).await;
        let pool = g.app.db();
        backlog(&g, 3).await;
        lost_send(&g, 2).await;
        g.tax.last_chk_down(true);
        HeldProbeLoopForTesting::default()
            .tick(&g.app, &g.registry, &[FN.to_string()])
            .await;
        assert_eq!(node_mode(pool).await, "OFFLINE", "fixture: interrupted");
        issue(&g, CASHIER_A, "SELL", "offline-sell-4", CASH_SALE).await;
        g.tax.last_chk_down(false);
        rule_not_accepted(&g).await;
        assert_eq!(session_states(pool).await, vec!["OPEN"], "still OPEN");
        for sale in ["offline-sell-3", "offline-sell-4"] {
            assert_eq!(doc_state(pool, sale).await, "CANCELLED");
        }
        ten_minutes(&g, probe_first).await;
        back_online_and_working(&g, "offline-sell-2").await;
    }
}

/// R11. No ruling: a session with an `ABORTED` sale, everything else `ACK`, and the process dead
/// before the finalize (CRAFTED on the finished session, as `backlog_drain_finalize.rs` sets this
/// window): the crash-recovery finalize closes it over the aborted row.
#[tokio::test]
async fn r11_the_crash_window_over_an_aborted_sale_is_recovered() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    g.tax.check_the_chain();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
    go_offline(&g, 10).await;
    issue(&g, CASHIER_A, "SELL", "offline-sell-1", CASH_SALE).await;
    let unknown_group = CASH_SALE.replace("\"tax_group_1\":1", "\"tax_group_1\":99");
    drive(&g, CASHIER_A, "SELL", "offline-sell-bad", &unknown_group).await;
    assert_eq!(doc_state(pool, "offline-sell-bad").await, "ABORTED");
    link_back(&g).await;
    assert!(tick(&g).await.2, "fixture: delivered");
    for sql in [
        "UPDATE offline_sessions SET state = 'DRAINING', closed_at = NULL",
        "UPDATE node_state SET mode = 'GOING_ONLINE'",
    ] {
        sqlx::query(sql).execute(pool).await.unwrap();
    }
    let sends = g.tax.sends();
    ten_minutes(&g, false).await;
    assert_eq!(node_mode(pool).await, "ONLINE");
    assert_eq!(session_states(pool).await, vec!["CLOSED"]);
    assert_eq!(g.tax.sends(), sends, "the END is there already");
    let finalized = audit_rows(pool, "OFFLINE_DRAIN_RECOVERED_FINALIZE").await;
    assert_eq!(finalized.len(), 1, "{finalized:?}");
    assert_eq!(finalized[0].1["entry_reason"], "crash_recovery");
}

// ─── a session of a BEGIN alone, between two shifts ─────────────────────────

/// The shift opening of request `idem` through the ingress and the write path `wp`; the HTTP
/// status of its answer.
async fn ask_to_open(
    g: &Gateway,
    wp: &dyn prro::runtime::ingress::seam::WritePathEntry,
    cashier: Option<&str>,
    idem: &str,
) -> u16 {
    use prro::db::models::enums::Protocol;
    use prro::db::models::ids::DriverId;
    use prro::runtime::ingress::dto::CanonicalCommand;
    use prro::runtime::ingress::handler::handle_command;
    let cashier = cashier.map_or("null".to_string(), |c| format!("\"{c}\""));
    let body = format!(
        r#"{{"schema_version":"1.0","fiscal_number":"{FN}","command_type":"SHIFT_OPEN","idempotency_key":"{idem}","cashier_id":{cashier},"department":null,"return_check_number":null,"payload":{NO_GOODS}}}"#
    );
    let command: CanonicalCommand = serde_json::from_str(&body).unwrap();
    handle_command(
        &command,
        FN,
        DriverId::new("drv-test").unwrap(),
        Protocol::Rest,
        g.app.db(),
        g.app.db_secure(),
        wp,
    )
    .await
    .http_status
}

/// `(doc_type, state)` of every document of the register's offline session(s), oldest first.
async fn of_the_session(pool: &SqlitePool) -> Vec<(String, String)> {
    sqlx::query_as(
        "SELECT doc_type, state FROM fiscal_documents WHERE offline_session_id IS NOT NULL \
         ORDER BY lnd",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

fn begin_alone(state: &str) -> Vec<(String, String)> {
    vec![("OFFLINE_SESSION_BEGIN".into(), state.into())]
}

/// Between two shifts — or with none yet (`earlier_shift` false) —, the link lost: a shift opening
/// that names no cashier. The session's BEGIN is issued for it first, the opening is then refused:
/// the shift stays `CLOSED` and the session holds its BEGIN alone.
async fn a_begin_alone(g: &Gateway, earlier_shift: bool) {
    let pool = g.app.db();
    g.tax.check_the_chain();
    if earlier_shift {
        issue_online(g, CASHIER_A, "SHIFT_OPEN", "first-open", NO_GOODS).await;
        issue_online(g, CASHIER_A, "Z_REPORT", "first-z", NO_GOODS).await;
    }
    go_offline(g, 10).await;
    assert_ne!(
        ask_to_open(g, &*g.wp, None, "open-no-cashier").await,
        200,
        "fixture: the opening is refused"
    );
    assert_eq!(
        of_the_session(pool).await,
        begin_alone("OFFLINE_LOCAL_ACK"),
        "fixture: the BEGIN alone, issued"
    );
    assert_eq!(projection(pool).await.0, "CLOSED", "fixture");
    clean(pool).await;
}

/// The register came back by itself: the BEGIN `ACK`, an END the tax service took (in
/// `end_state`), the session `CLOSED`, the register `ONLINE`, the register's `shifts` where they
/// were; nobody was called since `mark`. The one completion row, of `event`, says that no shift was
/// confirmed.
async fn completed_without_a_shift(
    g: &Gateway,
    mark: i64,
    shifts: &[&str],
    end_state: &str,
    event: &str,
    entry_reason: &str,
) {
    let pool = g.app.db();
    describe(g, "after ten minutes").await;
    assert_eq!(node_mode(pool).await, "ONLINE", "the register is back");
    assert_eq!(session_states(pool).await, vec!["CLOSED"]);
    assert_eq!(of_the_session(pool).await, begin_alone("ACK"));
    let ends = ends(pool).await;
    assert_eq!(ends.len(), 1, "one END: {ends:?}");
    assert_eq!(ends[0].0, end_state);
    assert_eq!(ends[0].2.as_ref(), g.tax.accepted().last(), "taken");
    assert_eq!(projection(pool).await.0, "CLOSED");
    let rows: Vec<String> = shift_rows(pool).await.into_iter().map(|s| s.1).collect();
    assert_eq!(rows, shifts, "no shift moved, none made");

    let mut completions = Vec::new();
    for name in [
        "OFFLINE_DRAIN_COMPLETED",
        "OFFLINE_DRAIN_RECOVERED_FINALIZE",
        "OFFLINE_DRAIN_EMPTY_SESSION_CLOSED",
    ] {
        for (_, row) in audit_rows(pool, name).await {
            completions.push((name, row));
        }
    }
    assert_eq!(completions.len(), 1, "one completion: {completions:?}");
    assert_eq!(completions[0].0, event);
    assert_eq!(completions[0].1["entry_reason"], entry_reason);
    assert_eq!(completions[0].1["shift_to_confirm"], "none");

    let critical: Vec<String> = audit_since(pool, mark)
        .await
        .into_iter()
        .filter(|(_, severity)| severity == "CRITICAL")
        .map(|(event, _)| event)
        .collect();
    assert!(critical.is_empty(), "nobody is called: {critical:?}");
    clean(pool).await;
}

/// …and it works: the next shift is opened online, sells and is closed.
async fn the_next_shift_works(g: &Gateway) {
    let pool = g.app.db();
    issue_online(g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
    assert_eq!(projection(pool).await.0, "OPENED");
    issue_online(g, CASHIER_A, "SELL", "online-after", CASH_SALE).await;
    issue_online(g, CASHIER_A, "Z_REPORT", "online-z", NO_GOODS).await;
    assert_eq!(projection(pool).await.0, "CLOSED");
    g.tax.assert_nothing_registered_twice();
    clean(pool).await;
}

/// R12. Between two shifts, offline, a shift opening refused after the session's BEGIN was issued
/// for it. The link back, the BEGIN and the END are taken and there is no shift to confirm: the
/// register comes back by itself. Before the fix the finalize took the closed shift for an error
/// on every tick: `GOING_ONLINE` for good, every sale refused.
#[tokio::test]
async fn r12_an_opening_refused_after_the_begin_the_register_comes_back() {
    for probe_first in [false, true] {
        let g = gateway(Seam::Closed).await;
        a_begin_alone(&g, true).await;
        let mark = audit_mark(g.app.db()).await;
        link_back(&g).await;
        ten_minutes(&g, probe_first).await;
        completed_without_a_shift(
            &g,
            mark,
            &["CLOSED"],
            "ACK",
            "OFFLINE_DRAIN_COMPLETED",
            "normal_eligible",
        )
        .await;
        the_next_shift_works(&g).await;
    }
}

/// R13. The same session, and the END's answer is lost: the END held, then found at the tax
/// service (`SENT`, not confirmed yet). The next tick has no backlog and an END the tax service
/// took: the session is completed over it, no shift confirmed. The same on a register that has no
/// shift yet, whose END is bound to none.
#[tokio::test]
async fn r13_the_same_session_whose_end_lost_its_answer_comes_back() {
    for earlier_shift in [true, false] {
        let g = gateway(Seam::Closed).await;
        let pool = g.app.db();
        a_begin_alone(&g, earlier_shift).await;
        let mark = audit_mark(pool).await;
        link_back(&g).await;
        g.tax.lose_answer_in(1); // the BEGIN, the END ← taken, its answer lost
        stop(&g).await;
        assert_eq!(ends(pool).await[0].0, "SENDING", "fixture: the END held");
        HeldProbeLoopForTesting::default()
            .tick(&g.app, &g.registry, &[FN.to_string()])
            .await;
        assert_eq!(ends(pool).await[0].0, "SENT", "fixture: found there");
        ten_minutes(&g, false).await;
        let shifts: &[&str] = if earlier_shift { &["CLOSED"] } else { &[] };
        completed_without_a_shift(
            &g,
            mark,
            shifts,
            "SENT",
            "OFFLINE_DRAIN_RECOVERED_FINALIZE",
            "crash_recovery",
        )
        .await;
    }
}

/// The write path as the service's binding runs it, in the caller's own task: dropped with it.
struct InThisTask<'g>(&'g Gateway);
#[async_trait::async_trait]
impl prro::runtime::ingress::seam::WritePathEntry for InThisTask<'_> {
    async fn fiscalize(
        &self,
        row: &prro::db::repositories::ingress_inbox::InboxRow,
    ) -> Result<
        prro::runtime::ingress::seam::FiscalOutcome,
        prro::runtime::ingress::seam::FiscalError,
    > {
        use prro::services::time_budget::{SystemClock, TimeBudgetGate};
        let app = &self.0.app;
        let binding = self.0.registry.get(FN).expect("the register's binding");
        let sign_ctx = binding
            .signer_for(row.signed_by_cashier_id.as_deref())
            .expect("the cashier's key");
        let gate = app.acquire_fn_gate(FN).await;
        let toggles = app.config().offline.enforcement_toggles();
        prro::services::write_path::inline::run(
            app.db(),
            app.db_secure(),
            binding.dps.as_ref(),
            sign_ctx,
            &fn_sign(),
            &gate,
            row,
            TimeBudgetGate::new(&SystemClock, toggles).with_register_keys(binding),
        )
        .await
    }
}

/// R14. The process dies between the BEGIN and the opening it was issued for: the request is
/// advanced one step at a time and dropped the moment the BEGIN is issued, nothing of the opening
/// made. The service starts again, the link comes back — and so does the register.
#[tokio::test]
async fn r14_the_process_dead_between_the_begin_and_the_opening_the_register_comes_back() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    g.tax.check_the_chain();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "first-open", NO_GOODS).await;
    issue_online(&g, CASHIER_A, "Z_REPORT", "first-z", NO_GOODS).await;
    go_offline(&g, 10).await;
    {
        let wp = InThisTask(&g);
        let mut asking = Box::pin(ask_to_open(&g, &wp, Some(CASHIER_A), "killed-open"));
        while of_the_session(pool).await != begin_alone("OFFLINE_LOCAL_ACK") {
            let step = std::future::poll_fn(|cx| {
                std::task::Poll::Ready(std::future::Future::poll(asking.as_mut(), cx))
            })
            .await;
            assert!(step.is_pending(), "fixture: died too late, {step:?}");
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
    }
    let g = g.restart().await;
    let pool = g.app.db();
    describe(&g, "after the restart").await;
    assert_eq!(
        of_the_session(pool).await,
        begin_alone("OFFLINE_LOCAL_ACK"),
        "fixture: the BEGIN alone"
    );
    assert_eq!(projection(pool).await.0, "CLOSED", "fixture");
    assert_eq!(shift_rows(pool).await.len(), 1, "fixture: no second shift");
    clean(pool).await;
    let mark = audit_mark(pool).await;
    link_back(&g).await;
    ten_minutes(&g, false).await;
    completed_without_a_shift(
        &g,
        mark,
        &["CLOSED"],
        "ACK",
        "OFFLINE_DRAIN_COMPLETED",
        "normal_eligible",
    )
    .await;
    the_next_shift_works(&g).await;
}

/// The shift the BEGIN and the END of the register's one offline session are bound to: none.
async fn boundary_bound_to_no_shift(pool: &SqlitePool) {
    let bound: Vec<(String, Option<Vec<u8>>)> = sqlx::query_as(
        "SELECT doc_type, shift_id FROM fiscal_documents \
         WHERE doc_type IN ('OFFLINE_SESSION_BEGIN', 'OFFLINE_SESSION_END') ORDER BY lnd",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(
        bound,
        vec![
            ("OFFLINE_SESSION_BEGIN".into(), None),
            ("OFFLINE_SESSION_END".into(), None)
        ]
    );
}

/// R15. The same session on a register with no shift at all (a new one). The tax service knows the
/// session by its BEGIN, so it gets the END, bound to no shift as the BEGIN is; the register comes
/// back and opens its first shift. Before the fix no END was made: the offline session stayed open
/// at the tax service, the register `GOING_ONLINE` for good.
#[tokio::test]
async fn r15_the_same_session_on_a_register_without_a_shift() {
    for probe_first in [false, true] {
        let g = gateway(Seam::Closed).await;
        let pool = g.app.db();
        a_begin_alone(&g, false).await;
        assert_eq!(projection(pool).await.1, None, "fixture: no shift");
        let mark = audit_mark(pool).await;
        link_back(&g).await;
        ten_minutes(&g, probe_first).await;
        completed_without_a_shift(
            &g,
            mark,
            &[],
            "ACK",
            "OFFLINE_DRAIN_COMPLETED",
            "normal_eligible",
        )
        .await;
        boundary_bound_to_no_shift(pool).await;
        assert!(!g.tax.holds_an_offline_session());
        the_next_shift_works(&g).await;
    }
}

/// R16. The same on a register that has worked: the tax service refused the next shift's online
/// opening, so the register was left with no current shift; then the link was lost, and the
/// opening asked for offline refused after the BEGIN.
#[tokio::test]
async fn r16_the_same_session_after_a_refused_online_opening() {
    for probe_first in [false, true] {
        let g = gateway(Seam::Closed).await;
        let pool = g.app.db();
        g.tax.check_the_chain();
        issue_online(&g, CASHIER_A, "SHIFT_OPEN", "first-open", NO_GOODS).await;
        issue_online(&g, CASHIER_A, "Z_REPORT", "first-z", NO_GOODS).await;
        g.tax.reject_send_with(0, -5);
        let refused = drive(&g, CASHIER_A, "SHIFT_OPEN", "refused-open", NO_GOODS).await;
        assert_ne!(refused.status, 200, "fixture: {refused:?}");
        assert_eq!(doc_state(pool, "refused-open").await, "REJECTED");
        assert_eq!(node_mode(pool).await, "ONLINE", "fixture");
        assert_eq!(projection(pool).await, ("CLOSED".into(), None), "fixture");

        go_offline(&g, 10).await;
        assert_ne!(ask_to_open(&g, &*g.wp, None, "open-no-cashier").await, 200);
        assert_eq!(
            of_the_session(pool).await,
            begin_alone("OFFLINE_LOCAL_ACK"),
            "fixture: the BEGIN alone, issued"
        );
        assert_eq!(projection(pool).await, ("CLOSED".into(), None), "fixture");
        clean(pool).await;

        let mark = audit_mark(pool).await;
        link_back(&g).await;
        ten_minutes(&g, probe_first).await;
        completed_without_a_shift(
            &g,
            mark,
            &["CLOSED", "ERROR"],
            "ACK",
            "OFFLINE_DRAIN_COMPLETED",
            "normal_eligible",
        )
        .await;
        boundary_bound_to_no_shift(pool).await;
        the_next_shift_works(&g).await;
    }
}

/// R17. A register without a current shift gets an END in that one case only (CRAFTED on R15's
/// session, one tick). No BEGIN is found by the session's identity (the shape of a ledger from
/// before boundary documents, and of the drain's old fixtures): no END, and the finalize refuses
/// to put the register `ONLINE` without one. The projection names an open shift, but not which:
/// no END, completed as it always was.
#[tokio::test]
async fn r17_without_a_shift_no_other_session_gets_an_end() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    a_begin_alone(&g, false).await;
    link_back(&g).await;
    let begin: Vec<u8> = sqlx::query_scalar(
        "SELECT request_id FROM fiscal_documents WHERE offline_session_id IS NOT NULL",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    for table in ["ingress_inbox", "fiscal_documents"] {
        let sql = format!("UPDATE {table} SET request_id = ? WHERE request_id = ?");
        let done = sqlx::query(&sql)
            .bind(&[0x5Au8; 16][..])
            .bind(&begin)
            .execute(pool)
            .await
            .unwrap();
        assert_eq!(done.rows_affected(), 1, "fixture: {table}");
    }
    let ran = drain_tick(&g).await;
    assert_eq!(of_the_session(pool).await, begin_alone("ACK"), "delivered");
    assert!(ends(pool).await.is_empty(), "no BEGIN: no END");
    let refused = ran.expect_err("the finalize refuses");
    assert!(
        refused.contains("unexpected shift_state CLOSED"),
        "{refused}"
    );
    assert_eq!(node_mode(pool).await, "GOING_ONLINE");
    assert_eq!(session_states(pool).await, vec!["DRAINING"]);

    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    a_begin_alone(&g, false).await;
    link_back(&g).await;
    sqlx::query("UPDATE node_state SET shift_state = 'OPENED'")
        .execute(pool)
        .await
        .unwrap();
    let ran = drain_tick(&g).await.expect("the drain tick");
    assert_eq!(of_the_session(pool).await, begin_alone("ACK"), "delivered");
    assert!(ends(pool).await.is_empty(), "no such state: no END");
    assert!(ran.finalized());
    assert_eq!(node_mode(pool).await, "ONLINE");
    assert_eq!(session_states(pool).await, vec!["CLOSED"]);
}

/// Whether the document of request `idem` is bound to an offline session.
async fn in_the_session(pool: &SqlitePool, idem: &str) -> bool {
    sqlx::query_scalar(
        "SELECT fd.offline_session_id IS NOT NULL FROM fiscal_documents fd \
         JOIN ingress_inbox i ON i.request_id = fd.request_id \
         WHERE i.idempotency_key = ? AND fd.fiscal_number = ?",
    )
    .bind(idem)
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// The register's write path with a key that signs nothing.
mod broken_key {
    use super::*;
    use prro::crypto::errors::{CryptoError, SignKind};
    use prro::crypto::provider::{
        CertDer, CryptoProvider, DstuVerifyResult, SignCmsRequest, SignedCmsBytes,
    };
    use prro::crypto::session::SigningSession;
    use prro::runtime::bindings::{BindingsRegistry, KeyLoadFailure, OperatorKeyLoader};
    use prro::runtime::ingress::inline_binding::InlineWritePath;
    use prro::runtime::ingress::seam::WritePathEntry;
    use prro::services::write_path::stage_sign::SigningContext;
    use prro::transports::dps::channel::DpsChannel;
    use std::sync::Arc;

    struct NoSignature;
    #[async_trait::async_trait]
    impl CryptoProvider for NoSignature {
        async fn sign_cms_detached(
            &self,
            _: SignCmsRequest<'_>,
        ) -> Result<SignedCmsBytes, CryptoError> {
            Err(CryptoError::CmsSign {
                reason: SignKind::BackendError,
            })
        }
        async fn verify_dstu(
            &self,
            _: &[u8],
            _: &[u8],
            _: &[u8],
        ) -> Result<DstuVerifyResult, CryptoError> {
            unreachable!("not exercised")
        }
        async fn unwrap_envelope(
            &self,
            _: &[u8],
            _: &[u8],
            _: &SigningSession,
        ) -> Result<Vec<u8>, CryptoError> {
            unreachable!("not exercised")
        }
        async fn fetch_cert_by_ski(
            &self,
            _: &[String],
            _: &[u8; 32],
            _: std::time::Duration,
        ) -> Result<CertDer, CryptoError> {
            unreachable!("not exercised")
        }
    }

    struct Loader;
    #[async_trait::async_trait]
    impl OperatorKeyLoader for Loader {
        async fn load(
            &self,
            operator_id: &str,
            _: &std::path::Path,
            _: &[u8],
        ) -> Result<SigningContext, KeyLoadFailure> {
            let mut ctx = signing_ctx_for(operator_id);
            ctx.provider = Arc::new(NoSignature);
            Ok(ctx)
        }
    }

    pub async fn write_path(g: &Gateway) -> Arc<dyn WritePathEntry> {
        let dps: Arc<dyn DpsChannel> = g.tax.clone();
        let registry = BindingsRegistry::build_from_db(g.app.db_secure(), g.app.db(), dps, &Loader)
            .await
            .expect("build_from_db");
        Arc::new(InlineWritePath::new(g.app.clone(), Arc::new(registry)))
    }
}

/// CRAFTED: `set` applied to the document of request `idem`.
async fn set_document(pool: &SqlitePool, idem: &str, set: &str) {
    sqlx::query(&format!(
        "UPDATE fiscal_documents SET {set} WHERE request_id = \
           (SELECT request_id FROM ingress_inbox WHERE idempotency_key = ? AND fiscal_number = ?)"
    ))
    .bind(idem)
    .bind(FN)
    .execute(pool)
    .await
    .unwrap();
}

// ─── what is not passed over ────────────────────────────────────────────────

/// The drain finished the session beside the shift the ruling left to a person: `ONLINE`, the
/// session `CLOSED`, one END sent and taken — none when the tax service never learned of the session
/// (`with_an_end` false) — and the shift not moved: in manual reconciliation, a sale refused.
async fn finished_beside_the_shift(g: &Gateway, ruled: &str, with_an_end: bool) {
    let pool = g.app.db();
    let sends = g.tax.sends();
    ten_minutes(g, false).await;
    if with_an_end {
        back_online(g, ruled).await;
    } else {
        describe(g, "after ten minutes").await;
        assert_eq!(node_mode(pool).await, "ONLINE");
        assert_eq!(session_states(pool).await, vec!["CLOSED"]);
        assert!(ends(pool).await.is_empty(), "no END");
    }
    assert_eq!(g.tax.sends(), sends + usize::from(with_an_end), "the END");
    left_to_a_person(g).await;
}

/// The current shift is in manual reconciliation and sells nothing; the status shows it.
async fn left_to_a_person(g: &Gateway) {
    let pool = g.app.db();
    assert_eq!(projection(pool).await.0, RMR);
    assert_eq!(row_state(pool, current(pool).await).await, RMR);
    let sale = drive(g, CASHIER_A, "SELL", "refused-sale", CASH_SALE).await;
    assert_ne!(sale.status, 200, "{sale:?}");
    let status = prro::runtime::ingress::server::build_status(pool, FN, None)
        .await
        .unwrap();
    eprintln!(
        "TRACE status: mode {} shift {} attention {:?}; a sale: {sale:?}",
        node_mode(pool).await,
        projection(pool).await.0,
        status.attention
    );
    assert!(
        status
            .attention
            .contains(&"SHIFT_REQUIRES_MANUAL_RECONCILIATION".to_string()),
        "{:?}",
        status.attention
    );
    clean(pool).await;
}

/// The senior cashier's Z releases the shift and closes it, carrying the number of the dead Z; the
/// next shift works. (Under a key of its own: a refusal given earlier stays with its key.)
async fn a_senior_z_closes_the_shift(g: &Gateway, number: i64, dead: &str) {
    let pool = g.app.db();
    a_is_senior(g).await;
    issue_online(g, CASHIER_A, "Z_REPORT", "closing-z", NO_GOODS).await;
    assert_eq!(projection(pool).await.0, "CLOSED");
    assert_eq!(node_mode(pool).await, "ONLINE");
    carried_again(g, number, dead, "closing-z").await;
    issue_online(g, CASHIER_A, "SHIFT_OPEN", "next-open", NO_GOODS).await;
    issue_online(g, CASHIER_A, "SELL", "next-sell", CASH_SALE).await;
    g.tax.assert_nothing_registered_twice();
    clean(pool).await;
}

/// N1. Two sales stood behind the ruled-out one and were `CANCELLED` by the ruling: nobody owes
/// them to the tax service, the session completes and the register comes back. (The name is from
/// when a cancelled document still held the register; tests are not renamed.)
#[tokio::test]
async fn n1_a_cancelled_document_is_not_passed_over() {
    for probe_first in [false, true] {
        let g = gateway(Seam::Closed).await;
        let pool = g.app.db();
        backlog(&g, 4).await;
        lost_send(&g, 2).await;
        rule_not_accepted(&g).await;
        for sale in ["offline-sell-3", "offline-sell-4"] {
            assert_eq!(doc_state(pool, sale).await, "CANCELLED", "fixture");
        }
        ten_minutes(&g, probe_first).await;
        back_online_and_working(&g, "offline-sell-2").await;
        for sale in ["offline-sell-3", "offline-sell-4"] {
            assert_eq!(doc_state(pool, sale).await, "CANCELLED");
        }
    }
}

/// N2. The definite-refusal twin: the last sale REFUSED (`-5`) after accepted documents, the
/// shift in manual reconciliation, ruled out: the ruling returns the shift and the register comes
/// back. (The name is from when it did not; tests are not renamed.)
#[tokio::test]
async fn n2_the_definite_refusal_twin_is_as_it_was() {
    for probe_first in [false, true] {
        let g = gateway(Seam::Closed).await;
        backlog(&g, 2).await;
        refused_send(&g, 2).await;
        rule_not_accepted(&g).await;
        ten_minutes(&g, probe_first).await;
        back_online_and_working(&g, "offline-sell-2").await;
    }
}

/// N3. The one predicate, document state by document state: the session of the BEGIN and one sale
/// (`ACK`), a ruled-out sale, and a third document whose state is put by hand. Passed over: the
/// ruled-out document and the ones never owed to the tax service (`CANCELLED`, `ABORTED`).
#[tokio::test]
async fn n3_the_predicate_passes_over_the_ruled_out_document_and_nothing_else() {
    use prro::db::models::ids::OfflineSessionId;
    use prro::db::repositories::fiscal_documents::{session_drain_completable, DrainCompletable};
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    backlog(&g, 3).await;
    lost_send(&g, 2).await;
    rule_not_accepted(&g).await;
    let session: Vec<u8> = sqlx::query_scalar("SELECT offline_session_id FROM offline_sessions")
        .fetch_one(pool)
        .await
        .unwrap();
    let session = OfflineSessionId::from_bytes(session.try_into().unwrap());
    let answer = || async { session_drain_completable(pool, session).await.unwrap() };

    let blocking = [
        "REJECTED",
        RMR, // nobody ruled on it
        "PREPARED",
        "SIGNED",
        "ENCRYPTED",
        "OFFLINE_LOCAL_ACK",
        "SENDING",
        "SENT",
        "KVT1",
        "KVT2",
        "ERROR_RETRYABLE",
    ];
    let third = |state: &'static str| async move {
        set_document(pool, "offline-sell-3", &format!("state = '{state}'")).await
    };
    for state in blocking {
        third(state).await;
        assert_eq!(answer().await, None, "{state}");
    }
    for state in ["ACK", "CANCELLED", "ABORTED"] {
        third(state).await;
        assert_eq!(answer().await, Some(DrainCompletable::RuledOut), "{state}");
    }
    // The held document in manual reconciliation, not ruled on.
    set_document(pool, "offline-sell-2", "chain_superseded_at = NULL").await;
    assert_eq!(answer().await, None);
    // No ruled-out document.
    set_document(pool, "offline-sell-2", "state = 'ACK'").await;
    for state in blocking {
        third(state).await;
        assert_eq!(answer().await, None, "{state}");
    }
    for state in ["CANCELLED", "ABORTED"] {
        third(state).await;
        assert_eq!(answer().await, Some(DrainCompletable::NeverOwed), "{state}");
    }
    third("ACK").await;
    assert_eq!(answer().await, Some(DrainCompletable::AllAcknowledged));
    // Nothing accepted, nothing ruled out: the empty-session close's.
    sqlx::query(
        "UPDATE fiscal_documents SET state = 'ABORTED' WHERE offline_session_id IS NOT NULL",
    )
    .execute(pool)
    .await
    .unwrap();
    assert_eq!(answer().await, None, "nothing of it was ever owed");
    assert_eq!(
        session_drain_completable(pool, OfflineSessionId::from_bytes([9u8; 16]))
            .await
            .unwrap(),
        None,
        "a session with no documents"
    );
}

/// N4. The shift's own Z in the cancelled tail: the ruling hands the shift to a person. The drain
/// finishes the session beside it and does not touch the shift: above all, it is not closed without
/// a Z the tax service has.
#[tokio::test]
async fn n4_the_shifts_own_z_cancelled_leaves_the_shift_to_a_person() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    sale_and_z_the_sale_lost(&g).await;
    rule_not_accepted(&g).await;
    assert_eq!(doc_state(pool, "offline-z").await, "CANCELLED");
    assert_eq!(projection(pool).await.0, RMR, "escalated with the ruling");
    finished_beside_the_shift(&g, "offline-sell-1", true).await;
}

/// N5. The same, the process dead between the ruling's commit and the escalation of the shift it
/// left without a Z (two transactions). The start leaves a `GOING_ONLINE` register to the drain,
/// so the drain escalates it: the same end as N4, no shift closed.
#[tokio::test]
async fn n5_a_ruling_whose_shift_escalation_was_lost_does_not_close_the_shift() {
    let g = gateway(Seam::Closed).await;
    sale_and_z_the_sale_lost(&g).await;
    let g = rule_and_die(g).await;
    let pool = g.app.db();
    describe(&g, "after the restart").await;
    assert_eq!(
        projection(pool).await.0,
        CLPD,
        "the start left it to the drain"
    );
    finished_beside_the_shift(&g, "offline-sell-1", true).await;
    let escalated = audit_rows(
        pool,
        "OFFLINE_DRAIN_ORPHANED_PENDING_DRAIN_SHIFT_ESCALATE_MANUAL",
    )
    .await;
    assert_eq!(escalated.len(), 1, "{escalated:?}");
    let shown = page(&g).await;
    assert!(
        shown.contains("скасовано і власний документ зміни"),
        "{shown}"
    );
}

/// A shift opened online, an offline sale and the shift's Z; the sale's send lost.
async fn sale_and_z_the_sale_lost(g: &Gateway) {
    sale_and_z(g).await;
    lost_send(g, 1).await;
}

/// A shift opened online, an offline sale and the shift's Z; the link back.
async fn sale_and_z(g: &Gateway) {
    g.tax.check_the_chain();
    issue_online(g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
    go_offline(g, 10).await;
    issue(g, CASHIER_A, "SELL", "offline-sell-1", CASH_SALE).await;
    issue(g, CASHIER_A, "Z_REPORT", "offline-z", NO_GOODS).await;
    link_back(g).await;
}

// ─── the definite-refusal twin: the register returns by itself ──────────────

/// The backlog, and the drain's send number `ahead` REFUSED with `code`: the register stopped and
/// the shift in manual reconciliation.
async fn refused_send(g: &Gateway, ahead: usize) {
    g.tax.reject_send_with(ahead, -5);
    stop(g).await;
    assert_eq!(projection(g.app.db()).await.0, RMR, "fixture");
    clean(g.app.db()).await;
}

/// The send `ahead` fails one way or the other.
async fn failed_send(g: &Gateway, ahead: usize, definite: bool) {
    if definite {
        refused_send(g, ahead).await
    } else {
        lost_send(g, ahead).await
    }
}

/// The ruling's transaction alone: the process dies before the steps after it.
async fn rule_and_die(g: Gateway) -> Gateway {
    use prro::db::repositories::delivery_reservation::OperatorResolution;
    use prro::services::reconciliation::operator_completion::complete_operator_resolution;
    let_the_window_pass(g.app.db()).await;
    let reservation: Vec<u8> = sqlx::query_scalar(
        "SELECT reservation_id FROM delivery_reservation WHERE apply_state = 'PENDING_APPLY'",
    )
    .fetch_one(g.app.db())
    .await
    .unwrap();
    let reservation = <[u8; 16]>::try_from(reservation).unwrap();
    prro::db::tx::with_immediate(g.app.db(), move |tx| {
        Box::pin(async move {
            complete_operator_resolution(tx, reservation, OperatorResolution::NotAcceptedOffline)
                .await
                .map_err(anyhow::Error::from)
        })
    })
    .await
    .unwrap();
    g.restart().await
}

/// D1. A sale refused in the middle of the session — accepted documents before it, two sales
/// behind: the ruling returns the shift at once, the sales behind are `CANCELLED`, and the
/// register comes back as after a lost answer.
#[tokio::test]
async fn d1_a_refused_sale_in_the_middle_ruled_out_the_register_comes_back() {
    for probe_first in [false, true] {
        let g = gateway(Seam::Closed).await;
        let pool = g.app.db();
        backlog(&g, 4).await;
        refused_send(&g, 2).await;
        assert_eq!(doc_state(pool, "offline-sell-1").await, "ACK", "fixture");
        rule_not_accepted(&g).await;
        assert_eq!(projection(pool).await.0, "OPENED", "back with the ruling");
        assert_eq!(audit_rows(pool, RESUMED).await.len(), 1);
        for sale in ["offline-sell-3", "offline-sell-4"] {
            assert_eq!(doc_state(pool, sale).await, "CANCELLED");
        }
        ten_minutes(&g, probe_first).await;
        back_online_and_working(&g, "offline-sell-2").await;
        assert_eq!(audit_rows(pool, RESUMED).await.len(), 1, "returned once");
    }
}

/// D2. The only sale of the session refused; and the session's BEGIN itself refused, the sales
/// behind it `CANCELLED` — then no END is sent.
#[tokio::test]
async fn d2_the_only_sale_or_the_begin_refused_the_register_comes_back() {
    for probe_first in [false, true] {
        let g = gateway(Seam::Closed).await;
        backlog(&g, 1).await;
        refused_send(&g, 1).await;
        rule_not_accepted(&g).await;
        ten_minutes(&g, probe_first).await;
        back_online_and_working(&g, "offline-sell-1").await;

        let g = gateway(Seam::Closed).await;
        backlog(&g, 2).await;
        refused_send(&g, 0).await;
        rule_not_accepted(&g).await;
        let sends = g.tax.sends();
        ten_minutes(&g, probe_first).await;
        closed_without_an_end(&g, sends).await;
    }
}

/// D3. The link lost while a refused document awaits the ruling: the drain is not interrupted over
/// a definite refusal (R3's twin), the register waits for the person; ruled, it comes back.
#[tokio::test]
async fn d3_a_refusal_is_not_interrupted_and_comes_back_once_ruled() {
    for probe_first in [false, true] {
        let g = gateway(Seam::Closed).await;
        let pool = g.app.db();
        backlog(&g, 2).await;
        refused_send(&g, 2).await;
        g.tax.last_chk_down(true);
        HeldProbeLoopForTesting::default()
            .tick(&g.app, &g.registry, &[FN.to_string()])
            .await;
        assert_eq!(node_mode(pool).await, "STOP_MODE");
        assert_eq!(session_states(pool).await, vec!["DRAINING"]);
        g.tax.last_chk_down(false);
        rule_not_accepted(&g).await;
        ten_minutes(&g, probe_first).await;
        back_online_and_working(&g, "offline-sell-2").await;
    }
}

/// The `shift_before_stop` of the register's one `OPERATOR_COMPLETION` row.
async fn taken_back_from(pool: &SqlitePool) -> serde_json::Value {
    let rows = audit_rows(pool, "OPERATOR_COMPLETION").await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    rows[0].1["shift_before_stop"].clone()
}

/// D4. The shift's own Z refused — the shift opened online, and opened offline with its opening
/// accepted just before: the ruling takes the shift back to its state before the Z, in its one
/// transaction; the register comes back with the shift open and the Z is made again.
#[tokio::test]
async fn d4_a_refused_z_ruled_out_leaves_the_shift_open_and_the_register_comes_back() {
    for opened_offline in [false, true] {
        for probe_first in [false, true] {
            let g = gateway(Seam::Closed).await;
            let pool = g.app.db();
            g.tax.check_the_chain();
            if opened_offline {
                issue_online(&g, CASHIER_A, "SHIFT_OPEN", "first-open", NO_GOODS).await;
                issue_online(&g, CASHIER_A, "Z_REPORT", "first-z", NO_GOODS).await;
                go_offline(&g, 10).await;
                issue(&g, CASHIER_A, "SHIFT_OPEN", "offline-open", NO_GOODS).await;
            } else {
                issue_online(&g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
                go_offline(&g, 10).await;
                issue(&g, CASHIER_A, "SELL", "offline-sell-1", CASH_SALE).await;
            }
            issue(&g, CASHIER_A, "Z_REPORT", "offline-z", NO_GOODS).await;
            link_back(&g).await;
            refused_send(&g, 2).await;
            rule_not_accepted(&g).await;
            assert_eq!(projection(pool).await.0, OLPD, "edge 18");
            assert_eq!(taken_back_from(pool).await, CLPD);
            let number = given_back(&g, "offline-z").await;
            open_shift_shows_no_z(&g).await;
            ten_minutes(&g, probe_first).await;
            back_online_and_working(&g, "offline-z").await;
            carried_again(&g, number, "offline-z", "online-z").await;
        }
    }
}

/// D5. The shift's own offline opening refused, a sale behind it: the ruling closes the shift,
/// in its one transaction; the register comes back with no open shift.
#[tokio::test]
async fn d5_a_refused_opening_ruled_out_the_register_comes_back_without_a_shift() {
    for probe_first in [false, true] {
        let g = gateway(Seam::Closed).await;
        let pool = g.app.db();
        g.tax.check_the_chain();
        issue_online(&g, CASHIER_A, "SHIFT_OPEN", "first-open", NO_GOODS).await;
        issue_online(&g, CASHIER_A, "Z_REPORT", "first-z", NO_GOODS).await;
        go_offline(&g, 10).await;
        issue(&g, CASHIER_A, "SHIFT_OPEN", "offline-open", NO_GOODS).await;
        issue(&g, CASHIER_A, "SELL", "offline-sell-1", CASH_SALE).await;
        link_back(&g).await;
        refused_send(&g, 1).await;
        rule_not_accepted(&g).await;
        assert_eq!(projection(pool).await.0, "CLOSED", "edge 17");
        assert_eq!(taken_back_from(pool).await, OLPD);
        assert_eq!(doc_state(pool, "offline-sell-1").await, "CANCELLED");
        ten_minutes(&g, probe_first).await;
        back_online(&g, "offline-open").await;
        assert_eq!(projection(pool).await.0, "CLOSED", "no shift was opened");
        issue_online(&g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
        issue_online(&g, CASHIER_A, "SELL", "online-after", CASH_SALE).await;
        issue_online(&g, CASHIER_A, "Z_REPORT", "online-z", NO_GOODS).await;
        g.tax.assert_nothing_registered_twice();
        clean(pool).await;
    }
}

/// D6. The process dead between the ruling's transaction and the shift's return. The start leaves
/// a `GOING_ONLINE` register to the drain; the drain's next pass returns the shift — once — and
/// the one after it completes the session.
#[tokio::test]
async fn d6_a_restart_between_the_ruling_and_the_return_is_repaired_by_the_drain() {
    for probe_first in [false, true] {
        let g = gateway(Seam::Closed).await;
        backlog(&g, 4).await;
        refused_send(&g, 2).await;
        let g = rule_and_die(g).await;
        let pool = g.app.db();
        describe(&g, "after the restart").await;
        assert_eq!(node_mode(pool).await, "GOING_ONLINE");
        assert_eq!(projection(pool).await.0, RMR, "the start left it");
        assert!(audit_rows(pool, RESUMED).await.is_empty());
        clean(pool).await;
        ten_minutes(&g, probe_first).await;
        let actors: Vec<Option<String>> =
            sqlx::query_scalar("SELECT actor FROM audit_log WHERE event_type = ?")
                .bind(RESUMED)
                .fetch_all(pool)
                .await
                .unwrap();
        assert_eq!(actors, vec![Some("system:offline-drain".to_string())]);
        back_online_and_working(&g, "offline-sell-2").await;
    }
}

/// CRAFTED: the register's shift in manual reconciliation with no Critical row about it — today
/// every writer that sends a shift there leaves one in the same transaction.
async fn escalated_without_a_row(pool: &SqlitePool, shift: prro::db::models::ids::ShiftId) {
    for sql in [
        "UPDATE shifts SET state = 'REQUIRES_MANUAL_RECONCILIATION' WHERE shift_id = ?",
        "UPDATE node_state SET shift_state = 'REQUIRES_MANUAL_RECONCILIATION' \
         WHERE current_shift_id = ?",
    ] {
        let id = shift.as_bytes().as_slice();
        let moved = sqlx::query(sql).bind(id).execute(pool).await.unwrap();
        assert_eq!(moved.rows_affected(), 1);
    }
    clean(pool).await;
}

/// The shift stays a person's: the drain's repair does nothing and says nothing, «Продовжити
/// передачу» is refused by name as any other refusal is — exit 64, one Warning row — and the page
/// says why. `resumes` — how many resumes there were before.
async fn not_returned_again(g: &Gateway, resumes: usize) {
    let pool = g.app.db();
    let shift = current(pool).await;
    let before = ledger(pool).await;
    ten_minutes(g, false).await;
    assert_eq!(projection(pool).await.0, RMR, "still a person's");
    assert_eq!(row_state(pool, shift).await, RMR);
    assert_eq!(ledger(pool).await, before, "nothing changed");
    assert_eq!(audit_rows(pool, RESUMED).await.len(), resumes);
    assert!(audit_rows(pool, REFUSED).await.is_empty(), "and quietly");

    let mark = audit_mark(pool).await;
    let resume = ActionRequest::ResumeDelivery {
        fiscal_number: FN.into(),
    };
    let report = press(g, resume).await;
    assert_eq!(report.exit_code, 64, "{report:?}");
    let said = report.stderr.join("\n");
    assert!(
        said.contains("DELIVERY_RESUME_STOP_ALREADY_RESUMED")
            && said.contains("was already resumed; the shift's present state has another cause"),
        "{said}"
    );
    assert_eq!(ledger(pool).await, before, "nothing changed");
    assert_eq!(
        audit_since(pool, mark).await,
        vec![
            (REFUSED.to_string(), "WARNING".to_string()),
            ("OPERATOR_ACTION".to_string(), "INFO".to_string()),
        ]
    );
    let shown = page(g).await;
    assert!(
        shown.contains("теперішній стан зміни має іншу причину"),
        "{shown}"
    );
}

/// D7. The ledger state is CONSTRUCTED (`escalated_without_a_row`). A stop is spent once anything
/// has returned the shift from it: after the resume that followed it, neither the drain's repair
/// nor the person's resume takes the shift out of manual reconciliation on the strength of that
/// old stop (invariant 8).
#[tokio::test]
async fn d7_a_stop_already_resumed_does_not_return_the_shift_again() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    backlog(&g, 4).await;
    refused_send(&g, 2).await;
    rule_not_accepted(&g).await;
    assert_eq!(projection(pool).await.0, "OPENED", "fixture: resumed");
    escalated_without_a_row(pool, current(pool).await).await;
    not_returned_again(&g, 1).await;
}

/// D8. The ledger state is CONSTRUCTED (`escalated_without_a_row`, the second session `DRAINING`
/// by hand). The same after a RULING returned the shift itself — its own Z refused, no resume
/// row — and the shift was closed offline again: the old stop recorded the very state the shift
/// has once more.
#[tokio::test]
async fn d8_a_stop_the_ruling_returned_the_shift_from_does_not_return_it_again() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    sale_and_z(&g).await;
    refused_send(&g, 2).await;
    rule_not_accepted(&g).await;
    assert_eq!(taken_back_from(pool).await, CLPD, "fixture: by the ruling");
    ten_minutes(&g, false).await;
    back_online(&g, "offline-z").await;
    go_offline(&g, 10).await;
    issue(&g, CASHIER_A, "SELL", "again-sell", CASH_SALE).await;
    issue(&g, CASHIER_A, "Z_REPORT", "again-z", NO_GOODS).await;
    assert_eq!(projection(pool).await.0, CLPD, "fixture");
    link_back(&g).await;
    let draining =
        sqlx::query("UPDATE offline_sessions SET state = 'DRAINING' WHERE state = 'OPEN'")
            .execute(pool)
            .await
            .unwrap();
    assert_eq!(draining.rows_affected(), 1);
    escalated_without_a_row(pool, current(pool).await).await;
    not_returned_again(&g, 0).await;
}

// ─── what does not return by itself says so ─────────────────────────────────

const OWN_DOCUMENT_CANCELLED: &str = "DELIVERY_RESUME_SHIFTS_DOCUMENT_CANCELLED";
const REFUSED: &str = "DELIVERY_RESUME_REFUSED";

/// What the maintenance page shows of the register.
async fn page(g: &Gateway) -> String {
    use admin_ui_common::{get, send, visible_text};
    let router = admin_router(g, runner(g));
    let (cookie, _csrf) = operator_actions_common::sign_in(&router).await;
    let r = send(
        &router,
        get(&format!("/kasa/{FN}/obsluhovuvannia"), Some(&cookie)),
    )
    .await;
    assert_eq!(r.status.as_u16(), 200);
    visible_text(&r.body)
}

/// The ruling said by `report` left the shift to a person because its own document `named` was
/// cancelled: named in the command's output, in the journal (one row, however many passes) and on
/// the page, each with the way out as it is NOW — the senior cashier's Z, or the gateway's own step
/// first.
async fn names_the_cancelled_document(g: &Gateway, report: &ActionReport, senior_z_closes: bool) {
    let pool = g.app.db();
    let said = report.stderr.join("\n");
    assert!(said.contains(OWN_DOCUMENT_CANCELLED), "{report:?}");
    let (in_command, on_page) = if senior_z_closes {
        (
            "a Z-report by a senior cashier releases the shift",
            "Зміну закриє Z-звіт, проведений старшим касиром",
        )
    } else {
        (
            "the gateway is finishing its delivery",
            "Служба ще завершує передачу цієї офлайн-сесії до ДПС",
        )
    };
    assert!(said.contains(in_command), "{said}");
    let shown = page(g).await;
    assert!(
        shown.contains("скасовано і власний документ зміни"),
        "{shown}"
    );
    assert!(shown.contains(on_page), "{shown}");
    let rows = audit_rows(pool, REFUSED).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].1["code"], OWN_DOCUMENT_CANCELLED);
}

/// The senior cashier's Z is refused with `code`, and the register stays where it was.
async fn senior_z_refused(g: &Gateway, code: &str) {
    a_is_senior(g).await;
    let before = ledger(g.app.db()).await;
    let z = drive(g, CASHIER_A, "Z_REPORT", "senior-z", NO_GOODS).await;
    assert!(format!("{z:?}").contains(code), "{z:?}");
    assert_eq!(ledger(g.app.db()).await, before, "nothing changed");
    clean(g.app.db()).await;
}

/// E1. The shift's own Z cancelled by the ruling on the session's BEGIN: nothing of the session
/// reached the tax service, so a senior cashier's Z releases the shift and closes it — the way
/// out the refusal names. At once, the session aborted by the release; or after the drain finished
/// the session beside the shift (no END: the tax service never learned of it).
#[tokio::test]
async fn e1_the_shifts_z_cancelled_with_nothing_delivered_a_senior_z_closes() {
    for (definite, at_once) in [(false, false), (false, true), (true, false), (true, true)] {
        let g = gateway(Seam::Closed).await;
        let pool = g.app.db();
        sale_and_z(&g).await;
        failed_send(&g, 0, definite).await;
        let report = rule_not_accepted(&g).await;
        assert_eq!(doc_state(pool, "offline-z").await, "CANCELLED");
        assert_eq!(wire_attempts(pool, "offline-z").await, 0, "never sent");
        assert_eq!(projection(pool).await.0, RMR);
        let number = given_back(&g, "offline-z").await;
        open_shift_shows_no_z(&g).await;
        if !at_once {
            finished_beside_the_shift(&g, "", false).await;
        }
        names_the_cancelled_document(&g, &report, true).await;
        a_senior_z_closes_the_shift(&g, number, "offline-z").await;
        let session = if at_once { "ABORTED" } else { "CLOSED" };
        assert_eq!(session_states(pool).await, vec![session]);
    }
}

// ─── the Z number of a ruled-out Z (migration 057) ──────────────────────────

const GAP: &str = "RULED_OUT_Z_NUMBER_LEFT_AS_GAP";

async fn z_number(pool: &SqlitePool, idem: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT fd.z_report_number FROM fiscal_documents fd \
         JOIN ingress_inbox i ON i.request_id = fd.request_id \
         WHERE i.idempotency_key = ? AND fd.fiscal_number = ?",
    )
    .bind(idem)
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// The id of `idem`'s document, as the journal writes it.
async fn id_hex(pool: &SqlitePool, idem: &str) -> String {
    sqlx::query_scalar(
        "SELECT lower(hex(fd.document_id)) FROM fiscal_documents fd \
         JOIN ingress_inbox i ON i.request_id = fd.request_id \
         WHERE i.idempotency_key = ? AND fd.fiscal_number = ?",
    )
    .bind(idem)
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// The register's counter: the number the next Z takes.
async fn next_z(pool: &SqlitePool) -> i64 {
    sqlx::query_scalar("SELECT next_z_report_number FROM node_state WHERE fiscal_number = ?")
        .bind(FN)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// The ruling gave the number of the dead Z `dead` back: the counter stands on it, the ruling's
/// one row says so, no gap is reported, the document keeps it as its record. Returns it.
async fn given_back(g: &Gateway, dead: &str) -> i64 {
    let pool = g.app.db();
    let number = z_number(pool, dead).await;
    assert_eq!(next_z(pool).await, number, "given back to the counter");
    let rows = audit_rows(pool, "OPERATOR_COMPLETION").await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(
        rows[0].1["z_numbers_given_back"],
        serde_json::json!([{"document_id": id_hex(pool, dead).await, "z_report_number": number}]),
        "the record that outlives the document's column"
    );
    assert!(audit_rows(pool, GAP).await.is_empty());
    number
}

/// The Z `live` carries `number`, which the dead Z `dead` keeps as its record: the register's
/// numbering has no gap, and every reader of the numbers takes the live one.
async fn carried_again(g: &Gateway, number: i64, dead: &str, live: &str) {
    use prro::db::repositories::register_views;
    use prro::services::{period_report::period_report, print_view};
    let pool = g.app.db();
    assert_eq!(z_number(pool, live).await, number, "no gap");
    assert_eq!(z_number(pool, dead).await, number, "its record");
    assert_eq!(next_z(pool).await, number + 1);
    let live_number = server_number(pool, live).await.unwrap();

    // The shift's page and the shifts list.
    let shift = current(pool).await;
    let shown = register_views::shift(pool, FN, shift.as_bytes())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(shown.z_report_number, Some(number));
    let live_time: String =
        sqlx::query_scalar("SELECT business_ts FROM fiscal_documents WHERE server_fiscal_no = ?")
            .bind(&live_number)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(shown.closed_at.as_deref(), Some(live_time.as_str()));
    // The period report.
    let today = chrono::Utc::now().date_naive();
    let report = period_report(
        pool,
        FN,
        today - chrono::Duration::days(30),
        today + chrono::Duration::days(30),
    )
    .await
    .unwrap();
    let numbers: Vec<i64> = report
        .z_reports
        .iter()
        .map(|z| z.z_report_number.unwrap())
        .collect();
    assert_eq!(numbers, (1..=number).collect::<Vec<_>>(), "each once");
    let last = report.z_reports.last().unwrap();
    assert_eq!(last.fiscal_number_of_document.as_ref(), Some(&live_number));
    // The print route's "last Z".
    let printed =
        print_view::document_view(pool, g.app.db_secure(), FN, &print_view::Selector::LastZ)
            .await
            .unwrap();
    assert!(format!("{printed:?}").contains(&live_number), "{printed:?}");
}

/// The register's shift has only a dead Z: its page shows neither a Z number nor a closing time.
async fn open_shift_shows_no_z(g: &Gateway) {
    let pool = g.app.db();
    let shift = current(pool).await;
    let shown = prro::db::repositories::register_views::shift(pool, FN, shift.as_bytes())
        .await
        .unwrap()
        .unwrap();
    assert_eq!((shown.z_report_number, shown.closed_at), (None, None));
}

/// F1. A ruled-out Z stays ruled out, before and after its number is carried again: an `accepted`
/// ruling on it is refused, «Передати ще раз» finds nothing to send, the resolver passes it by.
#[tokio::test]
async fn f1_a_ruled_out_z_can_not_be_issued_any_more() {
    for definite in [false, true] {
        let g = gateway(Seam::Closed).await;
        let pool = g.app.db();
        sale_and_z(&g).await;
        failed_send(&g, 2, definite).await;
        let reservation = pending_reservation_hex(pool).await;
        rule_not_accepted(&g).await;
        let number = given_back(&g, "offline-z").await;
        nothing_issues_it(&g, &reservation).await;
        ten_minutes(&g, false).await;
        back_online_and_working(&g, "offline-z").await;
        carried_again(&g, number, "offline-z", "online-z").await;
        nothing_issues_it(&g, &reservation).await;
        clean(pool).await;
    }
}

/// Every door that could make the held document of `reservation` issued: nothing changes.
async fn nothing_issues_it(g: &Gateway, reservation: &str) {
    let pool = g.app.db();
    let before = ledger(pool).await;
    let sends = g.tax.sends();
    let accepted = press(
        g,
        ActionRequest::ResolveOperatorPending {
            fiscal_number: FN.into(),
            reservation_id: reservation.into(),
            resolution: "accepted".into(),
            accepted_fiscal_number: Some(g.tax.accepted().last().unwrap().clone()),
            mac_seed: None,
        },
    )
    .await;
    assert_ne!(accepted.exit_code, 0, "{accepted:?}");
    let again = press(
        g,
        ActionRequest::RetryDelivery {
            fiscal_number: FN.into(),
        },
    )
    .await;
    assert_eq!(again.exit_code, 64, "{again:?}");
    press(
        g,
        ActionRequest::CheckHeld {
            fiscal_number: FN.into(),
        },
    )
    .await;
    HeldProbeLoopForTesting::default()
        .tick(&g.app, &g.registry, &[FN.to_string()])
        .await;
    assert_eq!(ledger(pool).await, before, "nothing changed");
    assert_eq!(g.tax.sends(), sends, "nothing sent");
    assert_eq!(doc_state(pool, "offline-z").await, RMR);
}

/// F2. The counter is not right after the ruled-out Z's number (raised, as `adopt-register
/// --next-z-number` raises it; CRAFTED): nothing moves, nothing is renumbered, one row names the
/// gap.
#[tokio::test]
async fn f2_a_number_that_can_not_be_given_back_is_named_as_a_gap() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    sale_and_z(&g).await;
    lost_send(&g, 2).await;
    let number = z_number(pool, "offline-z").await;
    set_next_z(pool, number + 2).await;
    rule_not_accepted(&g).await;
    assert_eq!(next_z(pool).await, number + 2, "not moved");
    assert_eq!(z_number(pool, "offline-z").await, number);
    let gaps: Vec<(String, String)> =
        sqlx::query_as("SELECT severity, event_payload_json FROM audit_log WHERE event_type = ?")
            .bind(GAP)
            .fetch_all(pool)
            .await
            .unwrap();
    assert_eq!(gaps.len(), 1, "{gaps:?}");
    assert_eq!(gaps[0].0, "WARNING");
    let named: serde_json::Value = serde_json::from_str(&gaps[0].1).unwrap();
    assert_eq!(named["z_report_number"], number);
    let ruling = &audit_rows(pool, "OPERATOR_COMPLETION").await[0].1;
    assert!(ruling.get("z_numbers_given_back").is_none(), "{ruling}");
    ten_minutes(&g, false).await;
    back_online_and_working(&g, "offline-z").await;
    assert_eq!(z_number(pool, "online-z").await, number + 2);
}

/// F3. One ruling takes two numbered documents out of the chain (CRAFTED: today one offline
/// session holds at most one Z a ruling can cancel, so the sale before it is given the lower
/// number): both numbers go back, the highest first — in ledger order the guard would refuse the
/// lower one.
#[tokio::test]
async fn f3_several_numbers_are_given_back_highest_first() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    sale_and_z(&g).await;
    lost_send(&g, 0).await;
    let number = z_number(pool, "offline-z").await;
    let higher = format!("z_report_number = {}", number + 1);
    set_document(pool, "offline-z", &higher).await;
    let lower = format!("z_report_number = {number}");
    set_document(pool, "offline-sell-1", &lower).await;
    set_next_z(pool, number + 2).await;
    rule_not_accepted(&g).await;
    assert_eq!(next_z(pool).await, number, "both given back");
    assert_eq!(
        audit_rows(pool, "OPERATOR_COMPLETION").await[0].1["z_numbers_given_back"],
        serde_json::json!([
            {"document_id": id_hex(pool, "offline-z").await, "z_report_number": number + 1},
            {"document_id": id_hex(pool, "offline-sell-1").await, "z_report_number": number},
        ])
    );
    assert!(audit_rows(pool, GAP).await.is_empty());
}

/// CRAFTED: the register's Z counter.
async fn set_next_z(pool: &SqlitePool, to: i64) {
    sqlx::query("UPDATE node_state SET next_z_report_number = ? WHERE fiscal_number = ?")
        .bind(to)
        .bind(FN)
        .execute(pool)
        .await
        .unwrap();
}

// ─── the shift's own document cancelled: finished beside it, or closed ──────

/// The held END of a session finished beside the shift: the register stopped, the shift still in
/// manual reconciliation, the END `SENDING`. The END is the session's first send after the ruling.
async fn the_end_is_held(g: &Gateway) {
    let pool = g.app.db();
    stop(g).await;
    assert_eq!(ends(pool).await[0].0, "SENDING", "fixture: the END held");
    assert_eq!(projection(pool).await.0, RMR);
    assert!(
        audit_rows(pool, DRAIN_STOP).await.is_empty(),
        "a hold is no stop"
    );
    clean(pool).await;
}

const DRAIN_STOP: &str = "OFFLINE_DRAIN_HALTED_ESCALATE_MANUAL";

/// S1. The END sent beside the shift lost its answer: a held END like any other. The resolver
/// settles it — found at the tax service, or sent again — and the senior cashier's Z closes the
/// shift.
#[tokio::test]
async fn s1_a_held_end_beside_the_shift_is_settled_by_the_resolver() {
    for taken in [true, false] {
        let g = gateway(Seam::Closed).await;
        let pool = g.app.db();
        sale_and_z_the_sale_lost(&g).await;
        rule_not_accepted(&g).await;
        let number = given_back(&g, "offline-z").await;
        if taken {
            g.tax.lose_answer_in(0);
        } else {
            g.tax.drop_send_in(0);
        }
        the_end_is_held(&g).await;
        let_the_window_pass(pool).await;
        HeldProbeLoopForTesting::default()
            .tick(&g.app, &g.registry, &[FN.to_string()])
            .await;
        ten_minutes(&g, false).await;
        describe(&g, "after the resolver").await;
        assert_eq!(node_mode(pool).await, "ONLINE", "taken {taken}");
        assert_eq!(session_states(pool).await, vec!["CLOSED"]);
        left_to_a_person(&g).await;
        a_senior_z_closes_the_shift(&g, number, "offline-z").await;
    }
}

/// S2. …«Передати ще раз» sends it again.
#[tokio::test]
async fn s2_a_held_end_beside_the_shift_is_sent_again_by_a_person() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    sale_and_z_the_sale_lost(&g).await;
    rule_not_accepted(&g).await;
    let number = given_back(&g, "offline-z").await;
    g.tax.drop_send_in(0);
    the_end_is_held(&g).await;
    let_the_window_pass(pool).await;
    let report = press(
        &g,
        ActionRequest::RetryDelivery {
            fiscal_number: FN.into(),
        },
    )
    .await;
    assert_eq!(report.exit_code, 0, "{report:?}");
    ten_minutes(&g, false).await;
    assert_eq!(node_mode(pool).await, "ONLINE");
    assert_eq!(session_states(pool).await, vec!["CLOSED"]);
    left_to_a_person(&g).await;
    a_senior_z_closes_the_shift(&g, number, "offline-z").await;
}

/// S3. …and it can only be delivered: a "not accepted" ruling on it is refused by name.
#[tokio::test]
async fn s3_a_held_end_beside_the_shift_is_not_ruled_out() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    sale_and_z_the_sale_lost(&g).await;
    rule_not_accepted(&g).await;
    g.tax.drop_send_in(0);
    the_end_is_held(&g).await;
    let before = ledger(pool).await;
    let report = ruled_as(&g, "not-accepted").await;
    assert_ne!(report.exit_code, 0, "{report:?}");
    assert!(
        report
            .stderr
            .join("\n")
            .contains("SESSION_END_ONLY_DELIVERED"),
        "{report:?}"
    );
    assert_eq!(ledger(pool).await, before, "nothing changed");
}

/// S4. The END sent beside the shift is answered with a verdict that cannot be used (`-6`: it rests
/// `SENDING`, the register stopped): a person's, as any such END. The Critical row says so — the
/// shift was in manual reconciliation already and is not moved —, and the resolver does not take it.
#[tokio::test]
async fn s4_an_end_beside_the_shift_whose_answer_needs_a_person_is_said_and_waits_for_one() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    sale_and_z_the_sale_lost(&g).await;
    rule_not_accepted(&g).await;
    g.tax.reject_send_with(0, -6);
    assert!(!drain_tick(&g).await.unwrap().finalized());
    assert_eq!(ends(pool).await[0].0, "SENDING");
    assert_eq!(node_mode(pool).await, "STOP_MODE");
    let_the_window_pass(pool).await;
    let sends = g.tax.sends();
    HeldProbeLoopForTesting::default()
        .tick(&g.app, &g.registry, &[FN.to_string()])
        .await;
    assert_eq!(node_mode(pool).await, "STOP_MODE", "not the resolver's");
    ten_minutes(&g, false).await;
    assert_eq!(g.tax.sends(), sends, "no second END");
    let report = ruled_as(&g, "not-accepted").await;
    assert_eq!(report.exit_code, 0, "{report:?}");
    ten_minutes(&g, false).await;
    assert_eq!(g.tax.sends(), sends, "no second END");
    assert_eq!(node_mode(pool).await, "GOING_ONLINE");
    assert_eq!(session_states(pool).await, vec!["DRAINING"]);
    assert_eq!(projection(pool).await.0, RMR);
    let stops = audit_rows(pool, DRAIN_STOP).await;
    assert_eq!(stops.len(), 1, "{stops:?}");
    let (entity, said) = &stops[0];
    assert_eq!(entity, &hex(current(pool).await));
    assert_eq!(said["already_in_manual_reconciliation"], true, "{said}");
    assert_eq!(said["current_shift_state"], RMR, "{said}");
    assert_eq!(said["failure_class"], "session_end_not_sent", "{said}");
    senior_z_refused(&g, "SHIFT_RELEASE_").await;
}

/// S4. …or definitely refused before it had a number (`-5`: `REJECTED`): no stop is said of the
/// shift, and the next END — a person's press, or the drain's an hour later — closes the session;
/// the shift goes on waiting for its senior cashier, whose Z closes it.
#[tokio::test]
async fn s4_a_refused_end_beside_the_shift_is_made_again_and_the_session_closes() {
    for pressed in [true, false] {
        let g = gateway(Seam::Closed).await;
        let pool = g.app.db();
        sale_and_z_the_sale_lost(&g).await;
        rule_not_accepted(&g).await;
        let number = given_back(&g, "offline-z").await;
        g.tax.reject_send_with(0, -5);
        assert!(!drain_tick(&g).await.unwrap().finalized());
        assert_eq!(ends(pool).await[0].0, "REJECTED");
        let sends = g.tax.sends();
        ten_minutes(&g, false).await;
        assert_eq!(g.tax.sends(), sends, "not yet");
        assert_eq!(node_mode(pool).await, "GOING_ONLINE");
        assert!(audit_rows(pool, DRAIN_STOP).await.is_empty());
        if pressed {
            let fiscal_number = FN.to_string();
            let report = press(&g, ActionRequest::RetryDelivery { fiscal_number }).await;
            assert_eq!(report.exit_code, 0, "{report:?}");
        } else {
            end_refused_ago(pool, 3600).await;
            ten_minutes(&g, false).await;
        }
        assert_eq!(g.tax.sends(), sends + 1, "pressed: {pressed}");
        assert_eq!(node_mode(pool).await, "ONLINE", "pressed: {pressed}");
        assert_eq!(session_states(pool).await, vec!["CLOSED"]);
        assert_eq!(projection(pool).await.0, RMR);
        a_senior_z_closes_the_shift(&g, number, "offline-z").await;
    }
}

/// S7. What the register answers while the END sent beside the shift is held: the STOP waits for the
/// tax service (the resolver settles it), the SHIFT waits for a person, and the status says both. The
/// same stop over an END that is a person's says so in the code and in the status. The senior
/// cashier's Z — the release — keeps its own refusal over either stop.
#[tokio::test]
async fn s7_the_stop_over_a_held_end_beside_the_shift_waits_for_the_tax_service() {
    for persons in [false, true] {
        let g = gateway(Seam::Closed).await;
        let pool = g.app.db();
        sale_and_z_the_sale_lost(&g).await;
        rule_not_accepted(&g).await;
        if persons {
            g.tax.reject_send_with(0, -6);
            assert!(!drain_tick(&g).await.unwrap().finalized());
        } else {
            g.tax.drop_send_in(0);
            the_end_is_held(&g).await;
        }
        assert_eq!(node_mode(pool).await, "STOP_MODE");
        assert_eq!(ends(pool).await[0].0, "SENDING");
        let (code, reason) = match persons {
            false => ("NODE_WAITS_TAX_SERVICE", "WAITS_TAX_SERVICE"),
            true => ("NODE_STOP_MODE", "NODE_STOP_MODE"),
        };
        let sale = drive(&g, CASHIER_A, "SELL", "over-the-end", CASH_SALE).await;
        assert_eq!((sale.status, sale.code.as_str()), (503, code), "{sale:?}");
        senior_z_refused(&g, "SHIFT_RELEASE_NODE_MODE").await;
        let status = prro::runtime::ingress::server::build_status(pool, FN, None)
            .await
            .expect("the status");
        let said: Vec<&str> = status
            .attention
            .iter()
            .map(String::as_str)
            .filter(|r| {
                [
                    "WAITS_TAX_SERVICE",
                    "NODE_STOP_MODE",
                    "SHIFT_REQUIRES_MANUAL_RECONCILIATION",
                ]
                .contains(r)
            })
            .collect();
        assert_eq!(said, [reason, "SHIFT_REQUIRES_MANUAL_RECONCILIATION"]);
    }
}

/// The way out a person is told of the shift whose own Z a ruling cancelled: the gateway's own step
/// comes first, or nothing the gateway knows of helps (support). Asked by «resume-delivery», which
/// is refused and changes nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Told {
    GatewayFirst,
    Support,
}

async fn told(g: &Gateway) -> Told {
    let pool = g.app.db();
    let before = ledger(pool).await;
    let fiscal_number = FN.to_string();
    let report = press(g, ActionRequest::ResumeDelivery { fiscal_number }).await;
    assert_ne!(report.exit_code, 0, "{report:?}");
    assert_eq!(ledger(pool).await, before, "nothing changed");
    let said = report.stderr.join("\n");
    assert!(said.contains(OWN_DOCUMENT_CANCELLED), "{said}");
    let first = said.contains("the gateway is finishing its delivery");
    let support = said.contains("a senior cashier's Z-report is refused now too; contact support");
    assert_ne!(first, support, "{said}");
    if first {
        Told::GatewayFirst
    } else {
        Told::Support
    }
}

/// S8. The END being made beside the shift, its signature failed on the way (it rests `PREPARED`): the
/// gateway's own step comes first, a person is told so, and the next passes take it — the session is
/// closed over that END. CRAFTED on the same ledger: the END in manual reconciliation with nobody's
/// ruling on it is a person's, and support is named.
#[tokio::test]
async fn s8_the_way_out_over_an_end_on_its_way_is_the_gateways_own_step() {
    const NOT_SIGNED: &str = "CREATE TRIGGER test_the_end_is_not_signed \
         BEFORE UPDATE ON fiscal_documents \
         WHEN NEW.doc_type = 'OFFLINE_SESSION_END' AND NEW.state = 'SIGNED' \
         BEGIN SELECT RAISE(ABORT, 'test: the END is not signed'); END";
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    sale_and_z_the_sale_lost(&g).await;
    rule_not_accepted(&g).await;
    let number = given_back(&g, "offline-z").await;
    sqlx::query(NOT_SIGNED).execute(pool).await.unwrap();
    drain_tick_for_testing(&g.app, &g.registry, &[FN.to_string()]).await;
    sqlx::query("DROP TRIGGER test_the_end_is_not_signed")
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(ends(pool).await[0].0, "PREPARED", "fixture");
    assert_eq!(node_mode(pool).await, "GOING_ONLINE", "fixture");
    assert_eq!(told(&g).await, Told::GatewayFirst);

    for (state, expected) in [
        ("REQUIRES_MANUAL_RECONCILIATION", Told::Support),
        ("PREPARED", Told::GatewayFirst),
    ] {
        sqlx::query("UPDATE fiscal_documents SET state = ? WHERE doc_type = 'OFFLINE_SESSION_END'")
            .bind(state)
            .execute(pool)
            .await
            .unwrap();
        assert_eq!(told(&g).await, expected, "an END {state}");
    }

    ten_minutes(&g, false).await;
    back_online(&g, "offline-sell-1").await;
    a_senior_z_closes_the_shift(&g, number, "offline-z").await;
}

/// S9. The END beside the shift a person ruled out (its answer could not be used) is dead: the
/// session's next END is the drain's, so its step comes first again, an hour later it is made, and
/// the senior cashier's Z closes the shift.
#[tokio::test]
async fn s9_an_end_beside_the_shift_a_person_ruled_out_is_made_again() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    sale_and_z_the_sale_lost(&g).await;
    rule_not_accepted(&g).await;
    let number = given_back(&g, "offline-z").await;
    g.tax.reject_send_with(0, -6);
    assert!(!drain_tick(&g).await.unwrap().finalized());
    let report = ruled_as(&g, "not-accepted").await;
    assert_eq!(report.exit_code, 0, "{report:?}");
    assert_eq!(ends(pool).await[0].0, RMR, "fixture: the END ruled out");
    assert_eq!(told(&g).await, Told::GatewayFirst);

    let sends = g.tax.sends();
    ten_minutes(&g, false).await;
    assert_eq!(g.tax.sends(), sends, "not yet");
    ruled_out_end_ago(pool, 3600).await;
    ten_minutes(&g, false).await;
    describe(&g, "an hour later").await;
    assert_eq!(g.tax.sends(), sends + 1, "the next END");
    assert_eq!(node_mode(pool).await, "ONLINE");
    assert_eq!(session_states(pool).await, vec!["CLOSED"]);
    a_senior_z_closes_the_shift(&g, number, "offline-z").await;
}

/// Age the ruled-out END (`end_refused_ago` ages only a refused one).
async fn ruled_out_end_ago(pool: &SqlitePool, secs: i64) {
    let trigger: String =
        sqlx::query_scalar("SELECT sql FROM sqlite_master WHERE name = 'fd_updated_at'")
            .fetch_one(pool)
            .await
            .unwrap();
    let aged = format!(
        "UPDATE fiscal_documents SET updated_at = datetime('now', '-{secs} seconds') \
         WHERE doc_type = 'OFFLINE_SESSION_END' AND chain_superseded_at IS NOT NULL"
    );
    let mut tx = pool.begin().await.unwrap();
    for sql in ["DROP TRIGGER fd_updated_at", &aged, &trigger] {
        sqlx::query(sql).execute(&mut *tx).await.unwrap();
    }
    tx.commit().await.unwrap();
}

/// S10. CRAFTED: what else can hold the senior cashier's Z is not the gateway's step, and support is
/// named: another document of the shift nobody ruled on — an online sale from before the outage —,
/// or a session that is not one the drain delivers (`OPENING`).
#[tokio::test]
async fn s10_the_way_out_names_support_where_the_gateway_has_no_step() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    g.tax.check_the_chain();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
    issue_online(&g, CASHIER_A, "SELL", "online-sell", CASH_SALE).await;
    go_offline(&g, 10).await;
    issue(&g, CASHIER_A, "SELL", "offline-sell-1", CASH_SALE).await;
    issue(&g, CASHIER_A, "Z_REPORT", "offline-z", NO_GOODS).await;
    link_back(&g).await;
    lost_send(&g, 1).await;
    rule_not_accepted(&g).await;
    assert_eq!(doc_state(pool, "offline-z").await, "CANCELLED", "fixture");
    assert_eq!(told(&g).await, Told::GatewayFirst);

    let was = doc_state(pool, "online-sell").await;
    set_document(pool, "online-sell", &format!("state = '{RMR}'")).await;
    assert_eq!(told(&g).await, Told::Support, "an undecided online sale");
    set_document(pool, "online-sell", &format!("state = '{was}'")).await;
    assert_eq!(told(&g).await, Told::GatewayFirst);

    for (state, expected) in [
        ("OPENING", Told::Support),
        ("OPEN", Told::GatewayFirst),
        ("DRAINING", Told::GatewayFirst),
    ] {
        sqlx::query("UPDATE offline_sessions SET state = ?")
            .bind(state)
            .execute(pool)
            .await
            .unwrap();
        assert_eq!(told(&g).await, expected, "a session {state}");
    }
    finished_beside_the_shift(&g, "offline-sell-1", true).await;
}

/// S11. CRAFTED: the drain sent the END beside the shift, and by its finalize the shift's own Z is no
/// longer one a ruling cancelled: the shift is not one the session is finished beside, so nothing is
/// closed over it — the pass fails, the session and the register stay — and with the Z cancelled
/// again the session is closed, over the same END.
#[tokio::test]
async fn s11_the_finalize_asks_again_whether_the_session_is_finished_beside_the_shift() {
    const NO_LONGER: &str = "CREATE TRIGGER test_the_z_is_not_a_cancelled_one \
         AFTER UPDATE ON fiscal_documents \
         WHEN NEW.doc_type = 'OFFLINE_SESSION_END' AND NEW.state = 'ACK' AND OLD.state != 'ACK' \
         BEGIN UPDATE fiscal_documents SET state = 'ABORTED' \
               WHERE doc_type = 'Z_REPORT' AND state = 'CANCELLED'; END";
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    sale_and_z_the_sale_lost(&g).await;
    rule_not_accepted(&g).await;
    let number = given_back(&g, "offline-z").await;
    sqlx::query(NO_LONGER).execute(pool).await.unwrap();
    let ran = drain_tick(&g).await;
    assert_eq!(ends(pool).await[0].0, "ACK", "fixture: the END taken");
    assert_eq!(doc_state(pool, "offline-z").await, "ABORTED", "fixture");
    let refused = ran.expect_err("the finalize over a shift in manual reconciliation");
    assert!(refused.contains("unexpected shift_state"), "{refused}");
    assert_eq!(session_states(pool).await, vec!["DRAINING"]);
    assert_eq!(node_mode(pool).await, "GOING_ONLINE");
    assert_eq!(projection(pool).await.0, RMR);

    sqlx::query("DROP TRIGGER test_the_z_is_not_a_cancelled_one")
        .execute(pool)
        .await
        .unwrap();
    set_document(pool, "offline-z", "state = 'CANCELLED'").await;
    ten_minutes(&g, false).await;
    back_online(&g, "offline-sell-1").await;
    a_senior_z_closes_the_shift(&g, number, "offline-z").await;
}

/// S12. The shift's own offline opening cancelled by the ruling on the session's BEGIN, on a register
/// that refusal had blocked (`-11`): the ruling does not lift the block, so the shift that never was
/// is not closed either — by nobody — and the register stays as it is.
#[tokio::test]
async fn s12_a_shift_never_opened_is_not_closed_on_a_blocked_register() {
    for closed in [false, true] {
        let g = gateway(Seam::Closed).await;
        let pool = g.app.db();
        opened_offline(&g, closed).await;
        g.tax.reject_send_with(0, -11);
        drain_tick(&g).await.expect("the drain tick");
        assert_eq!(node_mode(pool).await, "BLOCKED", "fixture");
        assert_eq!(projection(pool).await.0, RMR, "fixture");
        let report = ruled(&g).await;
        assert_eq!(report.exit_code, 0, "{report:?}");
        assert_eq!(doc_state(pool, "offline-open").await, "CANCELLED");
        ten_minutes(&g, false).await;
        assert_eq!(node_mode(pool).await, "BLOCKED");
        assert_eq!(projection(pool).await.0, RMR, "not closed");
        assert_eq!(row_state(pool, current(pool).await).await, RMR);
        assert!(audit_rows(pool, "DELIVERY_RESUMED_AFTER_STOP")
            .await
            .is_empty());
    }
}

/// A shift opened AND, with `closed`, closed offline; the link back.
async fn opened_offline(g: &Gateway, closed: bool) {
    g.tax.check_the_chain();
    issue_online(g, CASHIER_A, "SHIFT_OPEN", "first-open", NO_GOODS).await;
    issue_online(g, CASHIER_A, "Z_REPORT", "first-z", NO_GOODS).await;
    go_offline(g, 10).await;
    issue(g, CASHIER_A, "SHIFT_OPEN", "offline-open", NO_GOODS).await;
    issue(g, CASHIER_A, "SELL", "offline-sell-1", CASH_SALE).await;
    if closed {
        issue(g, CASHIER_A, "Z_REPORT", "offline-z", NO_GOODS).await;
    }
    link_back(g).await;
}

/// The shift that never was is closed by one Critical row of the resume, and only once; the drain
/// completes the session without an END, and a new shift works.
async fn never_opened_and_closed(g: &Gateway) {
    let pool = g.app.db();
    let sends = g.tax.sends();
    ten_minutes(g, false).await;
    describe(g, "after ten minutes").await;
    assert_eq!(projection(pool).await.0, "CLOSED");
    assert_eq!(node_mode(pool).await, "ONLINE");
    assert_eq!(session_states(pool).await, vec!["CLOSED"]);
    assert_eq!(g.tax.sends(), sends, "no END");
    let resumed = audit_rows(pool, "DELIVERY_RESUMED_AFTER_STOP").await;
    assert_eq!(resumed.len(), 1, "{resumed:?}");
    assert_eq!(resumed[0].1["never_opened"], true, "{resumed:?}");
    assert_eq!(resumed[0].1["shifts"][0]["to"], "CLOSED", "{resumed:?}");
    issue_online(g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
    issue_online(g, CASHIER_A, "SELL", "online-after", CASH_SALE).await;
    issue_online(g, CASHIER_A, "Z_REPORT", "online-z", NO_GOODS).await;
    g.tax.assert_nothing_registered_twice();
    clean(pool).await;
}

/// S5. The ruling's later steps lost with the process — before the shift is escalated, or after it
/// (the escalation is there, the close is not): the drain repeats them.
#[tokio::test]
async fn s5_the_close_of_a_shift_never_opened_is_repeated_by_the_drain() {
    for (definite, closed) in [(false, false), (false, true), (true, false), (true, true)] {
        let g = gateway(Seam::Closed).await;
        opened_offline(&g, closed).await;
        failed_send(&g, 0, definite).await;
        let g = rule_and_die(g).await;
        let pool = g.app.db();
        let expected = match (definite, closed) {
            (true, _) => RMR,
            (false, true) => CLPD,
            (false, false) => "OPENED_LOCAL_PENDING_DRAIN",
        };
        assert_eq!(projection(pool).await.0, expected, "left to the drain");
        never_opened_and_closed(&g).await;
    }
}

/// S6. CRAFTED: a live sale beside the dead opening. The shift is a shift like any other: nothing
/// closes it, and closed by hand it is reported.
#[tokio::test]
async fn s6_a_live_document_beside_a_dead_opening_keeps_the_shift() {
    use prro::db::invariant_scan::{scan, Violation};
    let g = gateway(Seam::Closed).await;
    opened_offline(&g, true).await;
    refused_send(&g, 0).await;
    let g = rule_and_die(g).await;
    let pool = g.app.db();
    set_document(pool, "offline-sell-1", "state = 'ACK'").await;
    for _ in 0..3 {
        g.app.advance_drain_backoff_for_testing(FN, MINUTE).await;
        drain_tick_for_testing(&g.app, &g.registry, &[FN.to_string()]).await;
    }
    assert_eq!(projection(pool).await.0, RMR, "not closed");
    for sql in [
        "UPDATE shifts SET state = 'CLOSED' WHERE state = 'REQUIRES_MANUAL_RECONCILIATION'",
        "UPDATE node_state SET shift_state = 'CLOSED'",
    ] {
        sqlx::query(sql).execute(pool).await.unwrap();
    }
    let reported = |found: &[Violation]| {
        found
            .iter()
            .any(|v| matches!(v, Violation::ClosedShiftWithDeadClosingDocuments { .. }))
    };
    let found = scan(pool).await.unwrap();
    assert!(reported(&found), "{found:?}");
    // Nothing of it alive: the shift that never was.
    set_document(pool, "offline-sell-1", "state = 'CANCELLED'").await;
    let found = scan(pool).await.unwrap();
    assert!(!reported(&found), "{found:?}");
}

/// PIN 1. The shift's own Z cancelled by the ruling on a sale before it, the session's BEGIN
/// accepted: the tax service knows the session, so the senior cashier's Z is refused by P10 — until
/// the drain has finished the session beside the shift. The refusals say so, and then the Z closes
/// the shift. (The name is from when it was a dead end; tests are not renamed.)
#[tokio::test]
async fn pins_the_shifts_z_cancelled_after_a_delivered_document_is_a_dead_end() {
    for definite in [false, true] {
        let g = gateway(Seam::Closed).await;
        let pool = g.app.db();
        sale_and_z(&g).await;
        failed_send(&g, 1, definite).await;
        let report = rule_not_accepted(&g).await;
        assert_eq!(doc_state(pool, "offline-z").await, "CANCELLED");
        assert_eq!(projection(pool).await.0, RMR);
        let number = given_back(&g, "offline-z").await;
        names_the_cancelled_document(&g, &report, false).await;
        senior_z_refused(&g, "SHIFT_RELEASE_SESSION_REACHED_TAX_SERVICE").await;
        finished_beside_the_shift(&g, "offline-sell-1", true).await;
        let shown = page(&g).await;
        assert!(
            shown.contains("Зміну закриє Z-звіт, проведений старшим касиром"),
            "{shown}"
        );
        a_senior_z_closes_the_shift(&g, number, "offline-z").await;
    }
}

/// PIN 2. The shift's own offline opening cancelled by the ruling on the session's BEGIN: the tax
/// service never opened the shift and nothing of it is alive, so the ruling closes it, and the next
/// one is opened. (The name is from when it was a dead end; tests are not renamed.)
#[tokio::test]
async fn pins_the_shifts_opening_cancelled_is_a_dead_end() {
    for (definite, closed) in [(false, false), (false, true), (true, false), (true, true)] {
        let g = gateway(Seam::Closed).await;
        let pool = g.app.db();
        opened_offline(&g, closed).await;
        failed_send(&g, 0, definite).await;
        let report = rule_not_accepted(&g).await;
        assert_eq!(doc_state(pool, "offline-open").await, "CANCELLED");
        assert_eq!(projection(pool).await.0, "CLOSED", "{report:?}");
        assert!(audit_rows(pool, REFUSED).await.is_empty(), "{report:?}");
        never_opened_and_closed(&g).await;
    }
}

// Dead ends that REMAIN: no action of the gateway brings the register back. Each test pins what
// happens today, through the real doors.

/// PIN 3. The shift's own offline opening held, its offline Z behind it: no edge takes a shift
/// opened AND closed offline back, so the ruling itself is refused — by name, nothing changed.
#[tokio::test]
async fn pins_a_held_opening_of_a_shift_closed_offline_cannot_be_ruled_out() {
    for definite in [false, true] {
        let g = gateway(Seam::Closed).await;
        let pool = g.app.db();
        g.tax.check_the_chain();
        issue_online(&g, CASHIER_A, "SHIFT_OPEN", "first-open", NO_GOODS).await;
        issue_online(&g, CASHIER_A, "Z_REPORT", "first-z", NO_GOODS).await;
        go_offline(&g, 10).await;
        issue(&g, CASHIER_A, "SHIFT_OPEN", "offline-open", NO_GOODS).await;
        issue(&g, CASHIER_A, "Z_REPORT", "offline-z", NO_GOODS).await;
        link_back(&g).await;
        failed_send(&g, 1, definite).await;
        let before = ledger(pool).await;
        let report = ruled(&g).await;
        assert_eq!(report.exit_code, 65, "{report:?}");
        assert!(
            report
                .stderr
                .join("\n")
                .contains("the held document's shift was CLOSING_LOCAL_PENDING_DRAIN"),
            "{report:?}"
        );
        assert_eq!(ledger(pool).await, before, "nothing changed");
        assert_eq!(node_mode(pool).await, "STOP_MODE");
        clean(pool).await;
    }
}

/// PIN 4. The refusal says the register is not registered any more (`-11`): the register is
/// `BLOCKED`. The ruling is taken, but it does not lift a block, so the shift is not returned
/// (`NODE_MODE`, said by name) — and no action lifts this block.
#[tokio::test]
async fn pins_a_blocked_register_stays_blocked_after_the_ruling() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    backlog(&g, 2).await;
    g.tax.reject_send_with(1, -11);
    drain_tick(&g).await.expect("the drain tick");
    assert_eq!(node_mode(pool).await, "BLOCKED", "fixture");
    assert_eq!(projection(pool).await.0, RMR, "fixture");
    let report = ruled(&g).await;
    assert_eq!(report.exit_code, 0, "{report:?}");
    assert!(
        report
            .stderr
            .join("\n")
            .contains("DELIVERY_RESUME_NODE_MODE"),
        "{report:?}"
    );
    let sends = g.tax.sends();
    ten_minutes(&g, false).await;
    assert_eq!(g.tax.sends(), sends, "nothing sent");
    assert_eq!(node_mode(pool).await, "BLOCKED");
    assert_eq!(projection(pool).await.0, RMR);
    assert_eq!(session_states(pool).await, vec!["DRAINING"]);
    let shown = page(&g).await;
    assert!(shown.contains("або зніміть блокування"), "{shown}");
    let recheck = press(
        &g,
        ActionRequest::RecheckTip {
            fiscal_number: FN.into(),
        },
    )
    .await;
    assert_ne!(recheck.exit_code, 0, "{recheck:?}");
    assert_eq!(node_mode(pool).await, "BLOCKED", "no action lifts it");
    senior_z_refused(&g, "SHIFT_RELEASE_NODE_MODE").await;
}

// ─── a shift never opened is closed only on the record of its own stop ──────

/// The newest Critical row about the shift — what the journal says put it into manual
/// reconciliation: `(audit_id, event, the state before)`.
async fn put_there_by(
    pool: &SqlitePool,
    shift: prro::db::models::ids::ShiftId,
) -> (i64, String, String) {
    sqlx::query_as(
        "SELECT audit_id, event_type, json_extract(event_payload_json, '$.current_shift_state') \
         FROM audit_log WHERE entity_type = 'shift' AND entity_id = ? AND severity = 'CRITICAL' \
         ORDER BY audit_id DESC LIMIT 1",
    )
    .bind(hex(shift))
    .fetch_one(pool)
    .await
    .unwrap()
}

/// All the rest of «the shift that never was» holds: the current shift in manual reconciliation,
/// the register `GOING_ONLINE`, no other shift, nothing awaiting a ruling, its offline opening
/// `CANCELLED` and no document of it alive.
async fn all_but_the_record_of_the_stop(pool: &SqlitePool) {
    let shift = current(pool).await;
    assert_eq!(projection(pool).await.0, RMR, "fixture");
    assert_eq!(row_state(pool, shift).await, RMR, "fixture");
    assert_eq!(node_mode(pool).await, "GOING_ONLINE", "fixture");
    let others = shift_rows(pool).await;
    assert!(
        others
            .iter()
            .all(|(id, state)| *id == hex(shift) || state == "CLOSED"),
        "fixture: {others:?}"
    );
    let pending: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM delivery_reservation WHERE apply_state = 'PENDING_APPLY'",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(pending, 0, "fixture: ruled");
    assert_eq!(doc_state(pool, "offline-open").await, "CANCELLED");
    let alive: Vec<(String, String)> = sqlx::query_as(
        "SELECT doc_type, state FROM fiscal_documents \
         WHERE shift_id = ? AND state NOT IN ('CANCELLED','ABORTED') \
           AND chain_superseded_at IS NULL",
    )
    .bind(shift.as_bytes().as_slice())
    .fetch_all(pool)
    .await
    .unwrap();
    assert!(alive.is_empty(), "fixture: {alive:?}");
}

/// Nobody closes the shift: «Продовжити передачу» is refused by name — one Warning row, the ledger
/// as it was — and ten minutes of the drain finish the session beside it and leave it to a person.
/// `resumes` — how many resumes there were before.
async fn never_opened_and_not_closed(g: &Gateway, resumes: usize) {
    let pool = g.app.db();
    let shift = current(pool).await;
    let before = ledger(pool).await;
    let mark = audit_mark(pool).await;
    let resume = ActionRequest::ResumeDelivery {
        fiscal_number: FN.into(),
    };
    let report = press(g, resume).await;
    assert_eq!(
        (projection(pool).await, row_state(pool, shift).await),
        ((RMR.to_string(), Some(shift)), RMR.to_string()),
        "the shift is not closed: {report:?}"
    );
    assert_eq!(ledger(pool).await, before, "nothing changed");
    assert_eq!(
        audit_since(pool, mark).await,
        vec![
            (REFUSED.to_string(), "WARNING".to_string()),
            ("OPERATOR_ACTION".to_string(), "INFO".to_string()),
        ]
    );
    let said = report.stderr.join("\n");
    assert_eq!(report.exit_code, 64, "{said}");
    assert!(
        said.contains(OWN_DOCUMENT_CANCELLED)
            && said.contains("a senior cashier's Z-report is refused too; contact support"),
        "no step of the gateway's: {said}"
    );
    finished_beside_the_shift(g, "offline-open", false).await;
    assert_eq!(current(pool).await, shift);
    assert_eq!(audit_rows(pool, RESUMED).await.len(), resumes);
}

/// T1. Another cause put the shift into manual reconciliation. The session's BEGIN is held, the
/// drain interrupted over it; the shift's offline Z fails at the key and is `ABORTED`, which stops
/// the shift (its own Critical row, with the same `CLOSING_LOCAL_PENDING_DRAIN` before it). Then the
/// BEGIN is ruled out and the opening `CANCELLED` with it. The newest record about the shift is not
/// the drain's stop nor the ruling's escalation, so neither the ruling, nor the resume, nor the
/// drain closes it. One step is CRAFTED: the stop over the hold, `OFFLINE` → `STOP_MODE` (a ruling
/// is taken only there, and today the stop is not restored over a shift in manual reconciliation).
#[tokio::test]
async fn t1_a_shift_never_opened_that_another_cause_stopped_is_not_closed() {
    let mut g = gateway(Seam::Closed).await;
    opened_offline(&g, false).await;
    lost_send(&g, 0).await;
    g.tax.last_chk_down(true);
    HeldProbeLoopForTesting::default()
        .tick(&g.app, &g.registry, &[FN.to_string()])
        .await;
    assert_eq!(node_mode(g.app.db()).await, "OFFLINE", "fixture");
    let working = g.wp.clone();
    g.wp = broken_key::write_path(&g).await;
    let refused = drive(&g, CASHIER_A, "Z_REPORT", "offline-z", NO_GOODS).await;
    assert_ne!(refused.status, 200, "fixture: {refused:?}");
    g.wp = working;
    g.tax.last_chk_down(false);
    let pool = g.app.db();
    assert_eq!(doc_state(pool, "offline-z").await, "ABORTED", "fixture");
    assert_eq!(projection(pool).await.0, RMR, "fixture");
    let shift = current(pool).await;
    let stopped = put_there_by(pool, shift).await;
    assert_eq!(
        (stopped.1.as_str(), stopped.2.as_str()),
        ("INLINE_OFFLINE_LIFECYCLE_ABORT_ESCALATE_MANUAL", CLPD),
        "fixture"
    );
    let stop_mode = sqlx::query("UPDATE node_state SET mode = 'STOP_MODE' WHERE mode = 'OFFLINE'")
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(stop_mode.rows_affected(), 1, "fixture: crafted");

    let report = rule_not_accepted(&g).await;
    assert_eq!(doc_state(pool, "offline-open").await, "CANCELLED");
    assert_eq!(
        projection(pool).await,
        (RMR.to_string(), Some(shift)),
        "the ruling does not close it: {report:?}"
    );
    assert!(audit_rows(pool, RESUMED).await.is_empty(), "{report:?}");
    all_but_the_record_of_the_stop(pool).await;
    assert_eq!(put_there_by(pool, shift).await, stopped, "still the newest");
    never_opened_and_not_closed(&g, 0).await;
}

/// T2. The ledger state is CONSTRUCTED (`escalated_without_a_row`, as in D7). The record is the
/// drain's stop, but it is spent: the ruling closed the shift on it, and something else put the
/// shift into manual reconciliation again. The old stop closes it no second time.
#[tokio::test]
async fn t2_a_shift_never_opened_is_not_closed_on_a_spent_stop() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    opened_offline(&g, false).await;
    refused_send(&g, 0).await;
    let shift = current(pool).await;
    let stopped = put_there_by(pool, shift).await;
    assert_eq!(
        (stopped.1.as_str(), stopped.2.as_str()),
        (HALTED, OLPD),
        "fixture"
    );
    rule_not_accepted(&g).await;
    assert_eq!(
        projection(pool).await,
        ("CLOSED".to_string(), Some(shift)),
        "fixture: closed on that stop"
    );
    let resumed = audit_rows(pool, RESUMED).await;
    assert_eq!(resumed.len(), 1, "fixture: {resumed:?}");
    assert_eq!(resumed[0].1["never_opened"], true, "fixture: {resumed:?}");
    escalated_without_a_row(pool, shift).await;
    all_but_the_record_of_the_stop(pool).await;
    assert_eq!(put_there_by(pool, shift).await, stopped, "still the newest");
    never_opened_and_not_closed(&g, 1).await;
}
