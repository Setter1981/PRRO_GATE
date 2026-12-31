//! While the tax service cannot be asked, an interrupted drain goes back to selling offline (bd
//! `PRRO_GATE-e69`, step 3): the drain delivering the offline backlog meets a link that is gone in
//! the middle, and instead of a register refusing every sale (`NODE_GOING_ONLINE`, or `STOP_MODE`
//! over a resting hold) the register goes back to `OFFLINE` and its session to `OPEN`; once the
//! tax service answers again, today's rules apply unchanged. The decision is the supervisor's
//! loops' — the real scheduled drain tick and the real held-probe tick
//! (`runtime::supervisor::*_for_testing`) — over the real ingress, write path, drain, resolver
//! and return-online probe, a stub tax service (`tests/drain_stop_common`); made-up names; the
//! ledger oracle clean after every step.

mod admin_ui_common;
mod common;
mod drain_stop_common;

use drain_stop_common::*;
use prro::operator_actions::{self, ActionRequest, Entry};
use prro::runtime::supervisor::{
    drain_tick_for_testing, probe_tick_for_testing, probe_tick_under_shutdown_for_testing,
    HeldProbeLoopForTesting,
};
use sqlx::SqlitePool;

const INTERRUPTED: &str = "OFFLINE_DRAIN_INTERRUPTED";
const ENDED: &str = "OFFLINE_DRAIN_INTERRUPT_ENDED";
const NEEDS_A_PERSON: &str = "HELD_NEEDS_A_PERSON";

/// The ledger oracle: clean.
async fn clean(pool: &SqlitePool) {
    prro::db::invariant_scan::assert_clean(pool).await;
}

/// One scheduled drain pass of the supervisor (its real `drain_tick`, the back-off-gated App
/// entry under it, then the supervisor's own reading of the summary).
async fn supervisor_drain(g: &Gateway) {
    drain_tick_for_testing(&g.app, &g.registry, &[FN.to_string()]).await;
}

/// One pass of the supervisor's return-online probe loop (its real `probe_tick`, above the probe
/// function `run_tick_for_fn`).
async fn supervisor_probe(g: &Gateway) {
    probe_tick_for_testing(&g.app, &g.registry, &[FN.to_string()]).await;
}

const MINUTE: std::time::Duration = std::time::Duration::from_secs(60);

/// A minute goes by for the drain's back-off, then the supervisor's two loops tick, the probe's
/// first or the drain's: both tick once a minute, in an order nothing fixes.
async fn minute_passes(g: &Gateway, probe_first: bool) {
    g.app.advance_drain_backoff_for_testing(FN, MINUTE).await;
    if probe_first {
        supervisor_probe(g).await;
    }
    supervisor_drain(g).await;
    if !probe_first {
        supervisor_probe(g).await;
    }
}

