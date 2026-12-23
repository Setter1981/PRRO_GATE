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
use prro::db::repositories::delivery_reservation::ResendRefused;
use prro::operator_actions::{self, ActionRequest, Entry};
use prro::services::reconciliation::held_resolution::{
    HeldOutcome, HeldResolution, KeepReason, HELD_AUTO_RESOLVED_EVENT, HELD_RESOLVER_ACTOR,
};
use sqlx::SqlitePool;

/// One automatic resolver pass, as the supervisor's held-probe loop runs it (the register's write
/// lease, the probe, the verdict, the resend arm). `None`: nothing held for the resolver.
async fn resolver_pass_raw(g: &Gateway) -> Option<HeldResolution> {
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
        .expect("a resolver pass");
    eprintln!("TRACE resolver: {resolution:?}");
    resolution
}

/// [`resolver_pass_raw`] over a hold: what the pass did.
async fn resolver_pass(g: &Gateway) -> HeldOutcome {
    resolver_pass_raw(g).await.expect("something held").outcome
}

/// The pass accepted the held document; it rests `state` (`SENT` for an offline document — the
/// drain's to take on to `ACK`; `ACK` for an online one, converged at once).
fn assert_accepted_as(outcome: &HeldOutcome, state: &str) {
    match outcome {
        HeldOutcome::Accepted { document_state, .. } => {
            assert_eq!(document_state, state, "{outcome:?}")
        }
        other => panic!("expected the hold accepted: {other:?}"),
    }
}

/// The pass accepted the held offline document; it rests `SENT`.
fn assert_accepted(outcome: &HeldOutcome) {
    assert_accepted_as(outcome, "SENT");
}

/// The pass kept the hold for `reason` (by variant).
fn assert_kept(outcome: &HeldOutcome, reason: fn(&KeepReason) -> bool) {
    assert!(
        matches!(outcome, HeldOutcome::Kept(r) if reason(r)),
        "{outcome:?}"
    );
}

/// The proof of the newest `HELD_AUTO_RESOLVED` row, and its actor.
async fn last_proof(pool: &SqlitePool) -> (String, Option<String>) {
    let resolved = rows(pool, HELD_AUTO_RESOLVED_EVENT).await;
    let last = resolved.last().expect("an automatic resolution");
    (
        last.2["proof"].as_str().unwrap().to_string(),
        last.1.clone(),
    )
}

