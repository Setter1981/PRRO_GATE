//! A ruled session completes. The drain loses the answer of the LAST document of an offline
//! session (held `SENDING`, the register stopped, the shift NOT in manual reconciliation), and a
//! person rules it out (`NotAcceptedOffline`: the tax service does not have it). Nothing is left
//! to deliver, so the session must end as any delivered session does: its END sent, the session
//! `CLOSED`, the register `ONLINE` — the ruled-out document staying in manual reconciliation.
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

/// R7. The session's BEGIN itself ruled out, and it is all the session has: the tax service never
/// learned of the session, so no END is sent — it is closed here and the register comes back.
/// The state is a process that died between the BEGIN and the sale behind it (the write path
/// issues the two one after the other); CRAFTED here by taking the cancelled sale out of the
/// session.
#[tokio::test]
async fn r7_a_ruled_out_begin_alone_closes_without_an_end() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    backlog(&g, 1).await;
    lost_send(&g, 0).await;
    rule_not_accepted(&g).await;
    set_document(pool, "offline-sell-1", "offline_session_id = NULL").await;
    let sends = g.tax.sends();
    ten_minutes(&g, false).await;
    describe(&g, "after ten minutes").await;
    assert_eq!(node_mode(pool).await, "ONLINE");
    assert_eq!(session_states(pool).await, vec!["CLOSED"]);
    assert!(ends(pool).await.is_empty(), "no END");
    assert_eq!(g.tax.sends(), sends, "nothing sent");
    issue_online(&g, CASHIER_A, "SELL", "online-after", CASH_SALE).await;
    clean(pool).await;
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

/// N1. A document stood behind the ruled-out one and was `CANCELLED` by the ruling: a cancelled
/// sale is not passed over — what becomes of the documents behind a ruled-out one is the
/// operator's open decision. `resume-delivery` finds nothing to resume, a senior cashier's Z is
/// refused like any operation.
#[tokio::test]
async fn n1_a_cancelled_document_is_not_passed_over() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    backlog(&g, 3).await;
    lost_send(&g, 2).await;
    rule_not_accepted(&g).await;
    assert_eq!(doc_state(pool, "offline-sell-3").await, "CANCELLED");
    stays_stuck(&g).await;

    let resume = press(
        &g,
        ActionRequest::ResumeDelivery {
            fiscal_number: FN.into(),
        },
    )
    .await;
    assert!(
        format!("{resume:?}").contains("DELIVERY_RESUME_NOTHING_TO_RESUME"),
        "{resume:?}"
    );
    a_is_senior(&g).await;
    let z = drive(&g, CASHIER_A, "Z_REPORT", "senior-z", NO_GOODS).await;
    assert_eq!(z.code, "NODE_GOING_ONLINE", "{z:?}");
    clean(pool).await;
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
/// (`ACK`), a ruled-out sale, and a third document whose state is put by hand.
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

    for state in [
        "CANCELLED",
        "REJECTED",
        "ABORTED",
        RMR, // nobody ruled on it
        "OFFLINE_LOCAL_ACK",
        "SENDING",
        "SENT",
        "ERROR_RETRYABLE",
    ] {
        set_document(pool, "offline-sell-3", &format!("state = '{state}'")).await;
        assert_eq!(
            session_drain_completable(pool, session).await.unwrap(),
            None,
            "{state}"
        );
    }
    set_document(pool, "offline-sell-3", "state = 'ACK'").await;
    assert_eq!(
        session_drain_completable(pool, session).await.unwrap(),
        Some(DrainCompletable::RuledOut)
    );
    // The held document in manual reconciliation, not ruled on.
    set_document(pool, "offline-sell-2", "chain_superseded_at = NULL").await;
    assert_eq!(
        session_drain_completable(pool, session).await.unwrap(),
        None
    );
    set_document(pool, "offline-sell-2", "state = 'ACK'").await;
    assert_eq!(
        session_drain_completable(pool, session).await.unwrap(),
        Some(DrainCompletable::AllAcknowledged)
    );
    assert_eq!(
        session_drain_completable(pool, OfflineSessionId::from_bytes([9u8; 16]))
            .await
            .unwrap(),
        None,
        "a session with no documents"
    );
}