/// One pass of the supervisor's held-probe loop (its real `held_probe_tick`: the resolver's pass
/// under the register's lease, then the supervisor's own reading of it), from a fresh loop state
/// (no back-off carried from an earlier pass: the minutes between passes have gone by).
async fn held_pass(g: &Gateway) {
    let mut held_loop = HeldProbeLoopForTesting::default();
    held_loop.tick(&g.app, &g.registry, &[FN.to_string()]).await;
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

/// The document id (lower hex) of request `idem`.
async fn doc_hex(pool: &SqlitePool, idem: &str) -> String {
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

/// The register's status `attention` (the one projection `GET /v1/status/:fn` serves).
async fn attention(pool: &SqlitePool) -> Vec<String> {
    prro::runtime::ingress::server::build_status(pool, FN, None)
        .await
        .expect("the status")
        .attention
}

/// A sale through the ingress that must be refused (not issued offline): its answer.
async fn refused_sale(g: &Gateway, idem: &str) -> Answer {
    let answer = drive(g, CASHIER_A, "SELL", idem, CASH_SALE).await;
    assert_ne!(answer.code, "OFFLINE_LOCAL_ACK", "{idem}: {answer:?}");
    assert_ne!(answer.status, 200, "{idem}: {answer:?}");
    answer
}

/// The drain finishes through the supervisor's scheduled ticks (at most three): the session
/// closed, the register `ONLINE`, nothing registered twice, the oracle clean.
async fn the_drain_finishes(g: &Gateway) {
    let pool = g.app.db();
    for _ in 0..3 {
        supervisor_drain(g).await;
        clean(pool).await;
        if node_mode(pool).await == "ONLINE" {
            break;
        }
    }
    assert_eq!(node_mode(pool).await, "ONLINE", "the drain finished");
    assert_eq!(
        session_states(pool).await.last().map(String::as_str),
        Some("CLOSED")
    );
    g.tax.assert_nothing_registered_twice();
    clean(pool).await;
}

/// A shift opened online, the link lost, three offline sales `offline-sell-1…3` (with `codes`
/// offline codes); the link back (the probe: `GOING_ONLINE`).
async fn backlog_of_three(g: &Gateway, codes: usize) {
    let pool = g.app.db();
    issue_online(g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
    go_offline(g, codes).await;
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
}

/// The drain's first tick sends the session's BEGIN and the tax service takes it, but its
/// `lastChk` answers without the receipt yet: the BEGIN rests `SENT`, the drain holds as today
/// (`HoldFnDrain`), the register `GOING_ONLINE`, the session `DRAINING`. An explicit drain (the
/// operator's — it touches no back-off).
async fn begin_sent_not_yet_confirmed(g: &Gateway) {
    let pool = g.app.db();
    backlog_of_three(g, 10).await;
    g.tax.last_chk_without_receipt(true);
    let summary = drain_tick(g).await.expect("the drain's first tick");
    assert!(!summary.finalized(), "fixture");
    assert!(!summary.held_because_lastchk_not_asked(), "fixture");
    assert_eq!(begin(pool).await.0, "SENT", "fixture: the BEGIN sent");
    assert_eq!(node_mode(pool).await, "GOING_ONLINE", "fixture");
    assert_eq!(session_states(pool).await, vec!["DRAINING"], "fixture");
    clean(pool).await;
    g.tax.last_chk_without_receipt(false);
}

/// The backlog of three, `how` makes the drain's send of the second sale fail (the BEGIN and the
/// first sale go through), and the drain's tick stops the register over the hold (the classic
/// stop: `STOP_MODE`, the sale `SENDING`, the session `DRAINING`).
async fn held_second_sale(g: &Gateway, codes: usize, how: fn(&TaxService)) {
    let pool = g.app.db();
    backlog_of_three(g, codes).await;
    how(&g.tax);
    stop(g).await;
    assert_eq!(
        doc_state(pool, "offline-sell-2").await,
        "SENDING",
        "fixture"
    );
    assert_eq!(session_states(pool).await, vec!["DRAINING"], "fixture");
    clean(pool).await;
}

fn sale_lost_on_its_way(tax: &TaxService) {
    tax.drop_send_in(2);
}

fn sale_taken_answer_lost(tax: &TaxService) {
    tax.lose_answer_in(2);
}

/// The link goes down (asking too); the supervisor's held-probe pass cannot ask `lastChk` and
/// interrupts the drain stopped over its hold: `OFFLINE`, the session `OPEN`, one Warning row
/// naming the held document. Nothing sent.
async fn interrupted_over_the_hold(g: &Gateway, held_idem: &str) {
    let pool = g.app.db();
    g.tax.last_chk_down(true);
    let sends = g.tax.sends();
    held_pass(g).await;
    assert_eq!(g.tax.sends(), sends, "nothing sent");
    assert_eq!(node_mode(pool).await, "OFFLINE");
    assert_eq!(session_states(pool).await.last().unwrap(), "OPEN");
    let rows = audit_rows(pool, INTERRUPTED).await;
    let last = &rows.last().expect("the interrupt's row").1;
    assert_eq!(last["cause"], "held_lastchk_unreachable");
    assert_eq!(last["mode_from"], "STOP_MODE");
    assert_eq!(
        last["held_document_id"].as_str(),
        Some(doc_hex(pool, held_idem).await.as_str())
    );
    clean(pool).await;
}

/// The link is back (asking and sending), the minimum gap of the first send passed.
async fn link_is_back(g: &Gateway) {
    g.tax.last_chk_down(false);
    g.tax.cut_link(0, None);
    let_the_window_pass(g.app.db()).await;
}

// ─── Part A — no hold: the replay's lastChk cannot be asked ─────────────────────────────────

/// A1. The supervisor's scheduled drain tick: the drain's replay of the `SENT` BEGIN asks
/// `lastChk` and cannot (the link is gone); the drain records what it records today and REPORTS
/// it; the supervisor interrupts: the register `OFFLINE`, the session `OPEN` again (one Warning
/// `OFFLINE_DRAIN_INTERRUPTED`, cause `lastchk_unreachable`). A sale is accepted offline through
/// the ingress, in the SAME session, chained after the backlog's last document. The link back:
/// while the drain is not due (its back-off) the supervisor's probe leaves the register selling
/// offline; once it is, the probe moves it and drains it in the SAME pass — the BEGIN's replay,
/// then every document in order, the new sale included, the END; `ONLINE`; nothing registered
/// twice. (On the code before this slice the sale is refused `NODE_GOING_ONLINE`.)
#[tokio::test]
async fn a1_the_replays_last_chk_unreachable_the_register_sells_offline_in_the_same_session() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    begin_sent_not_yet_confirmed(&g).await;

    g.tax.last_chk_down(true);
    let sends = g.tax.sends();
    supervisor_drain(&g).await;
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
    let interrupted = audit_rows(pool, INTERRUPTED).await;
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

    // While the link stays down an explicit drain does nothing (the register is not
    // GOING_ONLINE).
    let (sends, asked) = (g.tax.sends(), g.tax.last_chks());
    let _ = drain_tick(&g).await.expect("a drain tick while offline");
    assert_eq!((g.tax.sends(), g.tax.last_chks()), (sends, asked));
    assert_eq!(node_mode(pool).await, "OFFLINE");
    clean(pool).await;

    // The link is back. The drain is not due yet (the back-off of the held tick): the
    // supervisor's probe leaves the register selling offline (review round R3)…
    g.tax.last_chk_down(false);
    supervisor_probe(&g).await;
    assert_eq!(
        node_mode(pool).await,
        "OFFLINE",
        "the drain is not due: the probe leaves the register selling offline"
    );
    // …the back-off passes: the probe moves it and drains it in the same pass.
    g.app.advance_drain_backoff_for_testing(FN, MINUTE).await;
    supervisor_probe(&g).await;
    assert_eq!(
        node_mode(pool).await,
        "ONLINE",
        "the probe's pass drains at once"
    );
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

/// A1b. The drain function alone does not interrupt: an explicit drain (the operator's, the App
/// entry over the drain function, under the reconcile mutex) meeting the same unanswerable
/// `lastChk` REPORTS it and holds exactly as before — `GOING_ONLINE`, `DRAINING`, no row, a sale
/// refused `NODE_GOING_ONLINE`. A person is there.
#[tokio::test]
async fn a1b_the_drain_function_alone_reports_and_does_not_interrupt() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    begin_sent_not_yet_confirmed(&g).await;

    g.tax.last_chk_down(true);
    let summary = drain_tick(&g).await.expect("the explicit drain");
    assert!(summary.held_because_lastchk_not_asked(), "reported");
    assert_eq!(summary.held_at_sent(), 1, "held as today");
    assert_eq!(node_mode(pool).await, "GOING_ONLINE");
    assert_eq!(session_states(pool).await, vec!["DRAINING"]);
    assert!(audit_rows(pool, INTERRUPTED).await.is_empty());
    let refused = refused_sale(&g, "offline-sell-4").await;
    assert_eq!(refused.code, "NODE_GOING_ONLINE", "{refused:?}");
    clean(pool).await;
}

/// A2. The replay's `lastChk` IS answered, but not with the receipt yet: the supervisor's tick
/// leaves the drain held exactly as before — no interrupt, the register `GOING_ONLINE` (a sale
/// refused `NODE_GOING_ONLINE`), the session `DRAINING`, the hold counted (the Tier 1 / Tier 2
/// counter) and the scheduled back-off engaged as before.
#[tokio::test]
async fn a2_the_replays_last_chk_answered_not_yet_holds_as_before() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    begin_sent_not_yet_confirmed(&g).await;
    assert_eq!(begin(pool).await.2, 1, "fixture: one hold counted");

    g.tax.last_chk_without_receipt(true);
    supervisor_drain(&g).await;
    assert_eq!(begin(pool).await.2, 2, "counted as before");
    assert_eq!(node_mode(pool).await, "GOING_ONLINE");
    assert_eq!(session_states(pool).await, vec!["DRAINING"]);
    clean(pool).await;
    let asked = g.tax.last_chks();
    supervisor_drain(&g).await;
    assert_eq!(
        g.tax.last_chks(),
        asked,
        "the back-off engaged: the tick skipped"
    );
    assert!(audit_rows(pool, INTERRUPTED).await.is_empty());
    let refused = refused_sale(&g, "offline-sell-4").await;
    assert_eq!(refused.code, "NODE_GOING_ONLINE", "{refused:?}");
    clean(pool).await;

    // The receipt shows: an explicit drain finishes as today.
    g.tax.last_chk_without_receipt(false);
    let _ = drain_tick(&g).await.expect("the drain");
    assert_eq!(node_mode(pool).await, "ONLINE");
    g.tax.assert_nothing_registered_twice();
    clean(pool).await;
}

/// A3. Each condition of the interrupt refuses by its name and changes nothing: I1 no live
/// session, I2 the session's END minted (a row in any state), I3 a shift in manual
/// reconciliation, I4 an unresolved reservation that is not a drain hold / a hold boot restored,
/// I5 a mode it does not leave (`ONLINE`; `STOP_MODE` with no hold).
#[tokio::test]
async fn a3_each_condition_of_the_interrupt_refuses_by_its_name() {
    use prro::services::offline_sync::drain_interrupt::{interrupt, Cause, NotInterrupted};
    async fn refused(g: &Gateway, cause: Cause) -> NotInterrupted {
        let pool = g.app.db();
        let before = ledger(pool).await;
        let mark = audit_mark(pool).await;
        let outcome = interrupt(pool, FN, cause).await.expect("the interrupt");
        assert_eq!(ledger(pool).await, before, "nothing changed");
        assert!(audit_since(pool, mark).await.is_empty(), "no row");
        outcome.expect_err("refused")
    }

    // I5 — ONLINE, and I1 — no live session (an online register has none).
    let g = gateway(Seam::Closed).await;
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
    let r = refused(&g, Cause::LastChkUnreachable).await;
    assert_eq!(r.code(), "NO_LIVE_SESSION", "{r:?}");
    go_offline(&g, 10).await;
    issue(&g, CASHIER_A, "SELL", "offline-sell-1", CASH_SALE).await;
    let r = refused(&g, Cause::LastChkUnreachable).await;
    assert_eq!(
        r,
        NotInterrupted::Mode {
            mode: "OFFLINE".into()
        }
    );

    // I2 — the session's END minted: any row of its END request id counts.
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    begin_sent_not_yet_confirmed(&g).await;
    let session: Vec<u8> = sqlx::query_scalar(
        "SELECT offline_session_id FROM offline_sessions WHERE fiscal_number = ?",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap();
    let session_hex: String = session.iter().map(|b| format!("{b:02x}")).collect();
    let end_key = format!("b10-end-{FN}-{session_hex}");
    // The END's request id is sha256(key)[..16]: planted as a rejected END row.
    let digest: [u8; 32] = <sha2::Sha256 as sha2::Digest>::digest(end_key.as_bytes()).into();
    sqlx::query(
        "INSERT INTO fiscal_documents (document_id, request_id, fiscal_number, shift_id, lnd, \
            doc_type, state, backend_profile_id, transport_profile_id, fs_mode, business_ts, \
            payload_json, payload_sha256_canonical, signed_by_cashier_id) \
         SELECT randomblob(16), ?, fiscal_number, shift_id, 900, 'OFFLINE_SESSION_END', \
            'REJECTED', backend_profile_id, transport_profile_id, 'OFFLINE', business_ts, '{}', \
            payload_sha256_canonical, signed_by_cashier_id \
         FROM fiscal_documents WHERE fiscal_number = ? AND doc_type = 'OFFLINE_SESSION_BEGIN'",
    )
    .bind(&digest[..16])
    .bind(FN)
    .execute(pool)
    .await
    .unwrap();
    let r = refused(&g, Cause::LastChkUnreachable).await;
    assert_eq!(r, NotInterrupted::SessionEndMinted);

    // I3 — a shift in manual reconciliation (a definite refusal escalated it); I4 — the
    // unresolved reservation of that stop is not a drain hold either.
    let g = gateway(Seam::Closed).await;
    let _shift = stopped_online_shift(&g, -5).await;
    let r = refused(&g, Cause::HeldLastChkUnreachable).await;
    assert_eq!(r, NotInterrupted::ManualReconciliation);

    // I4 — a resting hold of an ONLINE document is not a drain hold.
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
    g.tax.drop_send_in(0);
    let _ = drive(&g, CASHIER_A, "SELL", "online-sell", CASH_SALE).await;
    assert_eq!(node_mode(pool).await, "STOP_MODE", "fixture");
    sqlx::query(
        "INSERT INTO offline_sessions (offline_session_id, fiscal_number, state, opened_at) \
         VALUES (randomblob(16), ?, 'OPEN', '2026-12-21T00:00:00Z')",
    )
    .bind(FN)
    .execute(pool)
    .await
    .unwrap();
    let r = refused(&g, Cause::HeldLastChkUnreachable).await;
    assert_eq!(r, NotInterrupted::ReservationNotADrainHold);

    // I4 — a drain hold boot restored (NC-03), and I5 — STOP_MODE without a hold.
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    held_second_sale(&g, 10, sale_lost_on_its_way).await;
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
    let r = refused(&g, Cause::HeldLastChkUnreachable).await;
    assert_eq!(r, NotInterrupted::RestoredHold);
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    begin_sent_not_yet_confirmed(&g).await;
    sqlx::query("UPDATE node_state SET mode = 'STOP_MODE' WHERE fiscal_number = ?")
        .bind(FN)
        .execute(pool)
        .await
        .unwrap();
    let r = refused(&g, Cause::LastChkUnreachable).await;
    assert_eq!(
        r,
        NotInterrupted::Mode {
            mode: "STOP_MODE".into()
        }
    );
}

/// Whether the tax service reports the register online (`statusRro`).
async fn online_there(g: &Gateway) -> bool {
    use prro::transports::dps::channel::DpsChannel;
    g.tax
        .status_rro(&fn_sign())
        .await
        .expect("statusRro")
        .online
}

/// A4. The tax service answers `statusRro` as the real one does (live experiment E19): the
/// register is not online there from the session's BEGIN until its END. The drain sends the
/// BEGIN, the tax service takes it, the link drops before its `lastChk`: interrupted — `OFFLINE`,
/// the session `OPEN`, the BEGIN `SENT` — and the register sells on. The link back, the
/// supervisor's OWN ticks finish: the probe reads "not online" as its own session held there and
/// moves the register, the drain delivers the rest and the END; `ONLINE`, the session `CLOSED`,
/// nothing registered twice. (Before: `dps_reports_offline` on every tick, for ever.)
#[tokio::test]
async fn a4_the_tax_service_says_not_online_while_it_holds_the_session_and_the_probe_returns() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    g.tax.status_tells_the_session();
    backlog_of_three(&g, 10).await;
    assert!(online_there(&g).await, "no session there yet");

    // The drain: the BEGIN taken, its `lastChk` cannot be asked.
    g.tax.last_chk_down(true);
    supervisor_drain(&g).await;
    assert_eq!(g.tax.accepted().len(), 2, "the online open and the BEGIN");
    assert_eq!(begin(pool).await.0, "SENT");
    assert_eq!(node_mode(pool).await, "OFFLINE");
    assert_eq!(session_states(pool).await, vec!["OPEN"]);
    let interrupted = audit_rows(pool, INTERRUPTED).await;
    assert_eq!(interrupted.len(), 1, "{interrupted:?}");
    assert_eq!(interrupted[0].1["cause"], "lastchk_unreachable");
    assert!(interrupted[0].1["held_document_id"].is_null());
    issue(&g, CASHIER_A, "SELL", "offline-sell-4", CASH_SALE).await;
    clean(pool).await;

    // The link is back; the drain's back-off passes; the supervisor's own ticks.
    g.tax.last_chk_down(false);
    assert!(!online_there(&g).await, "it holds the session: not online");
    g.app
        .advance_drain_backoff_for_testing(FN, std::time::Duration::from_secs(60))
        .await;
    supervisor_probe(&g).await;
    // The probe drains the register it moved in the same pass (`supervisor::drain_register`):
    // the register is past `GOING_ONLINE` already when the probe's tick returns.
    assert_eq!(
        node_mode(pool).await,
        "ONLINE",
        "the session held there is the register's own, and the probe's pass delivered it"
    );
    let last = audit_rows(pool, "RETURN_ONLINE_PROBE_SUCCESS")
        .await
        .pop()
        .expect("the success row")
        .1;
    assert_eq!(last["dps_online"], false, "{last}");
    assert_eq!(
        last["own_session_held_by_tax_service"], interrupted[0].1["offline_session_id"],
        "{last}"
    );
    clean(pool).await;
    supervisor_drain(&g).await;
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
    assert_eq!(accepted[1..=5].to_vec(), order, "delivered in order");
    assert_eq!(accepted.len(), 7, "the online open, five offline, the END");
    assert!(online_there(&g).await, "the END taken: online there");
    g.tax.assert_nothing_registered_twice();
    clean(pool).await;
}

// ─── Part B — a resting hold ──────────────────────────────────────────────────────────────

/// B1. The drain's send of the second sale is lost on its way (NOT taken) and the register stops
/// over the hold; the tax service cannot be asked: ONE supervisor held-probe pass and the register
/// sells offline with the hold resting (`attention` names it; the probe skips it). Three sales,
/// chained after the backlog's last issued document. The link back: the next pass restores the
/// stop first (`OFFLINE_DRAIN_INTERRUPT_ENDED`), `lastChk` shows the predecessor, the SAME bytes
/// go out again and are accepted; the drain delivers everything — the three sales after the old
/// backlog — the END, `ONLINE`.
#[tokio::test]
async fn b1_a_lost_send_with_the_tax_service_unreachable_sells_offline_then_heals() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    held_second_sale(&g, 10, sale_lost_on_its_way).await;
    let stopped = attention(pool).await;
    assert!(
        stopped.contains(&"WAITS_TAX_SERVICE".to_string())
            && !stopped.contains(&"NODE_STOP_MODE".to_string()),
        "the service settles the hold by itself: {stopped:?}"
    );
    interrupted_over_the_hold(&g, "offline-sell-2").await;
    let status = attention(pool).await;
    assert!(
        status.contains(&"DELIVERY_HELD_SELLING_OFFLINE".to_string()),
        "{status:?}"
    );
    assert!(
        !status.contains(&"NODE_STOP_MODE".to_string()),
        "{status:?}"
    );
    assert!(
        !status.contains(&"WAITS_TAX_SERVICE".to_string()),
        "the register sells: it is not the register that waits, {status:?}"
    );

    for i in 4..=6 {
        issue(
            &g,
            CASHIER_A,
            "SELL",
            &format!("offline-sell-{i}"),
            CASH_SALE,
        )
        .await;
        clean(pool).await;
    }
    let (last_unsigned, _, _) = chain_of(pool, "offline-sell-3").await;
    let (_, previous, _) = chain_of(pool, "offline-sell-4").await;
    assert_eq!(previous, last_unsigned, "chained after the last issued one");
    assert_eq!(
        doc_state(pool, "offline-sell-2").await,
        "SENDING",
        "the hold rests"
    );

    // The link back; the probe skips the register (the hold's completion moves it).
    link_is_back(&g).await;
    let probe = prro::services::offline_sync::return_online_probe::run_tick_for_fn(
        pool,
        &*g.tax,
        FN,
        &fn_sign(),
    )
    .await
    .expect("the probe");
    assert!(
        matches!(
            probe,
            prro::services::offline_sync::return_online_probe::TickOutcome::Skipped {
                reason: prro::services::offline_sync::return_online_probe::SkipReason::DeliveryHeld,
                ..
            }
        ),
        "{probe:?}"
    );
    assert_eq!(node_mode(pool).await, "OFFLINE");
    let sends = g.tax.sends();
    held_pass(&g).await;
    assert_eq!(g.tax.sends(), sends + 1, "sent once more");
    let ended = audit_rows(pool, ENDED).await;
    assert_eq!(ended.len(), 1, "{ended:?}");
    assert_eq!(ended[0].1["by"], "system:held-resolver");
    assert_eq!(node_mode(pool).await, "GOING_ONLINE");
    let id = offline_number(pool, "offline-sell-2").await;
    let both = g.tax.sent_with(&id);
    assert_eq!(both.len(), 2);
    assert_eq!(both[0].check_sign, both[1].check_sign, "the same bytes");
    clean(pool).await;

    the_drain_finishes(&g).await;
    let mut order = Vec::new();
    for i in 1..=6 {
        let idem = format!("offline-sell-{i}");
        assert_eq!(doc_state(pool, &idem).await, "ACK", "{idem}");
        order.push(offline_number(pool, &idem).await);
    }
    let accepted = g.tax.accepted();
    let position = |id: &String| accepted.iter().position(|a| a == id).unwrap();
    let positions: Vec<usize> = order.iter().map(position).collect();
    let mut sorted = positions.clone();
    sorted.sort_unstable();
    assert_eq!(positions, sorted, "in order: {accepted:?}");
}