/// The state of the register's document of `doc_type` (one of it).
async fn doc_state_of(pool: &SqlitePool, doc_type: &str) -> String {
    sqlx::query_scalar(
        "SELECT state FROM fiscal_documents WHERE fiscal_number = ? AND doc_type = ?",
    )
    .bind(FN)
    .bind(doc_type)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// The offline number of the register's document of `doc_type` (one of it).
async fn offline_number_of(pool: &SqlitePool, doc_type: &str) -> String {
    sqlx::query_scalar(
        "SELECT offline_dps_code FROM fiscal_documents WHERE fiscal_number = ? AND doc_type = ?",
    )
    .bind(FN)
    .bind(doc_type)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// The `error_kind` of every real send of the document of request `idem`, oldest first.
async fn send_kinds(pool: &SqlitePool, idem: &str) -> Vec<Option<String>> {
    sqlx::query_scalar(
        "SELECT tt.error_kind FROM transport_trace tt \
         JOIN fiscal_documents fd ON fd.document_id = tt.document_id \
         JOIN ingress_inbox i ON i.request_id = fd.request_id \
         WHERE i.idempotency_key = ? AND fd.fiscal_number = ? AND tt.is_probe = 0 \
         ORDER BY tt.attempt_no",
    )
    .bind(idem)
    .bind(FN)
    .fetch_all(pool)
    .await
    .unwrap()
}

/// The stub got the document with offline number `id` twice, the same bytes both times.
fn assert_sent_twice_with_the_same_bytes(g: &Gateway, id: &str) {
    let both = g.tax.sent_with(id);
    assert_eq!(both.len(), 2, "sent twice in all");
    assert_eq!(both[0].check_sign, both[1].check_sign, "the same bytes");
    assert_eq!(
        both[0].wire_hash(),
        both[1].wire_hash(),
        "the same envelope"
    );
}

/// One press of «Передати ще раз» through the service's runner (part 3's action).
async fn press(g: &Gateway) -> operator_actions::ActionReport {
    let action = ActionRequest::RetryDelivery {
        fiscal_number: FN.into(),
    }
    .parse()
    .unwrap();
    let result = runner(g)
        .run_in_service(action, Entry::ControlChannel)
        .await;
    let report = operator_actions::report("retry-delivery", &result);
    eprintln!("TRACE press: {report:?}");
    report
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
    assert_eq!(
        doc_state(pool, "offline-sell-3").await,
        "SENDING",
        "fixture"
    );
    assert_eq!(
        row_state(pool, shift).await,
        "OPENED",
        "fixture: no escalation"
    );
    let first_send = held_envelope_hash(pool).await;
    g.tax.cut_link(0, None); // the link returns

    let sends = g.tax.sends();
    let outcome = resolver_pass(&g).await;
    assert_accepted(&outcome);
    assert_eq!(g.tax.sends(), sends + 1, "one send, at once");
    let id = offline_number(pool, "offline-sell-3").await;
    let resent = g.tax.sent_with(&id);
    assert_eq!(
        resent.len(),
        1,
        "the stub got it once (the first send never left)"
    );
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
    assert_eq!(resolved[0].0, "WARNING", "routine recovery");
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

// ─── 2. a lost answer the tax service did not take: sent again after the gap ──────────

/// Case 2. The drain's send of the second sale is lost on its way (an error, NOT taken — no
/// never-left evidence: the request may have left). A pass inside the minimum gap asks, sees the
/// predecessor and sends nothing (`ResendTooSoon`, the ledger unchanged, one attempt); after the
/// gap a pass sends the same bytes again, accepted; the drain finishes.
#[tokio::test]
async fn a_lost_answer_the_tax_service_did_not_take_is_sent_again_after_the_gap() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    online_shift_then_offline_sales(&g, 3).await;
    link_back(&g).await;
    g.tax.drop_send_in(2); // the BEGIN, sale 1; sale 2 lost on its way
    stop(&g).await;
    let (certainty, kind, text) = held_evidence(pool).await;
    assert_eq!(
        (certainty.as_str(), kind.as_str()),
        ("SUBMITTED_UNKNOWN", "NoResponse"),
        "fixture"
    );
    assert_ne!(text, "LocalHandshakeFailure", "fixture: it may have left");

    let before = ledger(pool).await;
    let sends = g.tax.sends();
    let early = resolver_pass(&g).await;
    assert_kept(&early, |r| matches!(r, KeepReason::ResendTooSoon { .. }));
    assert_eq!(g.tax.sends(), sends, "nothing sent inside the gap");
    assert_eq!(ledger(pool).await, before, "the hold as it was");
    assert_eq!(wire_attempts(pool, "offline-sell-2").await, 1);

    let_the_window_pass(pool).await;
    assert_accepted(&resolver_pass(&g).await);
    assert_eq!(g.tax.sends(), sends + 1, "sent once after the gap");
    let id = offline_number(pool, "offline-sell-2").await;
    assert_sent_twice_with_the_same_bytes(&g, &id);
    assert_eq!(
        g.tax.sent_with(&id)[1].check_sign,
        stored_signed(pool, "offline-sell-2").await,
        "the stored signed file"
    );
    assert_eq!(
        last_proof(pool).await,
        (
            "resend_answer".to_string(),
            Some(HELD_RESOLVER_ACTOR.to_string())
        )
    );
    the_drain_finishes(&g).await;
}

// ─── 3. a lost answer the tax service took: accepted from lastChk, nothing sent ────────

/// One pass accepts the held document with the id `lastChk` shows, sending nothing; the drain
/// finishes.
async fn accepted_from_last_chk_without_a_send(g: &Gateway) {
    let pool = g.app.db();
    let sends = g.tax.sends();
    assert_accepted(&resolver_pass(g).await);
    assert_eq!(g.tax.sends(), sends, "nothing is sent");
    assert_eq!(
        last_proof(pool).await,
        (
            "last_chk".to_string(),
            Some(HELD_RESOLVER_ACTOR.to_string())
        )
    );
    the_drain_finishes(g).await;
}

/// Case 3a. A sale (as before slice E2): taken, its answer lost; accepted from `lastChk`.
#[tokio::test]
async fn a_lost_answer_on_a_sale_the_tax_service_took_is_accepted_without_a_send() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    online_shift_then_offline_sales(&g, 2).await;
    link_back(&g).await;
    g.tax.lose_answer_in(2); // sale 2 taken, its answer lost
    stop(&g).await;
    let taken = offline_number(pool, "offline-sell-2").await;
    accepted_from_last_chk_without_a_send(&g).await;
    assert_eq!(
        server_number(pool, "offline-sell-2").await.as_deref(),
        Some(taken.as_str())
    );
}

/// Case 3b. The session's BEGIN taken, its answer lost (new in slice E2).
#[tokio::test]
async fn a_lost_answer_on_the_session_begin_the_tax_service_took_is_accepted_without_a_send() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    online_shift_then_offline_sales(&g, 1).await;
    let shift = current(pool).await;
    link_back(&g).await;
    g.tax.lose_answer_in(0); // the BEGIN taken, its answer lost
    stop(&g).await;
    assert_eq!(
        doc_state_of(pool, "OFFLINE_SESSION_BEGIN").await,
        "SENDING",
        "fixture: the BEGIN held"
    );
    accepted_from_last_chk_without_a_send(&g).await;
    assert_eq!(doc_state_of(pool, "OFFLINE_SESSION_BEGIN").await, "ACK");
    assert_eq!(projection(pool).await, ("OPENED".to_string(), Some(shift)));
}

