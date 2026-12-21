//! While the tax service cannot be asked, an interrupted drain goes back to selling offline (bd
//! `PRRO_GATE-e69`, step 3): the drain delivering the offline backlog meets a link that is gone in
//! the middle, and instead of a register refusing every sale (`NODE_GOING_ONLINE`, or `STOP_MODE`
//! over a resting hold) the register goes back to `OFFLINE` and its session to `OPEN`; once the
//! tax service answers again, today's rules apply unchanged. The real ingress, write path, drain
//! tick and return-online probe over the stub tax service of `tests/drain_stop_common`; made-up
//! names; the ledger oracle clean after every step.

mod admin_ui_common;
mod common;
mod drain_stop_common;

use drain_stop_common::*;
use sqlx::SqlitePool;

/// The ledger oracle: clean.
async fn clean(pool: &SqlitePool) {
    prro::db::invariant_scan::assert_clean(pool).await;
}

/// `(unsigned_xml_sha256, previous_hash, offline_session_id)` of the document of request `idem`.
async fn chain_of(
    pool: &SqlitePool,
    idem: &str,
) -> (Option<Vec<u8>>, Option<Vec<u8>>, Option<Vec<u8>>) {
    sqlx::query_as(
        "SELECT fd.unsigned_xml_sha256, fd.previous_hash, fd.offline_session_id \
         FROM fiscal_documents fd \
         JOIN ingress_inbox i ON i.request_id = fd.request_id \
         WHERE i.idempotency_key = ? AND fd.fiscal_number = ?",
    )
    .bind(idem)
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// `(state, offline number, consecutive_holds)` of the register's session BEGIN.
async fn begin(pool: &SqlitePool) -> (String, String, i64) {
    sqlx::query_as(
        "SELECT state, offline_dps_code, consecutive_holds FROM fiscal_documents \
         WHERE fiscal_number = ? AND doc_type = 'OFFLINE_SESSION_BEGIN'",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// A shift opened online, the link lost, three offline sales `offline-sell-1…3`; the link back
/// (the probe: `GOING_ONLINE`); the drain's first tick sends the session's BEGIN and the tax
/// service takes it, but its `lastChk` answers without the receipt yet: the BEGIN rests `SENT`,
/// the drain holds as today (`HoldFnDrain`), the register `GOING_ONLINE`, the session `DRAINING`.
async fn begin_sent_not_yet_confirmed(g: &Gateway) {
    let pool = g.app.db();
    issue_online(g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
    go_offline(g, 10).await;
    for i in 1..=3 {
        issue(
            g,
            CASHIER_A,
            "SELL",
            &format!("offline-sell-{i}"),
            CASH_SALE,
        )
        .await;
    }
    clean(pool).await;
    link_back(g).await;
    clean(pool).await;
    g.tax.last_chk_without_receipt(true);
    let summary = drain_tick(g).await.expect("the drain's first tick");
    assert!(!summary.finalized(), "fixture");
    assert_eq!(begin(pool).await.0, "SENT", "fixture: the BEGIN sent");
    assert_eq!(node_mode(pool).await, "GOING_ONLINE", "fixture");
    assert_eq!(session_states(pool).await, vec!["DRAINING"], "fixture");
    clean(pool).await;
    g.tax.last_chk_without_receipt(false);
}

/// Drain ticks until the drain finishes (at most `max`), the oracle clean after each.
async fn drain_to_the_end(g: &Gateway, max: usize) {
    let pool = g.app.db();
    for _ in 0..max {
        let (_, _, finalized) = tick(g).await;
        clean(pool).await;
        if finalized {
            return;
        }
    }
    panic!("the drain did not finish in {max} ticks");
}

// ─── Part A — no hold: the replay's lastChk cannot be asked ─────────────────────────────────

/// A1. The drain's replay of the `SENT` BEGIN asks `lastChk` and cannot: the link is gone. The
/// drain records what it records today and interrupts: the register `OFFLINE`, the session `OPEN`
/// again (one Warning `OFFLINE_DRAIN_INTERRUPTED`, cause `lastchk_unreachable`). A sale is
/// accepted offline through the ingress, in the SAME session, chained after the backlog's last
/// document. The link back: the probe, the drain — the BEGIN's replay first, then every document
/// in order, the new sale included, the END; the session closed, `ONLINE`; nothing registered
/// twice. (On the code before this slice the sale is refused `NODE_GOING_ONLINE`.)
#[tokio::test]
async fn a1_the_replays_last_chk_unreachable_the_register_sells_offline_in_the_same_session() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    begin_sent_not_yet_confirmed(&g).await;

    // The drain's next tick: the link is gone, `lastChk` cannot be asked.
    g.tax.last_chk_down(true);
    let sends = g.tax.sends();
    let summary = drain_tick(&g).await.expect("the drain tick");
    assert!(!summary.finalized());
    assert_eq!(summary.held_at_sent(), 1, "recorded as today");
    assert_eq!(g.tax.sends(), sends, "nothing sent");
    assert_eq!(begin(pool).await.0, "SENT", "the BEGIN rests SENT");
    clean(pool).await;

    // The register sells offline.
    issue(&g, CASHIER_A, "SELL", "offline-sell-4", CASH_SALE).await;
    assert_eq!(node_mode(pool).await, "OFFLINE");
    assert_eq!(
        session_states(pool).await,
        vec!["OPEN"],
        "the same session, open again"
    );
    let interrupted = audit_rows(pool, "OFFLINE_DRAIN_INTERRUPTED").await;
    assert_eq!(interrupted.len(), 1, "{interrupted:?}");
    assert_eq!(interrupted[0].0, FN);
    assert_eq!(interrupted[0].1["cause"], "lastchk_unreachable");
    assert_eq!(interrupted[0].1["mode_from"], "GOING_ONLINE");
    assert_eq!(interrupted[0].1["session_from"], "DRAINING");
    assert!(interrupted[0].1["held_document_id"].is_null());
    let (last_unsigned, _, session) = chain_of(pool, "offline-sell-3").await;
    let (_, new_previous, new_session) = chain_of(pool, "offline-sell-4").await;
    assert_eq!(
        new_previous, last_unsigned,
        "chained after the backlog's last document"
    );
    assert_eq!(new_session, session, "in the same offline session");
    clean(pool).await;

    // While the link stays down the drain does nothing (the register is not GOING_ONLINE).
    let sends = g.tax.sends();
    let asked = g.tax.last_chks();
    let _ = drain_tick(&g).await.expect("a drain tick while offline");
    assert_eq!((g.tax.sends(), g.tax.last_chks()), (sends, asked));
    assert_eq!(node_mode(pool).await, "OFFLINE");
    clean(pool).await;

    // The link is back.
    g.tax.last_chk_down(false);
    link_back(&g).await;
    clean(pool).await;
    drain_to_the_end(&g, 4).await;
    assert_eq!(node_mode(pool).await, "ONLINE");
    assert_eq!(session_states(pool).await, vec!["CLOSED"]);
    assert_eq!(begin(pool).await.0, "ACK");
    let mut order = vec![begin(pool).await.1];
    for i in 1..=4 {
        let idem = format!("offline-sell-{i}");
        assert_eq!(doc_state(pool, &idem).await, "ACK", "{idem}");
        order.push(offline_number(pool, &idem).await);
    }
    let accepted = g.tax.accepted();
    assert_eq!(
        accepted[1..=5].to_vec(),
        order,
        "delivered in order, the new sale after the old backlog"
    );
    assert_eq!(accepted.len(), 7, "the online open, five offline, the END");
    g.tax.assert_nothing_registered_twice();
    clean(pool).await;
}

/// A2. The replay's `lastChk` IS answered, but not with the receipt yet: the drain holds exactly
/// as before — no interrupt, the register `GOING_ONLINE` (a sale refused `NODE_GOING_ONLINE`), the
/// session `DRAINING`, the hold counted tick by tick (the Tier 1 / Tier 2 counter).
#[tokio::test]
async fn a2_the_replays_last_chk_answered_not_yet_holds_as_before() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    begin_sent_not_yet_confirmed(&g).await;
    assert_eq!(begin(pool).await.2, 1, "fixture: one hold counted");

    g.tax.last_chk_without_receipt(true);
    for ticks in 2..=3 {
        let summary = drain_tick(&g).await.expect("the drain tick");
        assert_eq!(summary.held_at_sent(), 1);
        assert_eq!(begin(pool).await.2, ticks, "counted as before");
        assert_eq!(node_mode(pool).await, "GOING_ONLINE");
        assert_eq!(session_states(pool).await, vec!["DRAINING"]);
        clean(pool).await;
    }
    assert!(audit_rows(pool, "OFFLINE_DRAIN_INTERRUPTED")
        .await
        .is_empty());
    let refused = drive(&g, CASHIER_A, "SELL", "offline-sell-4", CASH_SALE).await;
    assert_eq!(refused.code, "NODE_GOING_ONLINE", "{refused:?}");
    clean(pool).await;

    // The receipt shows: the drain finishes as today.
    g.tax.last_chk_without_receipt(false);
    drain_to_the_end(&g, 4).await;
    assert_eq!(node_mode(pool).await, "ONLINE");
    g.tax.assert_nothing_registered_twice();
}