/// B2. The same, but the tax service DID take the sale (its answer lost): after the link is
/// back the pass restores the stop and accepts it from `lastChk` — nothing sent; the drain
/// finishes.
#[tokio::test]
async fn b2_a_lost_answer_the_tax_service_took_is_accepted_from_last_chk() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    held_second_sale(&g, 10, sale_taken_answer_lost).await;
    interrupted_over_the_hold(&g, "offline-sell-2").await;
    issue(&g, CASHIER_A, "SELL", "offline-sell-4", CASH_SALE).await;
    clean(pool).await;
    link_is_back(&g).await;
    let sends = g.tax.sends();
    held_pass(&g).await;
    assert_eq!(g.tax.sends(), sends, "nothing sent");
    assert_eq!(node_mode(pool).await, "GOING_ONLINE");
    assert_eq!(audit_rows(pool, ENDED).await.len(), 1);
    the_drain_finishes(&g).await;
    assert_eq!(doc_state(pool, "offline-sell-4").await, "ACK");
}

/// B3. A flapping link: unreachable → interrupted → reachable, the resend lost → stopped (the
/// classic stop, no sale) → unreachable → interrupted again → reachable → healed. Sales accepted
/// in every interrupted stretch.
#[tokio::test]
async fn b3_a_flapping_link_interrupts_stops_and_interrupts_again_then_heals() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    held_second_sale(&g, 10, sale_lost_on_its_way).await;
    interrupted_over_the_hold(&g, "offline-sell-2").await;
    issue(&g, CASHIER_A, "SELL", "offline-sell-4", CASH_SALE).await;
    clean(pool).await;

    link_is_back(&g).await;
    g.tax.drop_send_in(0); // the resend lost on its way
    held_pass(&g).await;
    assert_eq!(node_mode(pool).await, "STOP_MODE", "the classic stop");
    let _ = refused_sale(&g, "offline-sell-5").await;
    clean(pool).await;

    interrupted_over_the_hold(&g, "offline-sell-2").await;
    assert_eq!(audit_rows(pool, INTERRUPTED).await.len(), 2);
    issue(&g, CASHIER_A, "SELL", "offline-sell-6", CASH_SALE).await;
    clean(pool).await;

    link_is_back(&g).await;
    held_pass(&g).await;
    assert_eq!(node_mode(pool).await, "GOING_ONLINE", "healed");
    the_drain_finishes(&g).await;
    for idem in ["offline-sell-4", "offline-sell-6"] {
        assert_eq!(doc_state(pool, idem).await, "ACK", "{idem}");
    }
}

/// B4. Attempts that provably never left do not spend the resolver's cap: the link cut for sends
/// (the request never written), `lastChk` answering — five resends in a row, every one at once,
/// none counted; the link back, the resolver itself delivers it (attempt 7). (Attempts that MAY
/// have left still count — the cap, then stopped, «Передати ще раз» delivers:
/// `drain_hold_auto_resend::resends_that_never_left_wait_no_gap_and_the_cap_still_holds`.)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn b4_attempts_that_never_left_do_not_spend_the_cap() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    backlog_of_three(&g, 10).await;
    let relay = accept_and_close_relay().await;
    g.tax.cut_link(2, Some(relay));
    stop(&g).await;
    clean(pool).await;
    for attempt in 2..=6 {
        held_pass(&g).await;
        assert_eq!(wire_attempts(pool, "offline-sell-2").await, attempt);
        assert_eq!(node_mode(pool).await, "STOP_MODE", "asked: today's rules");
        clean(pool).await;
    }
    g.tax.cut_link(0, None);
    held_pass(&g).await;
    assert_eq!(wire_attempts(pool, "offline-sell-2").await, 7);
    assert_eq!(
        node_mode(pool).await,
        "GOING_ONLINE",
        "delivered by the resolver"
    );
    the_drain_finishes(&g).await;
}

/// B5. The tax service answers what does not heal: an unknown tip → the stop restored and kept,
/// no sale; a definite refusal of the resend → the stop kept; «Передати ще раз» (the cause
/// removed) works as today.
#[tokio::test]
async fn b5_an_answer_that_does_not_heal_leaves_the_register_stopped() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    held_second_sale(&g, 10, sale_lost_on_its_way).await;
    interrupted_over_the_hold(&g, "offline-sell-2").await;

    // An unknown tip: the latest check is nothing of this register's.
    link_is_back(&g).await;
    g.tax.show_a_foreign_check();
    let sends = g.tax.sends();
    held_pass(&g).await;
    assert_eq!(g.tax.sends(), sends, "nothing sent");
    assert_eq!(node_mode(pool).await, "STOP_MODE");
    let _ = refused_sale(&g, "offline-sell-4").await;
    clean(pool).await;

    // The predecessor shows again; the resend definitely refused: stopped.
    g.tax
        .show_as_latest(&offline_number(pool, "offline-sell-1").await);
    g.tax.reject_send_in(0);
    held_pass(&g).await;
    assert_eq!(node_mode(pool).await, "STOP_MODE");
    assert_eq!(doc_state(pool, "offline-sell-2").await, "SENDING");
    clean(pool).await;

    // «Передати ще раз», the cause removed.
    let_the_window_pass(pool).await;
    let report = press(&g).await;
    assert_eq!(report.exit_code, 0, "{report:?}");
    the_drain_finishes(&g).await;
}

/// One press of «Передати ще раз» through the service's runner.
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

/// One ruling through the service's runner.
async fn rule(
    g: &Gateway,
    resolution: &str,
    number: Option<String>,
) -> operator_actions::ActionReport {
    let action = ActionRequest::ResolveOperatorPending {
        fiscal_number: FN.into(),
        reservation_id: pending_reservation_hex(g.app.db()).await,
        resolution: resolution.into(),
        accepted_fiscal_number: number,
        mac_seed: None,
    }
    .parse()
    .unwrap();
    let result = runner(g)
        .run_in_service(action, Entry::ControlChannel)
        .await;
    let report = operator_actions::report("resolve-operator-pending", &result);
    eprintln!("TRACE ruling {resolution}: {report:?}");
    report
}

/// B6a. Interrupted with the hold: «Передати ще раз» restores the stop first (by the operator)
/// and then works as on a classic stop — sent, accepted, the drain finishes.
#[tokio::test]
async fn b6a_retry_delivery_on_an_interrupted_drain_restores_the_stop_first() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    held_second_sale(&g, 10, sale_lost_on_its_way).await;
    interrupted_over_the_hold(&g, "offline-sell-2").await;
    issue(&g, CASHIER_A, "SELL", "offline-sell-4", CASH_SALE).await;
    link_is_back(&g).await;
    let report = press(&g).await;
    assert_eq!(report.exit_code, 0, "{report:?}");
    let ended = audit_rows(pool, ENDED).await;
    assert_eq!(ended.len(), 1, "{ended:?}");
    assert_eq!(ended[0].1["by"], "operator");
    assert_eq!(node_mode(pool).await, "GOING_ONLINE");
    the_drain_finishes(&g).await;
    assert_eq!(doc_state(pool, "offline-sell-4").await, "ACK");
}

/// B6b. Interrupted with the hold (the tax service took the sale): the `Accepted` ruling with the
/// tax service's number — the stop restored first, the number checked with the tax service as on
/// a classic stop, accepted; the drain finishes.
#[tokio::test]
async fn b6b_an_accepted_ruling_on_an_interrupted_drain_restores_the_stop_first() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    held_second_sale(&g, 10, sale_taken_answer_lost).await;
    interrupted_over_the_hold(&g, "offline-sell-2").await;
    issue(&g, CASHIER_A, "SELL", "offline-sell-4", CASH_SALE).await;
    link_is_back(&g).await;
    let number = offline_number(pool, "offline-sell-2").await;
    let report = rule(&g, "accepted", Some(number)).await;
    assert_eq!(report.exit_code, 0, "{report:?}");
    assert_eq!(audit_rows(pool, ENDED).await.len(), 1);
    assert_eq!(node_mode(pool).await, "GOING_ONLINE");
    the_drain_finishes(&g).await;
}

/// The not-accepted ruling's outcome on the register: the held sale's state, the node, the
/// projection, and the states of the documents after it.
async fn not_accepted_outcome(
    g: &Gateway,
    after: &[&str],
) -> (String, String, String, Vec<String>) {
    let pool = g.app.db();
    let_the_window_pass(pool).await;
    let report = rule(g, "not-accepted-offline", None).await;
    assert_eq!(report.exit_code, 0, "{report:?}");
    clean(pool).await;
    let mut states = Vec::new();
    for idem in after {
        states.push(doc_state(pool, idem).await);
    }
    (
        doc_state(pool, "offline-sell-2").await,
        node_mode(pool).await,
        projection(pool).await.0,
        states,
    )
}

/// B6c. The not-accepted ruling on an interrupted drain: the stop restored first, then the same
/// outcome as the same ruling on a classic stop — and the successors cancelled INCLUDE the sales
/// made while the drain was interrupted (they chained after the document ruled out).
#[tokio::test]
async fn b6c_a_not_accepted_ruling_cancels_the_sales_made_while_interrupted_too() {
    // On a classic stop.
    let classic = gateway(Seam::Closed).await;
    held_second_sale(&classic, 10, sale_lost_on_its_way).await;
    link_is_back(&classic).await;
    let on_classic = not_accepted_outcome(&classic, &["offline-sell-3"]).await;

    // On an interrupted drain, with two sales made meanwhile.
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    held_second_sale(&g, 10, sale_lost_on_its_way).await;
    interrupted_over_the_hold(&g, "offline-sell-2").await;
    issue(&g, CASHIER_A, "SELL", "offline-sell-4", CASH_SALE).await;
    issue(&g, CASHIER_A, "SELL", "offline-sell-5", CASH_SALE).await;
    link_is_back(&g).await;
    let on_interrupted =
        not_accepted_outcome(&g, &["offline-sell-3", "offline-sell-4", "offline-sell-5"]).await;
    assert_eq!(
        audit_rows(pool, ENDED).await.len(),
        1,
        "the stop restored first"
    );
    assert_eq!(
        (&on_interrupted.0, &on_interrupted.1, &on_interrupted.2),
        (&on_classic.0, &on_classic.1, &on_classic.2),
        "the same outcome as on a classic stop"
    );
    assert_eq!(on_classic.3, vec!["CANCELLED"]);
    assert_eq!(
        on_interrupted.3,
        vec!["CANCELLED", "CANCELLED", "CANCELLED"],
        "the sales made while interrupted cancelled too"
    );
}

/// B7. While the hold rests and the register sells offline: the probe skips it (no row, no wire
/// call) and the operator's go-online is refused `DELIVERY_HELD` — nothing moves. The drain's new
/// prerequisite in a FORCED state (the register put to `GOING_ONLINE` by hand with the hold
/// resting): skipped `OFFLINE_DRAIN_SKIPPED_HOLD_RESTS`, no send, no shift escalated.
#[tokio::test]
async fn b7_nothing_but_the_completion_takes_the_register_back_online() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    held_second_sale(&g, 10, sale_lost_on_its_way).await;
    let shift = current(pool).await;
    interrupted_over_the_hold(&g, "offline-sell-2").await;
    g.tax.last_chk_down(false);
    let before = ledger(pool).await;
    let mark = audit_mark(pool).await;
    for _ in 0..3 {
        let probe = prro::services::offline_sync::return_online_probe::run_tick_for_fn(
            pool,
            &*g.tax,
            FN,
            &fn_sign(),
        )
        .await
        .expect("the probe");
        assert!(format!("{probe:?}").contains("DeliveryHeld"), "{probe:?}");
    }
    assert!(audit_since(pool, mark).await.is_empty(), "no row per tick");
    let action = ActionRequest::GoOnline {
        fiscal_number: FN.into(),
        reason: "the link is back".into(),
    }
    .parse()
    .unwrap();
    let result = runner(&g)
        .run_in_service(action, Entry::ControlChannel)
        .await;
    let report = operator_actions::report("go-online", &result);
    assert_eq!(report.exit_code, 64, "{report:?}");
    assert!(
        format!("{report:?}").contains("DELIVERY_HELD"),
        "{report:?}"
    );
    assert_eq!(ledger(pool).await, before, "nothing moved");
    clean(pool).await;

    // The forced state: GOING_ONLINE with the hold resting.
    sqlx::query("UPDATE node_state SET mode = 'GOING_ONLINE' WHERE fiscal_number = ?")
        .bind(FN)
        .execute(pool)
        .await
        .unwrap();
    let sends = g.tax.sends();
    let summary = drain_tick(&g).await.expect("the drain");
    assert_eq!(summary.backlog_size_before(), 0, "skipped");
    assert_eq!(g.tax.sends(), sends, "no send");
    assert_eq!(
        audit_rows(pool, "OFFLINE_DRAIN_SKIPPED_HOLD_RESTS")
            .await
            .len(),
        1
    );
    assert_eq!(row_state(pool, shift).await, "OPENED", "no shift escalated");
    assert!(audit_rows(pool, HALTED).await.is_empty());
    assert_eq!(session_states(pool).await, vec!["OPEN"]);
}