/// Case 3c. A shift opened offline: its open taken, the answer lost (new in slice E2); the
/// finalize opens the shift.
#[tokio::test]
async fn a_lost_answer_on_an_offline_shift_open_the_tax_service_took_is_accepted_without_a_send() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    go_offline(&g, 10).await;
    issue(&g, CASHIER_A, "SHIFT_OPEN", "offline-open", NO_GOODS).await;
    let shift = current(pool).await;
    issue(&g, CASHIER_A, "SELL", "offline-sell-1", CASH_SALE).await;
    link_back(&g).await;
    g.tax.lose_answer_in(1); // the BEGIN, the open ← taken, its answer lost
    stop(&g).await;
    assert_eq!(doc_state(pool, "offline-open").await, "SENDING", "fixture");
    accepted_from_last_chk_without_a_send(&g).await;
    assert_eq!(doc_state(pool, "offline-open").await, "ACK");
    assert_eq!(projection(pool).await, ("OPENED".to_string(), Some(shift)));
}

/// Case 3d. A Z issued offline: taken, the answer lost (new in slice E2); the shift closes.
#[tokio::test]
async fn a_lost_answer_on_an_offline_z_the_tax_service_took_is_accepted_without_a_send() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    online_shift_then_offline_sales(&g, 1).await;
    let shift = current(pool).await;
    issue(&g, CASHIER_A, "Z_REPORT", "offline-z", NO_GOODS).await;
    link_back(&g).await;
    g.tax.lose_answer_in(2); // the BEGIN, the sale, the Z ← taken, its answer lost
    stop(&g).await;
    assert_eq!(doc_state(pool, "offline-z").await, "SENDING", "fixture");
    accepted_from_last_chk_without_a_send(&g).await;
    assert_eq!(doc_state(pool, "offline-z").await, "ACK");
    assert_eq!(row_state(pool, shift).await, "CLOSED");
}

// ─── 4. the re-send across the document types and the shifts ────────────────────────

/// After the gap one pass sends the held document once more, accepted from the answer; the drain
/// finishes.
async fn sent_again_and_delivered(g: &Gateway) {
    let pool = g.app.db();
    let_the_window_pass(pool).await;
    let sends = g.tax.sends();
    assert_accepted(&resolver_pass(g).await);
    assert_eq!(g.tax.sends(), sends + 1, "sent once more");
    assert_eq!(last_proof(pool).await.0, "resend_answer");
    the_drain_finishes(g).await;
}

/// Case 4a. The session's BEGIN lost on its way: sent again, the drain finishes.
#[tokio::test]
async fn the_session_begin_lost_on_its_way_is_sent_again() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    online_shift_then_offline_sales(&g, 1).await;
    let shift = current(pool).await;
    link_back(&g).await;
    g.tax.drop_send_in(0); // the BEGIN ← lost on its way
    stop(&g).await;
    assert_eq!(
        doc_state_of(pool, "OFFLINE_SESSION_BEGIN").await,
        "SENDING",
        "fixture"
    );
    sent_again_and_delivered(&g).await;
    assert_sent_twice_with_the_same_bytes(
        &g,
        &offline_number_of(pool, "OFFLINE_SESSION_BEGIN").await,
    );
    assert_eq!(projection(pool).await, ("OPENED".to_string(), Some(shift)));
}

