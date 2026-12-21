//! A link lost in the middle of the drain heals by itself (bd `PRRO_GATE-e69` step 2, slice E2):
//! the held resolver treats a TRANSIENT hold of the drain — an offline document of the session
//! being delivered, of any type the drain sends — as its own. `lastChk` shows the document →
//! accepted with the tax service's id; `lastChk` shows its predecessor → the SAME stored bytes go
//! out again through the one resend door, under the resolver's authority (no seed check, the cap
//! of three, the minimum gap — waived after an attempt that provably never left). The real write
//! path, drain and resolver pass (`App::resolve_held_for_fn`, as the supervisor runs it) over a
//! stub tax service; no operator action unless a test says so; made-up names. The oracle is clean
//! at the end of every scenario that returns to work.

mod admin_ui_common;
mod common;
mod drain_stop_common;

use drain_stop_common::*;
use prro::services::reconciliation::held_resolution::{
    HeldOutcome, HELD_AUTO_RESOLVED_EVENT, HELD_RESOLVER_ACTOR,
};
use sqlx::SqlitePool;

/// One automatic resolver pass, as the supervisor's held-probe loop runs it (the register's write
/// lease, the probe, the verdict, the resend arm).
async fn resolver_pass(g: &Gateway) -> HeldOutcome {
    let ctx = signing_ctx_for(CASHIER_A);
    let sign = fn_sign();
    let view = prro::services::reconciliation::RuntimeView {
        dps: &*g.tax,
        signing_ctx: &ctx,
        fn_sign: &sign,
    };
    let resolution = g
        .app
        .resolve_held_for_fn(FN, &view)
        .await
        .expect("a resolver pass")
        .expect("something held");
    eprintln!("TRACE resolver: {resolution:?}");
    resolution.outcome
}

/// The pass accepted the held document; it rests `SENT` (an offline document is the drain's to
/// take on to `ACK`).
fn assert_accepted(outcome: &HeldOutcome) {
    match outcome {
        HeldOutcome::Accepted { document_state, .. } => {
            assert_eq!(document_state, "SENT", "{outcome:?}")
        }
        other => panic!("expected the hold accepted: {other:?}"),
    }
}

/// `(severity, actor, payload)` of every row of `event`.
async fn rows(pool: &SqlitePool, event: &str) -> Vec<(String, Option<String>, serde_json::Value)> {
    let raw: Vec<(String, Option<String>, String)> = sqlx::query_as(
        "SELECT severity, actor, COALESCE(event_payload_json, '{}') FROM audit_log \
         WHERE event_type = ? ORDER BY audit_id",
    )
    .bind(event)
    .fetch_all(pool)
    .await
    .unwrap();
    raw.into_iter()
        .map(|(s, a, p)| (s, a, serde_json::from_str(&p).unwrap()))
        .collect()
}