/// B8. A restart in the interrupted state: boot restores the classic stop BEFORE its
/// per-register loop (`by: boot`) — nothing sent, the held sale still `SENDING` (no
/// `Sending → ErrorRetryable` over the hold), no stuck-document alarm, the oracle clean; the
/// register sells offline again after the first resolver tick that cannot ask (boot cannot know
/// whether the tax service can be asked).
#[tokio::test]
async fn b8_a_restart_in_the_interrupted_state_restores_the_stop_then_the_resolver_interrupts() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    held_second_sale(&g, 10, sale_lost_on_its_way).await;
    interrupted_over_the_hold(&g, "offline-sell-2").await;
    issue(&g, CASHIER_A, "SELL", "offline-sell-4", CASH_SALE).await;
    let sends = g.tax.sends();
    g.app.reconcile_pending().await.expect("boot");
    assert_eq!(g.tax.sends(), sends, "boot sends nothing");
    assert_eq!(node_mode(pool).await, "STOP_MODE");
    assert_eq!(doc_state(pool, "offline-sell-2").await, "SENDING");
    let ended = audit_rows(pool, ENDED).await;
    assert_eq!(ended.len(), 1, "{ended:?}");
    assert_eq!(ended[0].1["by"], "boot");
    assert!(audit_rows(pool, "BOOT_RESUME_SENDING_TO_ERROR_RETRYABLE")
        .await
        .is_empty());
    assert_eq!(
        prro::services::reconciliation::boot_phase::run_stuck_doc_guard(pool, FN)
            .await
            .unwrap(),
        0,
        "no stuck-document alarm"
    );
    clean(pool).await;

    // The first resolver tick that cannot ask: selling offline again.
    held_pass(&g).await;
    assert_eq!(node_mode(pool).await, "OFFLINE");
    issue(&g, CASHIER_A, "SELL", "offline-sell-5", CASH_SALE).await;
    clean(pool).await;
}

/// B9. The offline limits still bite while interrupted: the 36-hour session limit is counted from
/// the session's own start (the interrupt does not touch `opened_at`; the write path's clock), and
/// the codes run out.
#[tokio::test]
async fn b9_the_offline_limits_still_bite_while_interrupted() {
    // The codes: seven — the BEGIN and three sales took four; one sale more, and the last two are
    // the close's reserve (T2): the next sale refused.
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    held_second_sale(&g, 7, sale_lost_on_its_way).await;
    let opened_before: String =
        sqlx::query_scalar("SELECT opened_at FROM offline_sessions WHERE fiscal_number = ?")
            .bind(FN)
            .fetch_one(pool)
            .await
            .unwrap();
    interrupted_over_the_hold(&g, "offline-sell-2").await;
    let opened_after: String =
        sqlx::query_scalar("SELECT opened_at FROM offline_sessions WHERE fiscal_number = ?")
            .bind(FN)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(opened_after, opened_before, "the session's own start");
    issue(&g, CASHIER_A, "SELL", "offline-sell-4", CASH_SALE).await;
    let refused = refused_sale(&g, "offline-sell-5").await;
    assert_eq!(refused.code, "OFFLINE_CODE_RESERVE_HELD", "{refused:?}");
    clean(pool).await;

    // The 36 hours, counted from the session's start.
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    held_second_sale(&g, 10, sale_lost_on_its_way).await;
    interrupted_over_the_hold(&g, "offline-sell-2").await;
    let long_ago = (chrono::Utc::now() - chrono::Duration::hours(37)).to_rfc3339();
    sqlx::query("UPDATE offline_sessions SET opened_at = ? WHERE fiscal_number = ?")
        .bind(&long_ago)
        .bind(FN)
        .execute(pool)
        .await
        .unwrap();
    let refused = refused_sale(&g, "offline-sell-4").await;
    assert_eq!(
        refused.code, "OFFLINE_SESSION_LIMIT_EXCEEDED",
        "{refused:?}"
    );
    clean(pool).await;
}

/// B10. The hold on the session's BEGIN (the drain's first send lost): interrupted, a sale
/// accepted (the BEGIN is issued — its delivery held), healed: the BEGIN sent again, the drain
/// finishes.
#[tokio::test]
async fn b10_the_hold_on_the_session_begin() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    backlog_of_three(&g, 10).await;
    g.tax.drop_send_in(0); // the BEGIN ← lost on its way
    stop(&g).await;
    assert_eq!(begin(pool).await.0, "SENDING", "fixture");
    g.tax.last_chk_down(true);
    held_pass(&g).await;
    assert_eq!(node_mode(pool).await, "OFFLINE");
    issue(&g, CASHIER_A, "SELL", "offline-sell-4", CASH_SALE).await;
    clean(pool).await;
    link_is_back(&g).await;
    held_pass(&g).await;
    assert_eq!(node_mode(pool).await, "GOING_ONLINE");
    the_drain_finishes(&g).await;
    assert_eq!(begin(pool).await.0, "ACK");
    assert_eq!(doc_state(pool, "offline-sell-4").await, "ACK");
}

/// B11. Two shifts on one day offline (the seam open): the detached shift's sale held,
/// interrupted, a sale of the current shift accepted, healed; the drain delivers both shifts.
#[tokio::test]
async fn b11_the_detached_shifts_document_held_interrupted_and_healed() {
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
    assert_eq!(doc_state(pool, "a-sell-1").await, "SENDING", "fixture");
    clean(pool).await;
    interrupted_over_the_hold(&g, "a-sell-1").await;
    issue(&g, CASHIER_B, "SELL", "b-sell-3", CASH_SALE).await;
    clean(pool).await;
    link_is_back(&g).await;
    held_pass(&g).await;
    assert_eq!(node_mode(pool).await, "GOING_ONLINE");
    the_drain_finishes(&g).await;
    assert_eq!(row_state(pool, first).await, "CLOSED");
    assert_eq!(projection(pool).await, ("OPENED".to_string(), Some(second)));
    assert_eq!(doc_state(pool, "b-sell-3").await, "ACK");
}

/// B13. The oracle's new arm is exact: the interrupted state is clean, and a deliberately wrong
/// ledger next to it is reported (`StuckSending`) — the held document made an online shift
/// document (an online SALE is sold over: clean); the held document's session no longer `OPEN`
/// while the node is `OFFLINE`.
#[tokio::test]
async fn b13_the_oracle_reports_a_held_send_outside_the_interrupted_state() {
    use prro::db::invariant_scan::{scan, Violation};
    async fn stuck(pool: &SqlitePool) -> bool {
        scan(pool)
            .await
            .unwrap()
            .iter()
            .any(|v| matches!(v, Violation::StuckSending { .. }))
    }
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    held_second_sale(&g, 10, sale_lost_on_its_way).await;
    interrupted_over_the_hold(&g, "offline-sell-2").await;
    assert!(!stuck(pool).await, "the interrupted state is clean");
    let held = doc_hex(pool, "offline-sell-2").await;

    // Not offline-origin.
    let number: Option<i64> = sqlx::query_scalar(
        "SELECT offline_fiscal_no FROM fiscal_documents WHERE lower(hex(document_id)) = ?",
    )
    .bind(&held)
    .fetch_one(pool)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE fiscal_documents SET offline_fiscal_no = NULL WHERE lower(hex(document_id)) = ?",
    )
    .bind(&held)
    .execute(pool)
    .await
    .unwrap();
    assert!(
        !stuck(pool).await,
        "an online sale the register sells offline over is clean"
    );
    sqlx::query(
        "UPDATE fiscal_documents SET doc_type = 'SHIFT_CLOSE' WHERE lower(hex(document_id)) = ?",
    )
    .bind(&held)
    .execute(pool)
    .await
    .unwrap();
    assert!(
        stuck(pool).await,
        "an online shift document under OFFLINE is stuck"
    );
    sqlx::query(
        "UPDATE fiscal_documents SET offline_fiscal_no = ?, doc_type = 'SELL' \
         WHERE lower(hex(document_id)) = ?",
    )
    .bind(number)
    .bind(&held)
    .execute(pool)
    .await
    .unwrap();
    assert!(!stuck(pool).await, "clean again");

    // Its session not OPEN.
    sqlx::query("UPDATE offline_sessions SET state = 'DRAINING' WHERE fiscal_number = ?")
        .bind(FN)
        .execute(pool)
        .await
        .unwrap();
    assert!(
        stuck(pool).await,
        "an OFFLINE node over a DRAINING session's hold is stuck"
    );

    // R5 — the marks (audit rows cannot be taken back: one register each): a hold boot
    // restored (NC-03); a person's verdict over the hold (R1: the resolver's mark, or a definite
    // refusal of a resend).
    for mark in ["nc03", "person", "resend_refused"] {
        let g = gateway(Seam::Closed).await;
        let pool = g.app.db();
        held_second_sale(&g, 10, sale_lost_on_its_way).await;
        interrupted_over_the_hold(&g, "offline-sell-2").await;
        assert!(!stuck(pool).await, "{mark}: the interrupted state is clean");
        let rid = pending_reservation_hex(pool).await;
        let (entity_type, entity_id, event, payload) = match mark {
            "nc03" => (
                "node_state",
                FN.to_string(),
                "BOOT_LEDGER_WITHOUT_NODE_STATE_RESERVATION_RESTORED",
                serde_json::json!({ "restored_reservation_id": rid }),
            ),
            "person" => (
                "delivery_reservation",
                rid.clone(),
                "HELD_NEEDS_A_PERSON",
                serde_json::json!({ "reservation_id": rid }),
            ),
            _ => (
                "delivery_reservation",
                rid.clone(),
                "HELD_RESEND_RESULT",
                serde_json::json!({ "reservation_id": rid, "verdict": "Refused" }),
            ),
        };
        prro::db::repositories::audit_log::append(
            pool,
            entity_type,
            &entity_id,
            event,
            prro::db::models::enums::Severity::Warning,
            None,
            Some(&payload.to_string()),
        )
        .await
        .unwrap();
        assert!(stuck(pool).await, "{mark}: stuck");
    }

    // R5 — holds production never interrupts, put OFFLINE over an OPEN session by hand: a hold
    // that is not transient (an unreadable `-4` answer, `ProbeRequired`); a transient hold whose
    // drain stop sent the shift to manual reconciliation (an answer with another number).
    for case in ["not_transient", "manual_reconciliation"] {
        let g = gateway(Seam::Closed).await;
        let pool = g.app.db();
        backlog_of_three(&g, 10).await;
        match case {
            "not_transient" => g.tax.reject_send_with(2, -4),
            _ => g.tax.answer_another_id_in(2),
        }
        stop(&g).await;
        let (class, shift_rmr): (Option<String>, bool) = sqlx::query_as(
            "SELECT dr.routing_class, EXISTS(SELECT 1 FROM shifts \
                     WHERE fiscal_number = dr.fiscal_number AND state = ?) \
             FROM delivery_reservation dr WHERE dr.fiscal_number = ? \
               AND dr.apply_state = 'PENDING_APPLY'",
        )
        .bind(RMR)
        .bind(FN)
        .fetch_one(pool)
        .await
        .unwrap();
        match case {
            "not_transient" => {
                assert_ne!(class.as_deref(), Some("TransientRetry"), "fixture");
                assert!(!shift_rmr, "fixture");
            }
            _ => {
                assert_eq!(class.as_deref(), Some("TransientRetry"), "fixture");
                assert!(shift_rmr, "fixture");
            }
        }
        sqlx::query("UPDATE node_state SET mode = 'OFFLINE' WHERE fiscal_number = ?")
            .bind(FN)
            .execute(pool)
            .await
            .unwrap();
        sqlx::query("UPDATE offline_sessions SET state = 'OPEN' WHERE fiscal_number = ?")
            .bind(FN)
            .execute(pool)
            .await
            .unwrap();
        assert!(stuck(pool).await, "{case}: stuck");
    }
}