/// Case 4b. A shift opened offline, its open lost on its way: sent again; the finalize opens it.
#[tokio::test]
async fn an_offline_shift_open_lost_on_its_way_is_sent_again() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    go_offline(&g, 10).await;
    issue(&g, CASHIER_A, "SHIFT_OPEN", "offline-open", NO_GOODS).await;
    let shift = current(pool).await;
    issue(&g, CASHIER_A, "SELL", "offline-sell-1", CASH_SALE).await;
    link_back(&g).await;
    g.tax.drop_send_in(1); // the BEGIN, the open ← lost on its way
    stop(&g).await;
    assert_eq!(row_state(pool, shift).await, OLPD, "fixture: no escalation");
    sent_again_and_delivered(&g).await;
    assert_sent_twice_with_the_same_bytes(&g, &offline_number(pool, "offline-open").await);
    assert_eq!(projection(pool).await, ("OPENED".to_string(), Some(shift)));
}

/// Case 4c. A Z issued offline, lost on its way: sent again; the shift closes.
#[tokio::test]
async fn an_offline_z_lost_on_its_way_is_sent_again() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    online_shift_then_offline_sales(&g, 1).await;
    let shift = current(pool).await;
    issue(&g, CASHIER_A, "Z_REPORT", "offline-z", NO_GOODS).await;
    link_back(&g).await;
    g.tax.drop_send_in(2); // the BEGIN, the sale, the Z ← lost on its way
    stop(&g).await;
    assert_eq!(row_state(pool, shift).await, CLPD, "fixture: no escalation");
    sent_again_and_delivered(&g).await;
    assert_sent_twice_with_the_same_bytes(&g, &offline_number(pool, "offline-z").await);
    assert_eq!(doc_state(pool, "offline-z").await, "ACK");
    assert_eq!(row_state(pool, shift).await, "CLOSED");
}

/// Case 4d. Two shifts on one day offline, the seam open: shift 1 (open, sale, Z) detached,
/// shift 2 (open, sale) current; the send of shift 1's sale lost on its way: sent again, the
/// drain delivers both shifts — shift 1 closed, shift 2 open and current.
#[tokio::test]
async fn a_document_of_the_detached_shift_lost_on_its_way_is_sent_again() {
    let g = gateway(Seam::Open).await;
    let pool = g.app.db();
    go_offline(&g, 16).await;
    issue(&g, CASHIER_A, "SHIFT_OPEN", "a-open-1", NO_GOODS).await;
    let first = current(pool).await;
    issue(&g, CASHIER_A, "SELL", "a-sell-1", CASH_SALE).await;
    issue(&g, CASHIER_A, "Z_REPORT", "a-z-1", NO_GOODS).await;
    issue(&g, CASHIER_B, "SHIFT_OPEN", "b-open-2", NO_GOODS).await;
    let second = current(pool).await;
    issue(&g, CASHIER_B, "SELL", "b-sell-2", CASH_SALE).await;
    link_back(&g).await;
    g.tax.drop_send_in(2); // the BEGIN, shift 1's open, its sale ← lost on its way
    stop(&g).await;
    assert_eq!(row_state(pool, first).await, CLPD, "fixture: detached");
    assert_eq!(row_state(pool, second).await, OLPD, "fixture");
    assert_eq!(doc_state(pool, "a-sell-1").await, "SENDING", "fixture");
    sent_again_and_delivered(&g).await;
    assert_sent_twice_with_the_same_bytes(&g, &offline_number(pool, "a-sell-1").await);
    assert_eq!(row_state(pool, first).await, "CLOSED");
    assert_eq!(projection(pool).await, ("OPENED".to_string(), Some(second)));
}

// ─── 5. the link down; resends that never left ────────────────────────────────────────

