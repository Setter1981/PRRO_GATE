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
//! Real doors only: the ingress and the write path, the supervisor's drain and probe ticks, the
//! admin page's action runner, a stub tax service that checks the `<MAC>` chain by the bytes it
//! holds (`tests/drain_stop_common`). Made-up names; the ledger oracle clean after every step.

mod admin_ui_common;
mod common;
mod drain_stop_common;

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

/// The person's ruling on the held document: the tax service does not have it.
async fn rule_not_accepted(g: &Gateway) {
    let_the_window_pass(g.app.db()).await;
    let report = press(
        g,
        ActionRequest::ResolveOperatorPending {
            fiscal_number: FN.into(),
            reservation_id: pending_reservation_hex(g.app.db()).await,
            resolution: "not-accepted-offline".into(),
            accepted_fiscal_number: None,
            mac_seed: None,
        },
    )
    .await;
    assert_eq!(report.exit_code, 0, "{report:?}");
    assert_eq!(node_mode(g.app.db()).await, "GOING_ONLINE", "ruled");
    clean(g.app.db()).await;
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

/// R9. The key failed at the first offline sale: the session's BEGIN is `ABORTED` (bound to the
/// session), the sale refused — and every later one, a session's BEGIN has one identity. Nothing
/// was issued; the link back, the session is closed here as one without documents is, no END.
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
        g.wp = working;
        let refused = drive(&g, CASHIER_A, "SELL", "offline-sell-2", CASH_SALE).await;
        assert_eq!(refused.code, "OFFLINE_SESSION_BEGIN_PENDING", "{refused:?}");
        let pool = g.app.db();
        let of_the_session: Vec<(String, String)> = sqlx::query_as(
            "SELECT doc_type, state FROM fiscal_documents WHERE offline_session_id IS NOT NULL",
        )
        .fetch_all(pool)
        .await
        .unwrap();
        assert_eq!(
            of_the_session,
            vec![("OFFLINE_SESSION_BEGIN".into(), "ABORTED".into())],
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
        let registry =
            BindingsRegistry::build_from_db(g.app.db_secure(), g.app.db(), dps, &Loader)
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

/// The register stays where the ruling left it: nothing sent, no END, `GOING_ONLINE`, the
/// session open, a sale refused.
async fn stays_stuck(g: &Gateway) {
    let pool = g.app.db();
    let sends = g.tax.sends();
    ten_minutes(g, false).await;
    describe(g, "after ten minutes").await;
    assert_eq!(g.tax.sends(), sends, "nothing sent");
    assert!(ends(pool).await.is_empty(), "no END");
    assert_eq!(node_mode(pool).await, "GOING_ONLINE");
    assert_eq!(session_states(pool).await, vec!["DRAINING"]);
    let sale = drive(g, CASHIER_A, "SELL", "refused-sale", CASH_SALE).await;
    assert_eq!(sale.code, "NODE_GOING_ONLINE", "{sale:?}");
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
/// shift in manual reconciliation, ruled out. The drain does nothing for a register in manual
/// reconciliation, and the exit — a senior cashier's Z — is refused, because the tax service
/// knows the session. As it was before.
#[tokio::test]
async fn n2_the_definite_refusal_twin_is_as_it_was() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    backlog(&g, 2).await;
    g.tax.reject_send_with(2, -5);
    stop(&g).await;
    assert_eq!(projection(pool).await.0, RMR, "fixture");
    rule_not_accepted(&g).await;
    ten_minutes(&g, false).await;
    describe(&g, "the twin after ten minutes").await;
    assert_eq!(node_mode(pool).await, "GOING_ONLINE");
    assert_eq!(session_states(pool).await, vec!["DRAINING"]);
    assert!(ends(pool).await.is_empty());
    a_is_senior(&g).await;
    let z = drive(&g, CASHIER_A, "Z_REPORT", "senior-z", NO_GOODS).await;
    assert!(
        format!("{z:?}").contains("SHIFT_RELEASE_SESSION_REACHED_TAX_SERVICE"),
        "{z:?}"
    );
    clean(pool).await;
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

/// N4. The shift's own Z in the cancelled tail: the ruling hands the shift to a person, and the drain
/// does nothing for such a register — not completed, and above all the shift not closed without a
/// Z the tax service has. As it was before.
#[tokio::test]
async fn n4_the_shifts_own_z_cancelled_leaves_the_shift_to_a_person() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    sale_and_z_the_sale_lost(&g).await;
    rule_not_accepted(&g).await;
    assert_eq!(doc_state(pool, "offline-z").await, "CANCELLED");
    assert_eq!(projection(pool).await.0, RMR, "escalated with the ruling");
    stays_stuck(&g).await;
    assert_eq!(projection(pool).await.0, RMR);
}

/// N5. The same, the process dead between the ruling's commit and the escalation of the shift it
/// left without a Z (two transactions). The start leaves a `GOING_ONLINE` register to the drain,
/// so the drain escalates it: the same end as N4, no shift closed, nothing sent.
#[tokio::test]
async fn n5_a_ruling_whose_shift_escalation_was_lost_does_not_close_the_shift() {
    use prro::db::repositories::delivery_reservation::OperatorResolution;
    use prro::services::reconciliation::operator_completion::complete_operator_resolution;
    let g = gateway(Seam::Closed).await;
    sale_and_z_the_sale_lost(&g).await;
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
    let g = g.restart().await;
    let pool = g.app.db();
    describe(&g, "after the restart").await;
    assert_eq!(
        projection(pool).await.0,
        CLPD,
        "the start left it to the drain"
    );
    stays_stuck(&g).await;
    assert_eq!(projection(pool).await.0, RMR, "escalated by the drain");
    let escalated = audit_rows(
        pool,
        "OFFLINE_DRAIN_ORPHANED_PENDING_DRAIN_SHIFT_ESCALATE_MANUAL",
    )
    .await;
    assert_eq!(escalated.len(), 1, "{escalated:?}");
}

/// A shift opened online, an offline sale and the shift's Z; the sale's send lost.
async fn sale_and_z_the_sale_lost(g: &Gateway) {
    g.tax.check_the_chain();
    issue_online(g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
    go_offline(g, 10).await;
    issue(g, CASHIER_A, "SELL", "offline-sell-1", CASH_SALE).await;
    issue(g, CASHIER_A, "Z_REPORT", "offline-z", NO_GOODS).await;
    link_back(g).await;
    lost_send(g, 1).await;
}