/// The held reservation's envelope hash — the first send's bytes.
async fn held_envelope_hash(pool: &SqlitePool) -> Vec<u8> {
    sqlx::query_scalar(
        "SELECT envelope_hash FROM delivery_reservation \
         WHERE fiscal_number = ? AND apply_state = 'PENDING_APPLY'",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .expect("a reservation awaits the ruling")
}

/// The held reservation's recorded evidence: `(certainty, kind, text)`.
async fn held_evidence(pool: &SqlitePool) -> (String, String, String) {
    sqlx::query_as(
        "SELECT submission_certainty, evidence_kind, evidence_text FROM delivery_reservation \
         WHERE fiscal_number = ? AND apply_state = 'PENDING_APPLY'",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .expect("a reservation awaits the ruling")
}

/// The drain carries on to the end by itself: the session closed, the register `ONLINE`, nothing
/// registered twice, the oracle clean.
async fn the_drain_finishes(g: &Gateway) {
    let pool = g.app.db();
    let (_, _, finalized) = tick(g).await;
    assert!(finalized, "the next tick finishes");
    assert_eq!(node_mode(pool).await, "ONLINE");
    assert_eq!(
        session_states(pool).await.last().map(String::as_str),
        Some("CLOSED")
    );
    g.tax.assert_nothing_registered_twice();
    prro::db::invariant_scan::assert_clean(pool).await;
}

/// `count` offline sales `offline-sell-1…`, after a shift opened online and the link lost.
async fn online_shift_then_offline_sales(g: &Gateway, count: usize) {
    issue_online(g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
    go_offline(g, 10).await;
    for i in 1..=count {
        issue(
            g,
            CASHIER_A,
            "SELL",
            &format!("offline-sell-{i}"),
            CASH_SALE,
        )
        .await;
    }
}

// ─── 1. a send that never left: sent again at once, the drain finishes ──────────────

/// Case 1. A backlog of a BEGIN and four sales; the link is cut in the middle of the drain: the
/// send of the third sale never leaves (the stub's connect failure — a real gRPC channel whose
/// connection is closed before the handshake) and the register stops (no shift escalated). The link
/// returns; ONE resolver pass, at once — no gap waited, the request never left: `lastChk` shows the
/// second sale, the SAME bytes go out again (the first send's envelope hash, the stored signed
/// file), the stub accepts, the document is accepted with the stub's id (`HELD_AUTO_RESOLVED`,
/// `resend_answer`, the resolver's actor). The drain's next tick delivers the rest and the END,
/// the session closes, `ONLINE`. No operator action; every document registered once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_send_that_never_left_in_the_middle_of_the_drain_is_sent_again_by_the_resolver() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    online_shift_then_offline_sales(&g, 4).await;
    let shift = current(pool).await;
    link_back(&g).await;
    let relay = accept_and_close_relay().await;
    g.tax.cut_link(3, Some(relay)); // the BEGIN, sales 1 and 2; sale 3 never leaves
    stop(&g).await;
    assert_eq!(
        held_evidence(pool).await,
        (
            "SUBMITTED_UNKNOWN".to_string(),
            "NoResponse".to_string(),
            "LocalHandshakeFailure".to_string()
        ),
        "fixture: the send never left"
    );
    assert_eq!(doc_state(pool, "offline-sell-3").await, "SENDING", "fixture");
    assert_eq!(row_state(pool, shift).await, "OPENED", "fixture: no escalation");
    let first_send = held_envelope_hash(pool).await;
    g.tax.cut_link(0, None); // the link returns

    let sends = g.tax.sends();
    let outcome = resolver_pass(&g).await;
    assert_accepted(&outcome);
    assert_eq!(g.tax.sends(), sends + 1, "one send, at once");
    let id = offline_number(pool, "offline-sell-3").await;
    let resent = g.tax.sent_with(&id);
    assert_eq!(resent.len(), 1, "the stub got it once (the first send never left)");
    assert_eq!(
        resent[0].wire_hash().to_vec(),
        first_send,
        "the same envelope as the first send"
    );
    assert_eq!(
        resent[0].check_sign,
        stored_signed(pool, "offline-sell-3").await,
        "the stored signed file"
    );
    assert_eq!(
        server_number(pool, "offline-sell-3").await.as_deref(),
        Some(id.as_str())
    );
    assert_eq!(node_mode(pool).await, "GOING_ONLINE");
    let resolved = rows(pool, HELD_AUTO_RESOLVED_EVENT).await;
    assert_eq!(resolved.len(), 1, "{resolved:?}");
    assert_eq!(resolved[0].0, "CRITICAL");
    assert_eq!(resolved[0].1.as_deref(), Some(HELD_RESOLVER_ACTOR));
    assert_eq!(resolved[0].2["proof"], "resend_answer", "{:?}", resolved[0]);
    assert_eq!(resolved[0].2["tax_service_id"], id.as_str());
    assert_eq!(wire_attempts(pool, "offline-sell-3").await, 2);

    the_drain_finishes(&g).await;
    for i in 1..=4 {
        assert_eq!(doc_state(pool, &format!("offline-sell-{i}")).await, "ACK");
    }
    assert_eq!(projection(pool).await, ("OPENED".to_string(), Some(shift)));
    assert!(
        rows(pool, "OPERATOR_DELIVERY_RETRY").await.is_empty(),
        "no operator action"
    );
}