/// Case 5a. The link drops in the middle of the drain and stays down — no send leaves, `lastChk`
/// cannot be asked: every pass asks, learns nothing and does nothing BY ITSELF (no send, the hold
/// as it was, nothing counted against the cap; since bd `PRRO_GATE-e69` step 3 the pass only
/// reports `last_chk_not_asked`, and the supervisor's held-probe tick interrupts the drain on it —
/// `tests/drain_interrupted.rs`). The link returns: the next pass sends at once (the first send
/// never left) and the drain finishes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn while_the_link_is_down_the_passes_do_nothing_and_spend_no_attempt() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    online_shift_then_offline_sales(&g, 3).await;
    link_back(&g).await;
    let relay = accept_and_close_relay().await;
    g.tax.cut_link(2, Some(relay)); // the BEGIN, sale 1; sale 2 never leaves
    stop(&g).await;
    g.tax.last_chk_down(true); // the link is down for asking too

    let before = ledger(pool).await;
    let sends = g.tax.sends();
    let asked = g.tax.last_chks();
    for pass in 1..=3 {
        let resolution = resolver_pass_raw(&g).await.expect("something held");
        assert_kept(&resolution.outcome, |r| {
            matches!(r, KeepReason::Indeterminate { .. })
        });
        assert!(resolution.last_chk_not_asked, "reported, nothing else");
        assert_eq!(g.tax.last_chks(), asked + pass, "pass {pass} asked");
    }
    assert_eq!(g.tax.sends(), sends, "nothing sent");
    assert_eq!(ledger(pool).await, before, "the hold as it was");
    assert_eq!(
        wire_attempts(pool, "offline-sell-2").await,
        1,
        "nothing counted against the cap"
    );

    g.tax.cut_link(0, None);
    g.tax.last_chk_down(false);
    assert_accepted(&resolver_pass(&g).await);
    assert_eq!(wire_attempts(pool, "offline-sell-2").await, 2);
    the_drain_finishes(&g).await;
}

/// Case 5b. `lastChk` answers but every send still goes nowhere: the first send never left, so
/// the first pass sends at once; that resend never leaves either — its own trace row says so
/// (`LocalHandshakeFailure`) — so the next pass, at once too, sends again, and so on. Since bd
/// `PRRO_GATE-e69` step 3 attempts that provably never left are NOT counted against the cap
/// (nothing of them reached the tax service; this pin said the opposite in slice E2): three such
/// resends, the cap untouched. Then the link is half back — sends leave and are lost on their way
/// (they MAY have reached the tax service): those count, and after three of them the cap still
/// holds (`ResendAttemptsSpent`, the register stopped). «Передати ще раз» (part 3, the minimum
/// gap kept) delivers it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resends_that_never_left_wait_no_gap_and_the_cap_still_holds() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    online_shift_then_offline_sales(&g, 3).await;
    link_back(&g).await;
    let relay = accept_and_close_relay().await;
    g.tax.cut_link(2, Some(relay)); // the BEGIN, sale 1; sale 2 and everything after never leave
    stop(&g).await;
    let sends = g.tax.sends();

    for attempt in 2..=4 {
        let outcome = resolver_pass(&g).await;
        assert_kept(&outcome, |r| {
            matches!(r, KeepReason::ResendUnanswered { .. })
        });
        assert_eq!(wire_attempts(pool, "offline-sell-2").await, attempt);
    }
    assert_eq!(
        send_kinds(pool, "offline-sell-2").await,
        vec![
            Some("Transport".to_string()),
            Some("LocalHandshakeFailure".to_string()),
            Some("LocalHandshakeFailure".to_string()),
            Some("LocalHandshakeFailure".to_string()),
        ],
        "each resend keeps its own never-left evidence"
    );
    assert_eq!(g.tax.sends(), sends, "no send reached the tax service");

    // The link half back: each resend leaves and is lost on its way — it may have arrived.
    g.tax.cut_link(0, None);
    for attempt in 5..=7 {
        let_the_window_pass(pool).await;
        g.tax.drop_send_in(0);
        assert_kept(&resolver_pass(&g).await, |r| {
            matches!(r, KeepReason::ResendUnanswered { .. })
        });
        assert_eq!(wire_attempts(pool, "offline-sell-2").await, attempt);
    }
    let_the_window_pass(pool).await;
    let sends = g.tax.sends();
    assert_kept(&resolver_pass(&g).await, |r| {
        matches!(r, KeepReason::ResendAttemptsSpent { used: 3 })
    });
    assert_eq!(g.tax.sends(), sends, "the cap holds: no further send");
    assert_eq!(node_mode(pool).await, "STOP_MODE");

    let report = press(&g).await;
    assert_eq!(report.exit_code, 0, "{report:?}");
    assert!(
        report.stdout[0].contains("sent=wire_attempt_8 "),
        "{report:?}"
    );
    the_drain_finishes(&g).await;
}

// ─── 6. the cap ───────────────────────────────────────────────────────────────────