// ─── Review round — R1: a person's verdict ends the interrupts for that hold ─────────────────

/// R1a. B5's shape, the link dropped AFTER its stop: the tax service answered with a verdict
/// for a person (a foreign tip; a definite refusal of the resend) and the register is stopped;
/// the link drops — the resolver's tick that cannot ask does NOT interrupt
/// (`HOLD_NEEDS_A_PERSON`): the register stays `STOP_MODE`, no interrupt row, the sale refused.
/// An answer that cannot be read is no verdict: the register goes on selling offline, unmarked.
#[tokio::test]
async fn r1a_no_interrupt_over_a_hold_the_tax_service_answered_for_a_person() {
    for case in ["foreign", "unreadable", "refused"] {
        let g = gateway(Seam::Closed).await;
        let pool = g.app.db();
        held_second_sale(&g, 10, sale_lost_on_its_way).await;
        interrupted_over_the_hold(&g, "offline-sell-2").await;
        link_is_back(&g).await;
        match case {
            "foreign" => {
                g.tax.show_a_foreign_check();
            }
            "unreadable" => g.tax.last_chk_without_receipt(true),
            _ => g.tax.reject_send_in(0),
        }
        held_pass(&g).await;
        if case == "unreadable" {
            // The rule now: an answer that cannot be read is "not asked" — no stop, no mark.
            assert_eq!(node_mode(pool).await, "OFFLINE", "{case}: not stopped");
            assert!(audit_rows(pool, NEEDS_A_PERSON).await.is_empty());
            issue(&g, CASHIER_A, "SELL", "offline-sell-4", CASH_SALE).await;
            clean(pool).await;
            continue;
        }
        assert_eq!(node_mode(pool).await, "STOP_MODE", "{case}: stopped");
        clean(pool).await;

        let interrupts = audit_rows(pool, INTERRUPTED).await.len();
        g.tax.last_chk_down(true);
        held_pass(&g).await;
        assert_eq!(node_mode(pool).await, "STOP_MODE", "{case}: still stopped");
        assert_eq!(
            audit_rows(pool, INTERRUPTED).await.len(),
            interrupts,
            "{case}: no interrupt"
        );
        let _ = refused_sale(&g, &format!("offline-sell-{case}")).await;
        clean(pool).await;
    }
}

/// R1b. "The attempts are spent" is not a person's verdict (nothing was refused): with the link
/// dropped after it the register is interrupted and sells offline.
#[tokio::test]
async fn r1b_attempts_spent_is_not_a_persons_verdict() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    held_second_sale(&g, 10, sale_lost_on_its_way).await;
    for _ in 2..=3 {
        let_the_window_pass(pool).await;
        g.tax.drop_send_in(0); // lost on its way again — it may have arrived
        held_pass(&g).await;
    }
    let_the_window_pass(pool).await;
    held_pass(&g).await;
    assert_eq!(
        wire_attempts(pool, "offline-sell-2").await,
        3,
        "the cap reached"
    );
    assert_eq!(node_mode(pool).await, "STOP_MODE");
    interrupted_over_the_hold(&g, "offline-sell-2").await;
    issue(&g, CASHIER_A, "SELL", "offline-sell-4", CASH_SALE).await;
    clean(pool).await;
}

/// R1c. The verdict for a person reached AFTER a resend: the tax service took the sale and its
/// answer was lost; the link back, `lastChk` still lags (the predecessor), the resend of the same
/// bytes is refused as a copy, and the `lastChk` asked right after shows a document that is
/// nothing of this register's. The refusal of a copy is not a definite refusal, so the
/// mark is the only record that a person must settle this hold: one Warning
/// `HELD_NEEDS_A_PERSON` naming it. The link drops again: the register stays stopped and sells
/// nothing (without the mark it would go back to selling offline over a chain nobody knows).
#[tokio::test]
async fn r1c_a_copy_refused_then_a_foreign_latest_check_is_a_persons_verdict() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    held_second_sale(&g, 10, sale_taken_answer_lost).await;
    interrupted_over_the_hold(&g, "offline-sell-2").await;
    let held = pending_reservation_hex(pool).await;

    link_is_back(&g).await;
    g.tax.refuse_copies();
    g.tax.lag_once(); // the pass's first `lastChk`: the first sale, the held one's predecessor
    g.tax.show_a_foreign_check(); // the one after the resend
    let (sends, asked) = (g.tax.sends(), g.tax.last_chks());
    held_pass(&g).await;
    assert_eq!(
        (g.tax.sends(), g.tax.last_chks()),
        (sends + 1, asked + 2),
        "fixture: asked, sent again, asked again"
    );
    let resent = audit_rows(pool, "HELD_RESEND_RESULT").await;
    assert_eq!(resent.len(), 1, "{resent:?}");
    assert_eq!(resent[0].1["verdict"], "AlreadyHeld", "fixture: a copy");
    assert_eq!(node_mode(pool).await, "STOP_MODE");
    clean(pool).await;

    let marked = audit_rows(pool, "HELD_NEEDS_A_PERSON").await;
    assert_eq!(marked.len(), 1, "marked for a person, once: {marked:?}");
    assert_eq!(marked[0].0, held, "the mark names the hold");
    let severity: String =
        sqlx::query_scalar("SELECT severity FROM audit_log WHERE event_type = ?")
            .bind("HELD_NEEDS_A_PERSON")
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(severity, "WARNING");

    let interrupts = audit_rows(pool, INTERRUPTED).await.len();
    g.tax.last_chk_down(true);
    held_pass(&g).await;
    assert_eq!(node_mode(pool).await, "STOP_MODE", "still stopped");
    assert_eq!(
        audit_rows(pool, INTERRUPTED).await.len(),
        interrupts,
        "no interrupt over a hold a person must settle"
    );
    let refused = refused_sale(&g, "offline-sell-4").await;
    assert_eq!(refused.code, "NODE_STOP_MODE", "{refused:?}");
    g.tax.assert_nothing_registered_twice();
    clean(pool).await;
}

// ─── U: an answer to `lastChk` that says nothing is not a verdict ────────────────────────────

/// The register goes on selling offline over its hold: `OFFLINE`, the session `OPEN`, the held
/// sale `SENDING`, nobody called; the sale `idem` is issued.
async fn sells_offline_over_the_hold(g: &Gateway, idem: &str, case: &str) {
    let pool = g.app.db();
    assert_eq!(node_mode(pool).await, "OFFLINE", "{case}");
    assert_eq!(session_states(pool).await, vec!["OPEN"], "{case}");
    assert_eq!(doc_state(pool, "offline-sell-2").await, "SENDING", "{case}");
    assert!(
        audit_rows(pool, NEEDS_A_PERSON).await.is_empty(),
        "{case}: not marked for a person"
    );
    issue(g, CASHIER_A, "SELL", idem, CASH_SALE).await;
    clean(pool).await;
}

/// U1a. The drain is interrupted and the register sells offline; `lastChk` comes back with an
/// answer that says nothing (each kind) — as if it was not asked: no classic stop, nothing sent,
/// no mark, the next sale accepted. The next true answer settles the hold and the drain finishes.
#[tokio::test]
async fn u1a_an_answer_that_says_nothing_does_not_stop_a_register_selling_offline() {
    for how in SAYS_NOTHING {
        let case = format!("{how:?}");
        let g = gateway(Seam::Closed).await;
        let pool = g.app.db();
        held_second_sale(&g, 10, sale_lost_on_its_way).await;
        interrupted_over_the_hold(&g, "offline-sell-2").await;
        issue(&g, CASHIER_A, "SELL", "offline-sell-4", CASH_SALE).await;

        link_is_back(&g).await;
        g.tax.answer_last_chk_in(0, how);
        let (sends, asked) = (g.tax.sends(), g.tax.last_chks());
        held_pass(&g).await;
        assert_eq!(
            (g.tax.sends(), g.tax.last_chks()),
            (sends, asked + 1),
            "{case}: asked once, nothing sent"
        );
        assert!(audit_rows(pool, ENDED).await.is_empty(), "{case}: no stop");
        assert_eq!(audit_rows(pool, INTERRUPTED).await.len(), 1, "{case}");
        sells_offline_over_the_hold(&g, "offline-sell-5", &case).await;

        held_pass(&g).await;
        assert_eq!(node_mode(pool).await, "GOING_ONLINE", "{case}: healed");
        the_drain_finishes(&g).await;
        for idem in ["offline-sell-2", "offline-sell-4", "offline-sell-5"] {
            assert_eq!(doc_state(pool, idem).await, "ACK", "{case}: {idem}");
        }
    }
}

/// U1b. The register is stopped over the hold (the classic stop) and `lastChk` answers with
/// something that says nothing (each kind): the tick interrupts the drain exactly as when it
/// cannot ask; the next true answer settles the hold.
#[tokio::test]
async fn u1b_an_answer_that_says_nothing_interrupts_a_stopped_drain() {
    for how in SAYS_NOTHING {
        let case = format!("{how:?}");
        let g = gateway(Seam::Closed).await;
        let pool = g.app.db();
        held_second_sale(&g, 10, sale_lost_on_its_way).await;
        let_the_window_pass(pool).await;
        g.tax.answer_last_chk_in(0, how);
        let sends = g.tax.sends();
        held_pass(&g).await;
        assert_eq!(g.tax.sends(), sends, "{case}: nothing sent");
        let rows = audit_rows(pool, INTERRUPTED).await;
        assert_eq!(rows.len(), 1, "{case}: {rows:?}");
        assert_eq!(rows[0].1["cause"], "held_lastchk_unreachable", "{case}");
        assert_eq!(rows[0].1["mode_from"], "STOP_MODE", "{case}");
        sells_offline_over_the_hold(&g, "offline-sell-4", &case).await;

        held_pass(&g).await;
        assert_eq!(node_mode(pool).await, "GOING_ONLINE", "{case}: healed");
        the_drain_finishes(&g).await;
        assert_eq!(doc_state(pool, "offline-sell-4").await, "ACK", "{case}");
    }
}

/// The answer is behind: the session's BEGIN while the sale after it was taken, or "no document"
/// of a register with a history, in either of its shapes.
fn answer_behind(g: &Gateway, how: &str, begin: &str) {
    match how {
        "older" => g.tax.show_as_latest(begin),
        empty => g.tax.show_no_document(empty == "not-found"),
    }
}

/// U1d. An answer that is behind is no answer to the interrupted drain (G4, G7): a register selling
/// offline over its hold goes on selling — no classic stop, nothing sent, no mark; the next true
/// answer settles the hold and the drain finishes.
#[tokio::test]
async fn u1d_an_answer_behind_does_not_stop_a_register_selling_offline() {
    for case in ["older", "not-found", "empty"] {
        let g = gateway(Seam::Closed).await;
        let pool = g.app.db();
        held_second_sale(&g, 10, sale_lost_on_its_way).await;
        interrupted_over_the_hold(&g, "offline-sell-2").await;
        issue(&g, CASHIER_A, "SELL", "offline-sell-4", CASH_SALE).await;

        link_is_back(&g).await;
        answer_behind(&g, case, &begin(pool).await.1);
        let (sends, asked) = (g.tax.sends(), g.tax.last_chks());
        held_pass(&g).await;
        assert_eq!(
            (g.tax.sends(), g.tax.last_chks()),
            (sends, asked + 1),
            "{case}: asked once, nothing sent"
        );
        assert!(audit_rows(pool, ENDED).await.is_empty(), "{case}: no stop");
        assert_eq!(audit_rows(pool, INTERRUPTED).await.len(), 1, "{case}");
        sells_offline_over_the_hold(&g, "offline-sell-5", case).await;

        g.tax.last_chk_holds_none_no_more();
        g.tax
            .show_as_latest(&offline_number(pool, "offline-sell-1").await);
        held_pass(&g).await;
        assert_eq!(node_mode(pool).await, "GOING_ONLINE", "{case}: healed");
        the_drain_finishes(&g).await;
        for idem in ["offline-sell-2", "offline-sell-4", "offline-sell-5"] {
            assert_eq!(doc_state(pool, idem).await, "ACK", "{case}: {idem}");
        }
    }
}