/// Case 6. The first send and two resends lost again: the resolver stops sending and keeps
/// asking `lastChk` (`ResendAttemptsSpent`, nothing sent, pass after pass); «Передати ще раз»
/// (part 3's action, no cap) delivers it, attempt 4.
#[tokio::test]
async fn after_three_attempts_the_resolver_keeps_asking_and_the_operator_delivers() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    online_shift_then_offline_sales(&g, 3).await;
    link_back(&g).await;
    g.tax.drop_send_in(2); // sale 2 lost on its way
    stop(&g).await;
    for attempt in 2..=3 {
        let_the_window_pass(pool).await;
        g.tax.drop_send_in(0); // lost again
        let outcome = resolver_pass(&g).await;
        assert_kept(&outcome, |r| {
            matches!(r, KeepReason::ResendUnanswered { .. })
        });
        assert_eq!(wire_attempts(pool, "offline-sell-2").await, attempt);
    }
    for _ in 0..2 {
        let_the_window_pass(pool).await;
        let sends = g.tax.sends();
        let asked = g.tax.last_chks();
        assert_kept(&resolver_pass(&g).await, |r| {
            matches!(r, KeepReason::ResendAttemptsSpent { used: 3 })
        });
        assert_eq!(g.tax.sends(), sends, "no fourth attempt");
        assert_eq!(g.tax.last_chks(), asked + 1, "it keeps asking");
    }
    assert_eq!(node_mode(pool).await, "STOP_MODE");

    let_the_window_pass(pool).await;
    let report = press(&g).await;
    assert_eq!(report.exit_code, 0, "{report:?}");
    assert!(
        report.stdout[0].contains("sent=wire_attempt_4 "),
        "{report:?}"
    );
    assert_eq!(wire_attempts(pool, "offline-sell-2").await, 4);
    the_drain_finishes(&g).await;
}

// ─── 7. a definite refusal's hold is never the resolver's ─────────────────────────────

/// Case 7. A definite refusal (`-5`) in the middle of the drain: the register stops, the shift in
/// manual reconciliation. Resolver passes, after the gap: nothing held for the resolver — no
/// `lastChk`, no send, not one row written, the ledger unchanged.
#[tokio::test]
async fn a_definite_refusals_hold_is_left_untouched_by_the_resolver() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    let shift = stopped_online_shift(&g, -5).await;
    assert_eq!(row_state(pool, shift).await, RMR, "fixture");
    let_the_window_pass(pool).await;
    let before = ledger(pool).await;
    let sends = g.tax.sends();
    let asked = g.tax.last_chks();
    let mark = audit_mark(pool).await;
    for _ in 0..2 {
        let pass = resolver_pass_raw(&g).await;
        assert!(pass.is_none(), "nothing held for the resolver: {pass:?}");
    }
    assert_eq!(g.tax.sends(), sends, "nothing sent");
    assert_eq!(g.tax.last_chks(), asked, "nothing asked");
    assert_eq!(ledger(pool).await, before, "nothing changed");
    assert!(audit_since(pool, mark).await.is_empty(), "no row written");
}

// ─── 8. what the resolver still leaves alone ──────────────────────────────────────────

/// Case 8a. A drain hold that boot rebuilt around a lost `node_state` row (its NC-03 mark): not
/// eligible, nothing sent, the ledger unchanged.
#[tokio::test]
async fn a_restored_drain_hold_is_refused_as_before() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    online_shift_then_offline_sales(&g, 2).await;
    link_back(&g).await;
    g.tax.drop_send_in(2);
    stop(&g).await;
    let rid = pending_reservation_hex(pool).await;
    prro::db::repositories::audit_log::append(
        pool,
        "node_state",
        FN,
        "BOOT_LEDGER_WITHOUT_NODE_STATE_RESERVATION_RESTORED",
        prro::db::models::enums::Severity::Critical,
        None,
        Some(&serde_json::json!({ "restored_reservation_id": rid }).to_string()),
    )
    .await
    .unwrap();
    let_the_window_pass(pool).await;
    let before = ledger(pool).await;
    let sends = g.tax.sends();
    match resolver_pass(&g).await {
        HeldOutcome::NotEligible { why } => assert!(why.contains("NC-03"), "{why}"),
        other => panic!("expected not eligible: {other:?}"),
    }
    assert_eq!(g.tax.sends(), sends, "nothing sent");
    assert_eq!(ledger(pool).await, before, "nothing changed");
}

/// The name is historical (a rename is a removal for the test inventory): since the held session END
/// became a hold like any other (2026-12-22) a held END is the resolver's, not the operator's.
///
/// Case 8b. The session's END held (its answer lost): not a drain hold — an ONLINE issuance (no
/// offline number, no session) — and no longer left to the operator: the resolver takes it by its
/// own definition (`held_resolution::is_held_session_end`) and sends it again. The whole of it:
/// `held_session_end.rs`.
#[tokio::test]
async fn a_held_session_end_is_left_to_the_operator_as_before() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    online_shift_then_offline_sales(&g, 1).await;
    link_back(&g).await;
    g.tax.drop_send_in(2); // the BEGIN, the sale, the END ← lost
    let _ = drain_tick(&g).await;
    assert_eq!(
        doc_state_of(pool, "OFFLINE_SESSION_END").await,
        "SENDING",
        "fixture: the END held"
    );
    assert_eq!(node_mode(pool).await, "STOP_MODE", "fixture");
    assert_eq!(projection(pool).await.0, "OPENED", "no shift escalated");
    let_the_window_pass(pool).await;
    let sends = g.tax.sends();
    assert_eq!(
        resolver_pass(&g).await,
        HeldOutcome::Accepted {
            server_fiscal_no: format!("DPS-SFN-{sends}"),
            document_state: "SENT".into(),
        }
    );
    assert_eq!(g.tax.sends(), sends + 1, "sent again, once");
    assert_eq!(doc_state_of(pool, "OFFLINE_SESSION_END").await, "SENT");
    assert_eq!(
        node_mode(pool).await,
        "GOING_ONLINE",
        "the drain finishes it"
    );
}

/// Case 8c. An offline document held outside a session being delivered (its session made
/// `CLOSED` here — no longer the register's live session, so only a broken ledger rests so; since
/// bd `PRRO_GATE-e69` step 3 an `OPEN` session is the drain hold's too, after an interrupted
/// drain): not a drain hold — the resolver refuses to send it (`OfflineOrigin`), nothing sent.
#[tokio::test]
async fn an_offline_hold_outside_the_session_being_delivered_is_not_sent_again() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    online_shift_then_offline_sales(&g, 2).await;
    link_back(&g).await;
    g.tax.drop_send_in(2);
    stop(&g).await;
    sqlx::query(
        "UPDATE offline_sessions SET state = 'CLOSED' WHERE fiscal_number = ? AND state = 'DRAINING'",
    )
    .bind(FN)
    .execute(pool)
    .await
    .unwrap();
    let_the_window_pass(pool).await;
    let sends = g.tax.sends();
    assert_eq!(
        resolver_pass(&g).await,
        HeldOutcome::Kept(KeepReason::ResendNotPermitted {
            why: ResendRefused::OfflineOrigin.to_string()
        })
    );
    assert_eq!(g.tax.sends(), sends, "nothing sent");
    assert_eq!(wire_attempts(pool, "offline-sell-2").await, 1);
}

/// Case 8d. The drain's send of the second sale is answered with an id other than the document's
/// — an answer the gateway cannot use, its own defect suspected: the reservation records a lost
/// answer (`TransientRetry`), but the drain stops as for a person (its shift in manual
/// reconciliation). That is not a drain hold: the resolver sends nothing on the register (as
/// before slice E2 — `OfflineOrigin`) and touches nothing; «Передати ще раз» is the way out —
/// sent, accepted, part 1 returns the shift, the drain finishes.
#[tokio::test]
async fn a_drain_stop_that_sent_a_shift_to_manual_reconciliation_is_left_to_the_operator() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    online_shift_then_offline_sales(&g, 3).await;
    let shift = current(pool).await;
    link_back(&g).await;
    g.tax.answer_another_id_in(2); // the BEGIN, sale 1; sale 2 answered with another id
    stop(&g).await;
    let class: Option<String> = sqlx::query_scalar(
        "SELECT routing_class FROM delivery_reservation \
         WHERE fiscal_number = ? AND apply_state = 'PENDING_APPLY'",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(class.as_deref(), Some("TransientRetry"), "fixture");
    assert_eq!(
        row_state(pool, shift).await,
        RMR,
        "fixture: the drain escalated"
    );
    let_the_window_pass(pool).await;
    let before = ledger(pool).await;
    let sends = g.tax.sends();
    for _ in 0..2 {
        assert_eq!(
            resolver_pass(&g).await,
            HeldOutcome::Kept(KeepReason::ResendNotPermitted {
                why: ResendRefused::OfflineOrigin.to_string()
            })
        );
    }
    assert_eq!(g.tax.sends(), sends, "nothing sent");
    assert_eq!(ledger(pool).await, before, "nothing changed");

    let report = press(&g).await;
    assert_eq!(report.exit_code, 0, "{report:?}");
    assert!(
        report
            .stdout
            .iter()
            .any(|l| l.starts_with("ADMIN_RESUME_DELIVERY OK")),
        "part 1 resumes: {report:?}"
    );
    the_drain_finishes(&g).await;
    assert_eq!(projection(pool).await, ("OPENED".to_string(), Some(shift)));
}