/// U1e (bd `PRRO_GATE-xpr3`, the recorded case's steps). The session's first sale is held, the
/// register sells offline over it; the service starts again and, its first question unanswered,
/// interrupts the drain anew. The link is back, but the tax service's answers are two documents
/// behind: "no document" (in either shape), then the shift's opening, twice. The link goes half-open
/// for an hour (its probe of the register gets no answer either, so it is not run here), and a sale
/// asked then is issued offline: none of those answers ended the interrupt or marked the hold for a
/// person. A true answer heals it all.
#[tokio::test]
async fn u1e_no_document_after_a_restart_then_no_link_the_register_still_sells() {
    for shape in ["not-found", "empty"] {
        let g = gateway(Seam::Closed).await;
        issue_online(&g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
        let opening = g.tax.accepted()[0].clone();
        go_offline(&g, 10).await;
        issue(&g, CASHIER_A, "SELL", "offline-sell-1", CASH_SALE).await;
        link_back(&g).await;
        g.tax.drop_send_in(1); // the BEGIN, the sale <- lost on its way
        stop(&g).await;
        assert_eq!(doc_state(g.app.db(), "offline-sell-1").await, "SENDING");
        interrupted_over_the_hold(&g, "offline-sell-1").await;
        issue(&g, CASHIER_A, "SELL", "offline-sell-2", CASH_SALE).await;

        link_is_back(&g).await;
        let g = g.restart().await;
        let pool = g.app.db();
        assert_eq!(node_mode(pool).await, "STOP_MODE", "{shape}: the start");
        g.tax.answer_last_chk_in(0, LastChkReply::CarrierStatus);
        held_pass(&g).await;
        assert_eq!(node_mode(pool).await, "OFFLINE", "{shape}: anew");
        issue(&g, CASHIER_A, "SELL", "offline-sell-3", CASH_SALE).await;
        let ended = audit_rows(pool, ENDED).await.len();
        assert_eq!(ended, 1, "{shape}: the start's own");

        let begin = begin(pool).await.1;
        let (sends, asked) = (g.tax.sends(), g.tax.last_chks());
        answer_behind(&g, shape, &begin);
        held_pass(&g).await;
        g.tax.last_chk_holds_none_no_more();
        g.tax.show_as_latest(&opening);
        held_pass(&g).await;
        held_pass(&g).await;
        assert_eq!(
            (g.tax.sends(), g.tax.last_chks()),
            (sends, asked + 3),
            "{shape}: asked three times, nothing sent"
        );

        g.tax.last_chk_down(true);
        for _ in 0..60 {
            g.app.advance_drain_backoff_for_testing(FN, MINUTE).await;
            held_pass(&g).await;
            supervisor_drain(&g).await;
        }
        issue(&g, CASHIER_A, "SELL", "offline-sell-4", CASH_SALE).await;
        assert_eq!(node_mode(pool).await, "OFFLINE", "{shape}");
        assert_eq!(audit_rows(pool, ENDED).await.len(), ended, "{shape}");
        assert!(
            audit_rows(pool, NEEDS_A_PERSON).await.is_empty(),
            "{shape}: not marked for a person"
        );
        clean(pool).await;

        link_is_back(&g).await;
        g.tax.show_as_latest(&begin);
        held_pass(&g).await;
        assert_eq!(node_mode(pool).await, "GOING_ONLINE", "{shape}: healed");
        the_drain_finishes(&g).await;
        for i in 1..=4 {
            let idem = format!("offline-sell-{i}");
            assert_eq!(doc_state(pool, &idem).await, "ACK", "{shape}: {idem}");
        }
    }
}

/// U1c. An answer that speaks about the register or the request (its key, the request's type) IS an
/// answer: the classic stop comes back, as before; no mark. Only "not registered" (`-13`) is not:
/// it says nothing about the document, and the register goes on offline.
#[tokio::test]
async fn u1c_a_coded_answer_about_the_register_still_restores_the_stop() {
    for (code, mode, stops) in [
        (-1, "STOP_MODE", 1),
        (-5, "STOP_MODE", 1),
        (-14, "STOP_MODE", 1),
        (-13, "OFFLINE", 0),
    ] {
        let g = gateway(Seam::Closed).await;
        let pool = g.app.db();
        held_second_sale(&g, 10, sale_lost_on_its_way).await;
        interrupted_over_the_hold(&g, "offline-sell-2").await;
        link_is_back(&g).await;
        g.tax.answer_last_chk_in(0, LastChkReply::Coded(code));
        let sends = g.tax.sends();
        held_pass(&g).await;
        assert_eq!(g.tax.sends(), sends, "{code}: nothing sent");
        assert_eq!(node_mode(pool).await, mode, "{code}");
        assert_eq!(audit_rows(pool, ENDED).await.len(), stops, "{code}");
        assert_eq!(audit_rows(pool, INTERRUPTED).await.len(), 1, "{code}");
        assert!(audit_rows(pool, NEEDS_A_PERSON).await.is_empty(), "{code}");
        clean(pool).await;
    }
}

/// U2. A latest check whose signed data cannot be opened, three passes in a row, marks nothing;
/// the next answer that opens settles the hold — accepted from `lastChk` when the tax service has
/// the sale, sent again when it has not.
#[tokio::test]
async fn u2_a_check_that_cannot_be_opened_is_never_a_persons_verdict() {
    for resent in [0, 1] {
        let g = gateway(Seam::Closed).await;
        let pool = g.app.db();
        match resent {
            0 => held_second_sale(&g, 10, sale_taken_answer_lost).await,
            _ => held_second_sale(&g, 10, sale_lost_on_its_way).await,
        }
        let_the_window_pass(pool).await;
        let sends = g.tax.sends();
        for _ in 0..3 {
            g.tax.answer_last_chk_in(0, LastChkReply::Unopenable);
            held_pass(&g).await;
        }
        assert_eq!(g.tax.sends(), sends, "nothing sent");
        sells_offline_over_the_hold(&g, "offline-sell-4", "unopenable").await;

        held_pass(&g).await;
        assert_eq!(g.tax.sends(), sends + resent);
        assert_eq!(node_mode(pool).await, "GOING_ONLINE", "healed");
        the_drain_finishes(&g).await;
        assert_eq!(doc_state(pool, "offline-sell-4").await, "ACK");
    }
}

/// U2b. R1c's shape, but the `lastChk` asked after the refused copy cannot be opened: the hold is
/// kept and NOT marked (the pass's first answer was readable, so the register is stopped until the
/// next pass). The next readable answer shows a foreign check: marked, once.
#[tokio::test]
async fn u2b_a_copy_refused_then_an_unopenable_check_is_not_a_persons_verdict() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    held_second_sale(&g, 10, sale_taken_answer_lost).await;
    interrupted_over_the_hold(&g, "offline-sell-2").await;

    link_is_back(&g).await;
    g.tax.refuse_copies();
    g.tax.lag_once();
    g.tax.answer_last_chk_in(1, LastChkReply::Unopenable);
    let (sends, asked) = (g.tax.sends(), g.tax.last_chks());
    held_pass(&g).await;
    assert_eq!(
        (g.tax.sends(), g.tax.last_chks()),
        (sends + 1, asked + 2),
        "fixture: asked, sent again, asked again"
    );
    let resent = audit_rows(pool, "HELD_RESEND_RESULT").await;
    assert_eq!(resent.len(), 1, "{resent:?}");
    assert_eq!(resent[0].1["verdict"], "AlreadyHeld", "fixture: a copy");
    assert_eq!(doc_state(pool, "offline-sell-2").await, "SENDING", "kept");
    assert_eq!(node_mode(pool).await, "STOP_MODE");
    assert!(
        audit_rows(pool, NEEDS_A_PERSON).await.is_empty(),
        "not marked"
    );
    clean(pool).await;

    g.tax.show_a_foreign_check();
    held_pass(&g).await;
    assert_eq!(audit_rows(pool, NEEDS_A_PERSON).await.len(), 1, "marked");
    assert_eq!(node_mode(pool).await, "STOP_MODE");
    clean(pool).await;
}

/// U5 (1). A hold already a person's — marked over a foreign check, or its resend refused — stays
/// so under every answer that says nothing: stopped, not interrupted, the mark not repeated.
#[tokio::test]
async fn u5_a_persons_hold_stays_a_persons_whatever_says_nothing() {
    for case in ["foreign", "refused"] {
        let g = gateway(Seam::Closed).await;
        let pool = g.app.db();
        held_second_sale(&g, 10, sale_lost_on_its_way).await;
        interrupted_over_the_hold(&g, "offline-sell-2").await;
        link_is_back(&g).await;
        match case {
            "foreign" => {
                g.tax.show_a_foreign_check();
            }
            _ => g.tax.reject_send_in(0),
        }
        held_pass(&g).await;
        assert_eq!(node_mode(pool).await, "STOP_MODE", "fixture: {case}");
        for how in SAYS_NOTHING {
            g.tax.answer_last_chk_in(0, how);
            held_pass(&g).await;
            assert_eq!(node_mode(pool).await, "STOP_MODE", "{case}, {how:?}");
            assert_eq!(audit_rows(pool, INTERRUPTED).await.len(), 1, "{case}");
            if case == "foreign" {
                let marked = audit_rows(pool, NEEDS_A_PERSON).await.len();
                assert_eq!(marked, 1, "{how:?}: stays marked, once");
            }
        }
        let refused = refused_sale(&g, "offline-sell-4").await;
        assert_eq!(refused.code, "NODE_STOP_MODE", "{refused:?}");
        clean(pool).await;
    }
}

/// U5 (2). A readable foreign check stops the register that was selling offline and marks the hold
/// in that very pass.
#[tokio::test]
async fn u5_a_readable_foreign_check_stops_and_marks_at_once() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    held_second_sale(&g, 10, sale_lost_on_its_way).await;
    interrupted_over_the_hold(&g, "offline-sell-2").await;
    link_is_back(&g).await;
    g.tax.show_a_foreign_check();
    let sends = g.tax.sends();
    held_pass(&g).await;
    assert_eq!(g.tax.sends(), sends, "nothing sent");
    assert_eq!(
        node_mode(pool).await,
        "STOP_MODE",
        "a foreign check stops at once"
    );
    assert_eq!(audit_rows(pool, ENDED).await.len(), 1);
    let marked = audit_rows(pool, NEEDS_A_PERSON).await;
    assert_eq!(marked.len(), 1, "marked at once: {marked:?}");
    assert_eq!(marked[0].0, pending_reservation_hex(pool).await);
    clean(pool).await;
}

// ─── R2: the drain tick's interrupt runs under the register's write lease ──────────────────

/// R2. With the register's write lease held (by the test, as a sale would hold it), the
/// supervisor's drain tick reports and waits: its interrupt does not commit until the lease is
/// released (a bounded wait), then it commits.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r2_the_drain_ticks_interrupt_waits_for_the_registers_lease() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    begin_sent_not_yet_confirmed(&g).await;
    g.tax.last_chk_down(true);
    let lease = g.app.acquire_fn_gate(FN).await;
    let app = g.app.clone();
    let registry = g.registry.clone();
    let tick = tokio::spawn(async move {
        drain_tick_for_testing(&app, &registry, &[FN.to_string()]).await;
    });
    tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
    assert_eq!(
        node_mode(pool).await,
        "GOING_ONLINE",
        "the interrupt waits for the lease"
    );
    assert!(audit_rows(pool, INTERRUPTED).await.is_empty());
    drop(lease);
    tokio::time::timeout(std::time::Duration::from_secs(30), tick)
        .await
        .expect("the tick finishes once the lease is released")
        .expect("the tick");
    assert_eq!(node_mode(pool).await, "OFFLINE", "then it commits");
    clean(pool).await;
}

// ─── R3: a half-open link is spaced by the drain's own back-off ──────────────────────────────

/// R3. A half-open link (`status_rro` answers, `lastChk` times out), an hour of the supervisor's
/// probe and drain ticks a minute apart (the drain back-off advanced by the minute): the probe
/// moves the register only when its drain is due, so the cycles are those of the back-off
/// (60 s, 120 s, 240 s, 480 s, 960 s…: five in the hour), `consecutive_holds` grows no faster
/// than before step 3, between cycles the register is `OFFLINE` and sells, the rows of the hour
/// are bounded; the link fully back → `ONLINE` by itself within one back-off period. The same
/// whichever of the two loops ticks first.
#[tokio::test]
async fn r3_a_half_open_link_is_spaced_by_the_drains_back_off() {
    for probe_first in [true, false] {
        eprintln!("TRACE the probe's tick first: {probe_first}");
        a_half_open_link_for_an_hour(probe_first).await;
    }
}

async fn a_half_open_link_for_an_hour(probe_first: bool) {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    begin_sent_not_yet_confirmed(&g).await;
    g.tax.last_chk_down(true); // status_rro answers, lastChk does not
    supervisor_drain(&g).await; // cycle 0: held, interrupted
    assert_eq!(node_mode(pool).await, "OFFLINE");
    assert_eq!(begin(pool).await.2, 2, "fixture: two holds counted");
    let mark = audit_mark(pool).await;
    let mut sold = 0;
    for m in 1..=60 {
        minute_passes(&g, probe_first).await;
        assert_eq!(
            node_mode(pool).await,
            "OFFLINE",
            "minute {m}: selling offline"
        );
        if m % 15 == 0 {
            sold += 1;
            issue(
                &g,
                CASHIER_A,
                "SELL",
                &format!("half-open-sell-{sold}"),
                CASH_SALE,
            )
            .await;
        }
    }
    clean(pool).await;
    assert_eq!(
        begin(pool).await.2,
        7,
        "five cycles in the hour (60, 180, 420, 900, 1860 s): the back-off's schedule"
    );
    let interrupts: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM audit_log WHERE audit_id > ? AND event_type = ?")
            .bind(mark)
            .bind(INTERRUPTED)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(interrupts, 5, "one interrupt per cycle");
    let register_rows: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM audit_log WHERE audit_id > ? AND entity_type = 'node_state'",
    )
    .bind(mark)
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(
        register_rows <= 40,
        "{register_rows} register rows in the hour"
    );

    // The link fully back: ONLINE by itself within one back-off period (the cap, 30 minutes).
    g.tax.last_chk_down(false);
    let mut minutes = 0;
    while node_mode(pool).await != "ONLINE" {
        minutes += 1;
        assert!(minutes <= 31, "ONLINE within one back-off period");
        minute_passes(&g, probe_first).await;
    }
    g.tax.assert_nothing_registered_twice();
    clean(pool).await;
}

/// The interrupt over a HELD document, the two loops ticking in either order: the hold alone decides
/// — no pass moves the register, asks for it or sends; it sells offline, one interrupt row in all;
/// the link back, the resolver sends the document again and the drain finishes.
#[tokio::test]
async fn a_held_document_keeps_the_register_selling_offline_in_either_order_of_the_ticks() {
    for probe_first in [true, false] {
        eprintln!("TRACE the probe's tick first: {probe_first}");
        let g = gateway(Seam::Closed).await;
        let pool = g.app.db();
        held_second_sale(&g, 10, sale_lost_on_its_way).await;
        interrupted_over_the_hold(&g, "offline-sell-2").await;
        let sends = g.tax.sends();
        for m in 1..=10 {
            minute_passes(&g, probe_first).await;
            held_pass(&g).await;
            assert_eq!(node_mode(pool).await, "OFFLINE", "minute {m}");
            assert_eq!(session_states(pool).await, vec!["OPEN"], "minute {m}");
        }
        issue(&g, CASHIER_A, "SELL", "offline-sell-4", CASH_SALE).await;
        assert_eq!(g.tax.sends(), sends, "nothing sent");
        assert_eq!(audit_rows(pool, INTERRUPTED).await.len(), 1);
        clean(pool).await;

        link_is_back(&g).await;
        held_pass(&g).await;
        assert_eq!(g.tax.sends(), sends + 1, "sent once more");
        the_drain_finishes(&g).await;
        assert_eq!(doc_state(pool, "offline-sell-4").await, "ACK");
    }
}

// ─── the way back online is one pass ────────────────────────────────────────────────────────

/// An ordinary return: the link was lost, sales were made offline, the link is back. The ONE pass of
/// the return-online probe moves the register AND delivers the backlog: `ONLINE`, the session
/// closed, the next sale accepted online — at no moment between two passes is a sale refused
/// `NODE_GOING_ONLINE`, whichever loop ticks first (the drain's tick before it does nothing).
#[tokio::test]
async fn a_normal_return_delivers_the_backlog_in_the_probes_own_pass() {
    for probe_first in [true, false] {
        eprintln!("TRACE the probe's tick first: {probe_first}");
        let g = gateway(Seam::Closed).await;
        let pool = g.app.db();
        issue_online(&g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
        go_offline(&g, 10).await;
        issue(&g, CASHIER_A, "SELL", "offline-sell-1", CASH_SALE).await;
        issue(&g, CASHIER_A, "SELL", "offline-sell-2", CASH_SALE).await;
        let sends = g.tax.sends();
        if !probe_first {
            supervisor_drain(&g).await;
            assert_eq!(node_mode(pool).await, "OFFLINE");
            issue(&g, CASHIER_A, "SELL", "offline-sell-3", CASH_SALE).await;
        }
        let backlog = if probe_first { 3 } else { 4 };

        supervisor_probe(&g).await;

        assert_eq!(node_mode(pool).await, "ONLINE", "one pass");
        assert_eq!(session_states(pool).await, vec!["CLOSED"]);
        assert_eq!(
            g.tax.sends(),
            sends + backlog + 1,
            "the BEGIN, the sales and the END"
        );
        g.tax.assert_nothing_registered_twice();
        issue_online(&g, CASHIER_A, "SELL", "online-sell", CASH_SALE).await;
        assert!(audit_rows(pool, INTERRUPTED).await.is_empty());
        clean(pool).await;
    }
}

/// A register sent offline by a command for a term, taken out of `OFFLINE` past that term (the
/// fixture's bare probe; a lifted block does the same) and its drain interrupted: `OFFLINE` again in
/// the SAME session, the term still running. The drain is due and the tax service answers — the
/// supervisor's probe pass asks nothing and writes nothing, the register sells offline. The term
/// over, the same pass asks, moves the register and drains it: `ONLINE`.
#[tokio::test]
async fn an_interrupted_drain_does_not_shorten_the_term_of_an_ordered_offline() {
    use prro::services::offline_sync::offline_hold;
    use prro::services::offline_sync::return_online_probe::{SkipReason, TickOutcome};
    use prro::services::time_budget::SystemClock;
    const ASKED: &str = "RETURN_ONLINE_PROBE_ATTEMPT"; // written before every question

    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
    prro::admin::go_offline_by(
        pool,
        FN,
        "the tax service answers wrongly",
        Some(offline_hold::BY_CLI),
        &SystemClock,
        3600,
        None,
    )
    .await
    .expect("GO_OFFLINE for an hour");
    let codes: Vec<String> = (0..10).map(|i| format!("STOP-{i}")).collect();
    prro::admin::seed_dps_offline_codes(pool, FN, &codes)
        .await
        .expect("seed codes");
    issue(&g, CASHIER_A, "SELL", "offline-sell-1", CASH_SALE).await;
    // Under the term the probe moves nothing: the drain begins as after a hold's completion.
    sqlx::query("UPDATE node_state SET mode = 'GOING_ONLINE' WHERE fiscal_number = ?")
        .bind(FN)
        .execute(pool)
        .await
        .unwrap();
    g.tax.last_chk_down(true);
    supervisor_drain(&g).await;
    assert_eq!(node_mode(pool).await, "OFFLINE", "fixture: interrupted");
    assert_eq!(session_states(pool).await, vec!["OPEN"], "fixture");
    assert_eq!(audit_rows(pool, INTERRUPTED).await.len(), 1, "fixture");
    let toggles = g.app.config().offline.enforcement_toggles();
    let hold = offline_hold::shown(pool, g.app.offline_holds(), &SystemClock, toggles, FN)
        .await
        .unwrap();
    assert!(hold.is_some(), "fixture: the term still runs");
    clean(pool).await;

    // The tax service answers again and the drain is due: only the term keeps the register.
    g.tax.last_chk_down(false);
    g.app.advance_drain_backoff_for_testing(FN, MINUTE).await;
    assert!(g.app.drain_due(FN).await, "fixture: the drain is due");
    let mark = audit_mark(pool).await;
    let (asked, wire) = (
        audit_rows(pool, ASKED).await.len(),
        (g.tax.sends(), g.tax.last_chks()),
    );
    supervisor_probe(&g).await;
    assert_eq!(audit_rows(pool, ASKED).await.len(), asked, "nothing asked");
    assert_eq!((g.tax.sends(), g.tax.last_chks()), wire, "nothing asked");
    assert_eq!(audit_since(pool, mark).await, vec![], "nothing written");
    assert_eq!(node_mode(pool).await, "OFFLINE");
    let outcome = offline_hold::probe_unless_held(
        &g.app,
        &offline_hold::Deadlines::default(),
        &SystemClock,
        std::time::Instant::now(),
        g.app.config().offline.enforcement_toggles(),
        &*g.tax,
        FN,
        &fn_sign(),
    )
    .await
    .unwrap();
    assert_eq!(
        outcome,
        TickOutcome::Skipped {
            fiscal_number: FN.to_string(),
            reason: SkipReason::HeldOffline,
        }
    );
    issue(&g, CASHIER_A, "SELL", "offline-sell-2", CASH_SALE).await;
    clean(pool).await;

    // The term is over: its stored end is a second ago.
    let moved = sqlx::query(
        "UPDATE gateway_meta SET value = json_set(value, '$.until', \
           strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '-1 seconds')) WHERE key = ?",
    )
    .bind(offline_hold::key(FN))
    .execute(pool)
    .await
    .unwrap();
    assert_eq!(moved.rows_affected(), 1, "fixture");
    supervisor_probe(&g).await;
    assert_eq!(audit_rows(pool, ASKED).await.len(), asked + 1, "asked once");
    assert_eq!(
        node_mode(pool).await,
        "ONLINE",
        "moved and drained in one pass"
    );
    assert_eq!(session_states(pool).await, vec!["CLOSED"]);
    let removed = audit_rows(pool, offline_hold::REMOVED).await;
    assert_eq!(removed.len(), 1, "{removed:?}");
    assert_eq!(removed[0].1["why"], offline_hold::why::TERM_ENDED);
    for idem in ["offline-sell-1", "offline-sell-2"] {
        assert_eq!(doc_state(pool, idem).await, "ACK", "{idem}");
    }
    g.tax.assert_nothing_registered_twice();
    clean(pool).await;
}

/// The service told to stop while the probe is asking: the register is moved, but no drain is begun
/// — nothing is sent; the next pass of the drain loop (the next start's) delivers.
#[tokio::test]
async fn a_shutdown_during_the_probe_begins_no_drain() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
    go_offline(&g, 10).await;
    issue(&g, CASHIER_A, "SELL", "offline-sell-1", CASH_SALE).await;
    let sends = g.tax.sends();
    let (stop, stopping) = tokio::sync::watch::channel(false);
    // The database's one writer is busy: the probe waits at its first row, before it asks.
    let mut writer = pool.acquire().await.unwrap();
    sqlx::query("BEGIN IMMEDIATE")
        .execute(&mut *writer)
        .await
        .unwrap();
    let (app, registry) = (g.app.clone(), g.registry.clone());
    let pass = tokio::spawn(async move {
        probe_tick_under_shutdown_for_testing(&app, &registry, &[FN.to_string()], &stopping).await;
    });
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert!(!pass.is_finished(), "fixture: the pass has begun");
    stop.send(true).unwrap();
    sqlx::query("COMMIT").execute(&mut *writer).await.unwrap();
    drop(writer);
    pass.await.expect("the pass");
    assert_eq!(node_mode(pool).await, "GOING_ONLINE", "moved");
    assert_eq!(g.tax.sends(), sends, "no drain begun");
    supervisor_drain(&g).await;
    assert_eq!(node_mode(pool).await, "ONLINE");
    clean(pool).await;
}

/// The drain's back-off grows with each failed drain (one minute, two, four), a tick that finds the
/// register `OFFLINE` leaves it as it is, and a real delivery resets it: the next outage's first
/// failure waits one minute again. The failed drain is the probe's own: its interrupt follows it
/// in the same pass.
#[tokio::test]
async fn the_back_off_grows_with_failed_drains_and_only_a_drain_resets_it() {
    async fn waits(g: &Gateway, minutes: u32) {
        assert_eq!(node_mode(g.app.db()).await, "OFFLINE", "interrupted");
        for m in 1..=minutes {
            assert!(!g.app.drain_due(FN).await, "minute {m} of {minutes}");
            g.app.advance_drain_backoff_for_testing(FN, MINUTE).await;
        }
        assert!(g.app.drain_due(FN).await, "after {minutes} min");
        supervisor_drain(g).await; // OFFLINE: no drain runs
    }
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
    go_offline(&g, 20).await;
    issue(&g, CASHIER_A, "SELL", "offline-sell-1", CASH_SALE).await;
    g.tax.last_chk_down(true);
    for minutes in [1, 2, 4] {
        supervisor_probe(&g).await;
        waits(&g, minutes).await;
    }
    g.tax.last_chk_down(false);
    supervisor_probe(&g).await;
    assert_eq!(node_mode(pool).await, "ONLINE", "delivered");
    clean(pool).await;

    prro::admin::go_offline(pool, FN, "the link is lost again")
        .await
        .expect("GO_OFFLINE");
    issue(&g, CASHIER_A, "SELL", "offline-sell-2", CASH_SALE).await;
    g.tax.last_chk_down(true);
    supervisor_probe(&g).await;
    waits(&g, 1).await;
    clean(pool).await;
}