// ─── 9. the online holds, as before ───────────────────────────────────────────────────

/// An online shift and an online sale whose send is lost on its way (`drop` — not taken): the
/// register stops over it.
async fn held_online_sale(g: &Gateway) {
    let pool = g.app.db();
    issue_online(g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
    g.tax.drop_send_in(0);
    drive(g, CASHIER_A, "SELL", "online-sell", CASH_SALE).await;
    assert_eq!(node_mode(pool).await, "STOP_MODE", "fixture: held online");
    assert_eq!(doc_state(pool, "online-sell").await, "SENDING", "fixture");
}

/// The node's chain seed set to `value` (a test's move of the seed away and back).
async fn set_seed(pool: &SqlitePool, value: Option<Vec<u8>>) {
    sqlx::query("UPDATE node_state SET last_known_unsigned_xml_sha256 = ? WHERE fiscal_number = ?")
        .bind(value)
        .bind(FN)
        .execute(pool)
        .await
        .unwrap();
}

/// Case 9a. An online hold's resend still needs the node seed to equal the document's
/// `previous_hash`: the seed moved → refused (`SeedMoved`), nothing sent; the seed back → sent,
/// accepted and converged to `ACK`.
#[tokio::test]
async fn an_online_hold_is_still_resent_only_on_its_own_seed() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    held_online_sale(&g).await;
    let_the_window_pass(pool).await;
    let seed: Option<Vec<u8>> = sqlx::query_scalar(
        "SELECT last_known_unsigned_xml_sha256 FROM node_state WHERE fiscal_number = ?",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap();
    set_seed(pool, Some(vec![0x5A; 32])).await;
    let sends = g.tax.sends();
    assert_eq!(
        resolver_pass(&g).await,
        HeldOutcome::Kept(KeepReason::ResendNotPermitted {
            why: ResendRefused::SeedMoved.to_string()
        })
    );
    assert_eq!(g.tax.sends(), sends, "nothing sent");
    set_seed(pool, seed).await;
    assert_accepted_as(&resolver_pass(&g).await, "ACK");
    assert_eq!(g.tax.sends(), sends + 1);
    assert_eq!(node_mode(pool).await, "ONLINE");
    prro::db::invariant_scan::assert_clean(pool).await;
}

/// Case 9b. An online `SHIFT_CLOSE` is still left to the operator (a shift open and a Z are the
/// resolver's since 2026-12-22 — `held_shift_documents.rs`): taken by the tax service, its answer
/// lost — `lastChk` shows it, yet the resolver neither accepts nor sends it (not eligible), the
/// ledger unchanged.
#[tokio::test]
async fn an_online_shift_document_is_still_left_to_the_operator() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
    g.tax.lose_answer_in(0);
    drive(&g, CASHIER_A, "SHIFT_CLOSE", "online-close", NO_GOODS).await;
    assert_eq!(node_mode(pool).await, "STOP_MODE", "fixture: held online");
    assert_eq!(doc_state(pool, "online-close").await, "SENDING", "fixture");
    let_the_window_pass(pool).await;
    let before = ledger(pool).await;
    let sends = g.tax.sends();
    match resolver_pass(&g).await {
        HeldOutcome::NotEligible { why } => {
            assert!(why.contains("document type is operator-only"), "{why}")
        }
        other => panic!("expected not eligible: {other:?}"),
    }
    assert_eq!(g.tax.sends(), sends, "nothing sent");
    assert_eq!(ledger(pool).await, before, "nothing changed");
}

/// Case 9c. The gap for an online lost answer as before: a pass inside it sends nothing
/// (`ResendTooSoon`); after it the pass sends, accepted, converged.
#[tokio::test]
async fn the_gap_for_an_online_lost_answer_is_kept() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    held_online_sale(&g).await;
    let sends = g.tax.sends();
    let early = resolver_pass(&g).await;
    assert_kept(&early, |r| matches!(r, KeepReason::ResendTooSoon { .. }));
    assert_eq!(g.tax.sends(), sends, "nothing sent inside the gap");
    let_the_window_pass(pool).await;
    assert_accepted_as(&resolver_pass(&g).await, "ACK");
    assert_eq!(g.tax.sends(), sends + 1);
    prro::db::invariant_scan::assert_clean(pool).await;
}