// ─── R4: the close's code reserve over a held BEGIN ───────────────────────────────────────

/// R4. The held document is the session's BEGIN (its first send lost), the drain interrupted,
/// exactly `free` offline codes left: the BEGIN's code is already spent, so the close's reserve
/// is the Z's and a next session's BEGIN's — 0, 1 or 2 free codes: the sale refused before anything
/// is minted (`OFFLINE_CODE_RESERVE_HELD`, no document, no code taken); 3 or 4: the sale passes.
#[tokio::test]
async fn r4_the_close_reserve_over_a_held_begin() {
    for free in 0..=4_i64 {
        let g = gateway(Seam::Closed).await;
        let pool = g.app.db();
        issue_online(&g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
        go_offline(&g, 10).await;
        issue(&g, CASHIER_A, "SELL", "offline-sell-1", CASH_SALE).await;
        link_back(&g).await;
        g.tax.drop_send_in(0); // the BEGIN ← lost on its way
        stop(&g).await;
        assert_eq!(begin(pool).await.0, "SENDING", "fixture");
        g.tax.last_chk_down(true);
        held_pass(&g).await;
        assert_eq!(node_mode(pool).await, "OFFLINE", "fixture: interrupted");
        sqlx::query(
            "DELETE FROM offline_codes WHERE fiscal_number = ? AND consumed_at IS NULL \
               AND code_lnd NOT IN (SELECT code_lnd FROM offline_codes \
                                     WHERE fiscal_number = ? AND consumed_at IS NULL \
                                     ORDER BY code_lnd LIMIT ?)",
        )
        .bind(FN)
        .bind(FN)
        .bind(free)
        .execute(pool)
        .await
        .unwrap();
        let counts = || async {
            let docs: i64 =
                sqlx::query_scalar("SELECT COUNT(*) FROM fiscal_documents WHERE fiscal_number = ?")
                    .bind(FN)
                    .fetch_one(pool)
                    .await
                    .unwrap();
            let codes: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM offline_codes WHERE fiscal_number = ? AND consumed_at IS NULL",
            )
            .bind(FN)
            .fetch_one(pool)
            .await
            .unwrap();
            (docs, codes)
        };
        let before = counts().await;
        assert_eq!(before.1, free, "fixture: {free} free codes");
        let answer = drive(&g, CASHIER_A, "SELL", "r4-sell", CASH_SALE).await;
        if free < 3 {
            assert_eq!(
                answer.code, "OFFLINE_CODE_RESERVE_HELD",
                "{free}: {answer:?}"
            );
            assert_eq!(
                counts().await,
                before,
                "{free}: nothing minted, no code taken"
            );
        } else {
            assert_eq!(
                (answer.status, answer.code.as_str()),
                (200, "OFFLINE_LOCAL_ACK"),
                "{free}: {answer:?}"
            );
        }
        clean(pool).await;
    }
}

// ─── R6: a crash in the middle of a sale issued during an interruption ─────────────────────

/// R6. A sale issued while the drain is interrupted over a hold; the process dies after the
/// sale's `SIGNED` commit, before its offline acknowledgement (the ledger put back as it then
/// was: the document `SIGNED`, the chain seed its predecessor's, the request in progress). Boot:
/// nothing sent, the hold untouched, the sale settled as for any offline register (issued,
/// `OFFLINE_LOCAL_ACK`), the oracle clean; a replay of the same request answers the issued
/// receipt.
#[tokio::test]
async fn r6_a_crash_in_the_middle_of_a_sale_issued_during_an_interruption() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    held_second_sale(&g, 10, sale_lost_on_its_way).await;
    interrupted_over_the_hold(&g, "offline-sell-2").await;
    issue(&g, CASHIER_A, "SELL", "offline-sell-4", CASH_SALE).await;
    let (_, previous, _) = chain_of(pool, "offline-sell-4").await;
    sqlx::query(
        "UPDATE fiscal_documents SET state = 'SIGNED' WHERE request_id = \
           (SELECT request_id FROM ingress_inbox WHERE idempotency_key = ? AND fiscal_number = ?)",
    )
    .bind("offline-sell-4")
    .bind(FN)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("UPDATE node_state SET last_known_unsigned_xml_sha256 = ? WHERE fiscal_number = ?")
        .bind(previous)
        .bind(FN)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE ingress_inbox SET status = 'PROCESSING', processed_at = NULL \
         WHERE idempotency_key = ? AND fiscal_number = ?",
    )
    .bind("offline-sell-4")
    .bind(FN)
    .execute(pool)
    .await
    .unwrap();

    let sends = g.tax.sends();
    let ctx = signing_ctx_for(CASHIER_A);
    let sign = fn_sign();
    let view = prro::services::reconciliation::RuntimeView {
        dps: &*g.tax,
        signing_ctx: &ctx,
        fn_sign: &sign,
    };
    let boot = g
        .app
        .reconcile_pending_with(
            prro::services::reconciliation::ReconciliationRuntime::single_fn(view),
        )
        .await;
    eprintln!("TRACE boot: {boot:?}");
    assert_eq!(g.tax.sends(), sends, "boot sends nothing");
    eprintln!(
        "TRACE after boot: mode {} sale {} hold {}",
        node_mode(pool).await,
        doc_state(pool, "offline-sell-4").await,
        doc_state(pool, "offline-sell-2").await
    );
    assert_eq!(
        doc_state(pool, "offline-sell-2").await,
        "SENDING",
        "the hold untouched"
    );
    assert_eq!(
        doc_state(pool, "offline-sell-4").await,
        "OFFLINE_LOCAL_ACK",
        "the sale settled as for any offline register"
    );
    clean(pool).await;
    let replay = drive(&g, CASHIER_A, "SELL", "offline-sell-4", CASH_SALE).await;
    assert_eq!(
        (replay.status, replay.code.as_str()),
        (200, "OFFLINE_LOCAL_ACK"),
        "the replay answers the issued receipt: {replay:?}"
    );
}

/// B12. Nothing else passes the fence: an ONLINE hold (a lost answer of an online sale) still
/// stops the register, the resolver's tick that cannot ask leaves it stopped, and offline issuance
/// is refused even with the register put OFFLINE by hand; a drain hold under a register that is
/// not `OFFLINE` (put `GOING_OFFLINE` by hand) does not pass the fence either.
#[tokio::test]
async fn b12_nothing_else_passes_the_fence() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
    g.tax.drop_send_in(0);
    let _ = drive(&g, CASHIER_A, "SELL", "online-sell", CASH_SALE).await;
    assert_eq!(node_mode(pool).await, "STOP_MODE", "fixture: held online");
    g.tax.last_chk_down(true);
    held_pass(&g).await;
    assert_eq!(
        node_mode(pool).await,
        "STOP_MODE",
        "an online hold with no offline codes stays stopped"
    );
    assert!(audit_rows(pool, INTERRUPTED).await.is_empty());
    // The tax service answers with a check that is not ours: the hold is a person's from here.
    g.tax.show_a_foreign_check();
    link_is_back(&g).await;
    held_pass(&g).await;
    assert_eq!(audit_rows(pool, NEEDS_A_PERSON).await.len(), 1);
    // Forced: OFFLINE with a live session and codes — the online hold of a person still fences
    // issuance (one without the mark is sold over: `tests/lost_answer_sells_offline.rs`).
    sqlx::query("UPDATE node_state SET mode = 'OFFLINE' WHERE fiscal_number = ?")
        .bind(FN)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO offline_sessions (offline_session_id, fiscal_number, state, opened_at) \
         VALUES (randomblob(16), ?, 'OPEN', ?)",
    )
    .bind(FN)
    .bind(chrono::Utc::now().to_rfc3339())
    .execute(pool)
    .await
    .unwrap();
    let codes: Vec<String> = (0..5).map(|i| format!("FENCE-{i}")).collect();
    prro::admin::seed_dps_offline_codes(pool, FN, &codes)
        .await
        .expect("seed codes");
    let _ = refused_sale(&g, "offline-sell-1").await;

    // A drain hold, its session OPEN, the register put GOING_OFFLINE by hand: not exempt.
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    held_second_sale(&g, 10, sale_lost_on_its_way).await;
    sqlx::query("UPDATE offline_sessions SET state = 'OPEN' WHERE fiscal_number = ?")
        .bind(FN)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("UPDATE node_state SET mode = 'GOING_OFFLINE' WHERE fiscal_number = ?")
        .bind(FN)
        .execute(pool)
        .await
        .unwrap();
    let _ = refused_sale(&g, "offline-sell-4").await;
}

/// B14. The fail-closed side of the session BEGIN's own check
/// (`inline::ensure_offline_session_begin`): a BEGIN resting `SENDING` lets a sale past it ONLY
/// as the hold of an interrupted drain. NO production path leads here: it takes the node
/// `OFFLINE` / `GOING_OFFLINE`, the session `OPEN`, its BEGIN `SENDING` and that BEGIN not the
/// hold of an interrupted drain, all at once, and the interrupt — the one move that brings the
/// first three together — makes the fourth false in the same transaction. So the held BEGIN is
/// reached by the real doors (as in B10) and the node's mode alone is written by hand (as in
/// B12): `GOING_OFFLINE`, which nothing in production sets. The test exists so that the check
/// stays closed should such a path ever appear: the sale is refused, retryable, BEFORE anything
/// is minted — without the check it would be minted and fail only at the fence of its signing.
/// (No oracle at the end: a `SENDING` document under `GOING_OFFLINE` is what it reports.)
#[tokio::test]
async fn b14_a_held_begin_outside_the_interrupted_state_refuses_the_sale_before_the_mint() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    backlog_of_three(&g, 10).await;
    g.tax.drop_send_in(0); // the BEGIN ← lost on its way
    stop(&g).await;
    g.tax.last_chk_down(true);
    held_pass(&g).await;
    assert_eq!(node_mode(pool).await, "OFFLINE", "fixture: interrupted");
    assert_eq!(session_states(pool).await, vec!["OPEN"], "fixture");
    assert_eq!(begin(pool).await.0, "SENDING", "fixture: the BEGIN held");
    clean(pool).await;

    // The one step by hand.
    sqlx::query("UPDATE node_state SET mode = 'GOING_OFFLINE' WHERE fiscal_number = ?")
        .bind(FN)
        .execute(pool)
        .await
        .unwrap();

    let documents = || async {
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM fiscal_documents WHERE fiscal_number = ?",
        )
        .bind(FN)
        .fetch_one(pool)
        .await
        .unwrap()
    };
    let free_codes = || async {
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM offline_codes WHERE fiscal_number = ? AND consumed_at IS NULL",
        )
        .bind(FN)
        .fetch_one(pool)
        .await
        .unwrap()
    };
    let before = (documents().await, free_codes().await, ledger(pool).await);
    let mark = audit_mark(pool).await;

    let refused = drive(&g, CASHIER_A, "SELL", "offline-sell-4", CASH_SALE).await;
    assert_eq!(
        (refused.status, refused.code.as_str()),
        (503, "OFFLINE_SESSION_BEGIN_PENDING"),
        "{refused:?}"
    );
    assert_eq!(documents().await, before.0, "no document minted");
    assert_eq!(free_codes().await, before.1, "no offline code taken");
    assert_eq!(
        ledger(pool).await,
        before.2,
        "the node (its next number, the chain seed), the documents, the hold: as they were"
    );
    // The refusal created nothing, so the request's key is free: no inbox row is left, one Info
    // row says so, and nothing else is written.
    let inbox: Vec<String> = sqlx::query_scalar(
        "SELECT status FROM ingress_inbox WHERE idempotency_key = ? AND fiscal_number = ?",
    )
    .bind("offline-sell-4")
    .bind(FN)
    .fetch_all(pool)
    .await
    .unwrap();
    assert!(inbox.is_empty(), "the request's key is free: {inbox:?}");
    assert_eq!(
        audit_since(pool, mark).await,
        vec![("INGRESS_NEW_ROW_RELEASED".to_string(), "INFO".to_string())]
    );
}
