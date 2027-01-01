//! «Передати ще раз» — the operator's action that sends an offline document the drain holds once
//! more (bd `PRRO_GATE-frt` part 3): the same stored bytes through the existing resend door, after
//! the tax service's `lastChk` showed the document's predecessor; accepted with the tax service's
//! own id, then delivery resumes; and an ONLINE sale, return, service cash, cash advance, shift
//! open or Z report held after a lost answer, past the service's own attempts (section 10; the
//! shift documents also in `held_shift_documents.rs`). Through the real entrance (the service's action runner, as the
//! control channel and the page run it), the real write path, drain and rulings over a stub tax
//! service; made-up names. The oracle is clean at the end of every scenario that returns to work.

mod admin_ui_common;
mod common;
mod drain_stop_common;
mod operator_actions_common;

use drain_stop_common::*;
use prro::db::models::ids::ShiftId;
use prro::operator_actions::{self, run_command, ActionReport, ActionRequest, Entry};
use prro::services::reconciliation::delivery_retry::{
    OPERATOR_DELIVERY_RETRY_EVENT, RETRY_ACCEPTED_EVENT, RETRY_REFUSED_EVENT,
};
use prro::services::time_budget::SystemClock;
use prro::transports::dps::channel::DpsChannel;
use prro::transports::dps::dto::{
    scripted_observation, CheckAck, CheckEnvelope, CheckSignBlob, OfflineCodesResponse, RroInfo,
    StatusSnapshot,
};
use prro::transports::dps::error::DpsError;
use prro::transports::dps::raw_reply::RawSendObservation;
use sqlx::SqlitePool;

/// One press of «Передати ще раз» through the service's runner, as the control channel runs it
/// (its `OPERATOR_ACTION` row included).
async fn press(g: &Gateway) -> ActionReport {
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

fn said(report: &ActionReport) -> String {
    report
        .stdout
        .iter()
        .chain(&report.stderr)
        .cloned()
        .collect::<Vec<_>>()
        .join("\n")
}

/// The press accepted the document; `sent` — the wire attempt it made, or none.
fn assert_accepted(report: &ActionReport, sent: Option<i64>) {
    assert_eq!(report.exit_code, 0, "{report:?}");
    assert!(
        report.stdout[0].starts_with(&format!("ADMIN_RETRY_DELIVERY OK fiscal_number={FN} ")),
        "{report:?}"
    );
    let marker = match sent {
        Some(n) => format!("sent=wire_attempt_{n} "),
        None => "sent=no_the_tax_service_already_had_it ".to_string(),
    };
    assert!(report.stdout[0].contains(&marker), "{report:?}");
}

/// The press was refused `code` with `exit`.
fn assert_refused(report: &ActionReport, exit: i32, code: &str) {
    assert_eq!(report.exit_code, exit, "{report:?}");
    assert!(said(report).contains(code), "{report:?}");
}

/// The drain carries on to the end: the session closed, the register `ONLINE`, nothing registered
/// twice, the oracle clean.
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

/// Every audit row after `mark` is at most Info.
async fn nothing_above_info_since(pool: &SqlitePool, mark: i64) {
    let since = audit_since(pool, mark).await;
    assert!(
        since.iter().all(|(_, severity)| severity == "INFO"),
        "{since:?}"
    );
}

// ─── 1. a definite refusal, the cause removed: the same bytes, accepted ──────────

/// Case 1. One shift opened online; the drain's send of the second of three offline sales is
/// definitely refused (`-5`): the register stops, the shift in manual reconciliation. The cause is
/// removed (the stub accepts from now on), the resend window has passed, the operator presses:
/// `lastChk` shows the first sale (the predecessor), the SAME bytes go once more — byte for byte
/// what the first send carried and the stored signed file — the stub accepts with its id, the
/// document is accepted with it (`DELIVERY_RETRY_ACCEPTED`, `resend_answer`; one Critical
/// `OPERATOR_DELIVERY_RETRY` row with the attempt and the verdict), part 1 returns the shift; the
/// drain finishes.
#[tokio::test]
async fn a_refused_sale_is_sent_again_with_the_same_bytes_and_delivery_goes_on() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    let shift = stopped_online_shift(&g, -5).await;
    let id = g.tax.refused_id();
    assert_eq!(row_state(pool, shift).await, RMR, "fixture");
    let_the_window_pass(pool).await;
    let sends = g.tax.sends();

    let report = press(&g).await;
    assert_accepted(&report, Some(2));
    assert!(
        report
            .stdout
            .iter()
            .any(|l| l.starts_with("ADMIN_RESUME_DELIVERY OK")),
        "part 1 resumes: {report:?}"
    );
    assert_eq!(g.tax.sends(), sends + 1, "one send");
    let both = g.tax.sent_with(&id);
    assert_eq!(both.len(), 2, "sent twice in all");
    assert_eq!(both[0].check_sign, both[1].check_sign, "the same bytes");
    assert_eq!(
        both[1].check_sign,
        stored_signed(pool, "offline-sell-2").await,
        "the stored signed file"
    );
    assert_eq!(
        (
            &both[0].rro_fn,
            both[0].date_time,
            both[0].local_number,
            &both[0].id_offline
        ),
        (
            &both[1].rro_fn,
            both[1].date_time,
            both[1].local_number,
            &both[1].id_offline
        ),
        "the same envelope"
    );
    assert_eq!(doc_state(pool, "offline-sell-2").await, "SENT");
    assert_eq!(
        server_number(pool, "offline-sell-2").await.as_deref(),
        Some(id.as_str())
    );
    assert_eq!(projection(pool).await, ("OPENED".to_string(), Some(shift)));
    assert_eq!(node_mode(pool).await, "GOING_ONLINE");
    let retried = rows(pool, OPERATOR_DELIVERY_RETRY_EVENT).await;
    assert_eq!(retried.len(), 1, "{retried:?}");
    assert_eq!(retried[0].0, "CRITICAL");
    assert_eq!(retried[0].2["wire_attempt"], 2, "{:?}", retried[0]);
    assert_eq!(retried[0].2["verdict"], "Accepted", "{:?}", retried[0]);
    assert_eq!(retried[0].2["doc_type"], "SELL", "{:?}", retried[0]);
    assert_eq!(retried[0].2["server_fiscal_no"], id.as_str());
    let accepted = rows(pool, RETRY_ACCEPTED_EVENT).await;
    assert_eq!(accepted.len(), 1);
    assert_eq!(accepted[0].0, "CRITICAL");
    assert_eq!(accepted[0].2["proof"], "resend_answer", "{:?}", accepted[0]);
    assert_eq!(accepted[0].2["tax_service_id"], id.as_str());
    let intent = rows(pool, "HELD_RESEND_INTENT").await;
    assert_eq!(intent.len(), 1);
    assert_eq!(intent[0].2["authority"], "operator", "{:?}", intent[0]);
    assert!(intent[0].2["max_wire_attempts"].is_null(), "no cap");
    assert!(rows(pool, RETRY_REFUSED_EVENT).await.is_empty());

    the_drain_finishes(&g).await;
    assert_eq!(projection(pool).await, ("OPENED".to_string(), Some(shift)));
}

// ─── 2. the same across the shift states and the session's BEGIN ───────────────

/// Press after the window, accepted (attempt 2); then the drain finishes.
async fn retry_and_finish(g: &Gateway) {
    let_the_window_pass(g.app.db()).await;
    let report = press(g).await;
    assert_accepted(&report, Some(2));
    the_drain_finishes(g).await;
}

/// Case 2a. A shift opened OFFLINE; its first sale refused: after the retry the finalize opens it.
#[tokio::test]
async fn a_shift_opened_offline_is_delivered_after_the_retry() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    go_offline(&g, 10).await;
    issue(&g, CASHIER_A, "SHIFT_OPEN", "offline-open", NO_GOODS).await;
    let shift = current(pool).await;
    issue(&g, CASHIER_A, "SELL", "offline-sell-1", CASH_SALE).await;
    issue(&g, CASHIER_A, "SELL", "offline-sell-2", CASH_SALE).await;
    link_back(&g).await;
    g.tax.reject_send_in(2); // the BEGIN, the open, the first sale ← refused
    stop(&g).await;
    assert_eq!(row_state(pool, shift).await, RMR, "fixture");
    retry_and_finish(&g).await;
    assert_eq!(projection(pool).await, ("OPENED".to_string(), Some(shift)));
}

/// Case 2b. A shift closed OFFLINE, the refused sale before its Z: after the retry the drain
/// delivers the Z and the finalize closes the shift.
#[tokio::test]
async fn a_shift_closed_offline_is_delivered_after_the_retry_of_its_sale() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
    let shift = current(pool).await;
    go_offline(&g, 10).await;
    issue(&g, CASHIER_A, "SELL", "offline-sell-1", CASH_SALE).await;
    issue(&g, CASHIER_A, "Z_REPORT", "offline-z", NO_GOODS).await;
    link_back(&g).await;
    g.tax.reject_send_in(1); // the BEGIN, the sale ← refused
    stop(&g).await;
    retry_and_finish(&g).await;
    assert_eq!(doc_state(pool, "offline-z").await, "ACK");
    assert_eq!(row_state(pool, shift).await, "CLOSED");
}

/// Case 2c. The Z of a shift closed offline is itself refused: sent again, accepted, the shift
/// closes.
#[tokio::test]
async fn a_refused_z_is_sent_again_and_the_shift_closes() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
    let shift = current(pool).await;
    go_offline(&g, 10).await;
    issue(&g, CASHIER_A, "SELL", "offline-sell-1", CASH_SALE).await;
    issue(&g, CASHIER_A, "Z_REPORT", "offline-z", NO_GOODS).await;
    link_back(&g).await;
    g.tax.reject_send_in(2); // the BEGIN, the sale, the Z ← refused
    stop(&g).await;
    assert_eq!(doc_state(pool, "offline-z").await, "SENDING", "fixture");
    retry_and_finish(&g).await;
    assert_eq!(doc_state(pool, "offline-z").await, "ACK");
    assert_eq!(row_state(pool, shift).await, "CLOSED");
}

/// Day one offline with the seam open: shift 1 (open, sale, Z) detached, shift 2 (open, sale)
/// current; the drain's send `reject_at` refused (2 = shift 1's sale, 5 = shift 2's sale).
async fn stopped_across_shifts(g: &Gateway, reject_at: usize) -> (ShiftId, ShiftId) {
    let pool = g.app.db();
    go_offline(g, 16).await;
    issue(g, CASHIER_A, "SHIFT_OPEN", "a-open-1", NO_GOODS).await;
    let first = current(pool).await;
    issue(g, CASHIER_A, "SELL", "a-sell-1", CASH_SALE).await;
    issue(g, CASHIER_A, "Z_REPORT", "a-z-1", NO_GOODS).await;
    issue(g, CASHIER_B, "SHIFT_OPEN", "b-open-2", NO_GOODS).await;
    let second = current(pool).await;
    issue(g, CASHIER_B, "SELL", "b-sell-2", CASH_SALE).await;
    link_back(g).await;
    g.tax.reject_send_in(reject_at);
    stop(g).await;
    assert_eq!(row_state(pool, first).await, RMR, "fixture");
    assert_eq!(row_state(pool, second).await, RMR, "fixture");
    (first, second)
}

async fn both_shifts_delivered_after_the_retry(reject_at: usize) {
    let g = gateway(Seam::Open).await;
    let pool = g.app.db();
    let (first, second) = stopped_across_shifts(&g, reject_at).await;
    retry_and_finish(&g).await;
    assert_eq!(row_state(pool, first).await, "CLOSED");
    assert_eq!(projection(pool).await, ("OPENED".to_string(), Some(second)));
}

/// Case 2d. Two shifts, the refused document in the detached shift.
#[tokio::test]
async fn two_shifts_are_delivered_after_the_retry_of_the_detached_shifts_sale() {
    both_shifts_delivered_after_the_retry(2).await;
}

/// Case 2e. Two shifts, the refused document in the current shift.
#[tokio::test]
async fn two_shifts_are_delivered_after_the_retry_of_the_current_shifts_sale() {
    both_shifts_delivered_after_the_retry(5).await;
}

/// Case 2f. The session's BEGIN refused: sent again, accepted, the drain finishes.
#[tokio::test]
async fn a_refused_session_begin_is_sent_again() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
    let shift = current(pool).await;
    go_offline(&g, 10).await;
    issue(&g, CASHIER_A, "SELL", "offline-sell-1", CASH_SALE).await;
    link_back(&g).await;
    g.tax.reject_send_in(0); // the BEGIN ← refused
    stop(&g).await;
    let begin: String = sqlx::query_scalar(
        "SELECT state FROM fiscal_documents WHERE fiscal_number = ? \
         AND doc_type = 'OFFLINE_SESSION_BEGIN'",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(begin, "SENDING", "fixture: the BEGIN held");
    retry_and_finish(&g).await;
    assert_eq!(projection(pool).await, ("OPENED".to_string(), Some(shift)));
}

// ─── 3–4. the transient holds ──────────────────────────────────────────────────

/// Case 3a. The link drops in the middle of the drain: the send of the second offline sale never
/// leaves (the stub's connect failure: a real gRPC channel whose connection is closed before the
/// handshake) — the register stops as today (no shift escalated). The link back, the window
/// passed, the press: `lastChk` shows the first sale, the document is sent, accepted; the drain
/// finishes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_send_that_never_left_is_sent_again_and_the_drain_finishes() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
    let shift = current(pool).await;
    go_offline(&g, 10).await;
    for i in 1..=3 {
        issue(
            &g,
            CASHIER_A,
            "SELL",
            &format!("offline-sell-{i}"),
            CASH_SALE,
        )
        .await;
    }
    link_back(&g).await;
    let relay = accept_and_close_relay().await;
    g.tax.cut_link(2, Some(relay)); // the BEGIN, the first sale; the second never leaves
    stop(&g).await;
    let evidence: (String, String, String) = sqlx::query_as(
        "SELECT submission_certainty, evidence_kind, evidence_text FROM delivery_reservation \
         WHERE fiscal_number = ? AND apply_state = 'PENDING_APPLY'",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(
        evidence,
        (
            "SUBMITTED_UNKNOWN".to_string(),
            "NoResponse".to_string(),
            "LocalHandshakeFailure".to_string()
        ),
        "fixture: the send never left"
    );
    assert_eq!(
        row_state(pool, shift).await,
        "OPENED",
        "fixture: no escalation"
    );
    g.tax.cut_link(0, None);
    let_the_window_pass(pool).await;

    let report = press(&g).await;
    assert_accepted(&report, Some(2));
    assert_eq!(
        g.tax
            .sent_with(&offline_number(pool, "offline-sell-2").await)
            .len(),
        1
    );
    the_drain_finishes(&g).await;
}

/// Case 3b. A lost answer the tax service did NOT get (the request lost on its way): the press
/// sends the document, accepted; the drain finishes.
#[tokio::test]
async fn a_lost_answer_the_tax_service_did_not_get_is_sent_again() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
    go_offline(&g, 10).await;
    issue(&g, CASHIER_A, "SELL", "offline-sell-1", CASH_SALE).await;
    issue(&g, CASHIER_A, "SELL", "offline-sell-2", CASH_SALE).await;
    link_back(&g).await;
    g.tax.drop_send_in(2); // the BEGIN, the first sale, the second ← lost, not taken
    stop(&g).await;
    let_the_window_pass(pool).await;
    let report = press(&g).await;
    assert_accepted(&report, Some(2));
    the_drain_finishes(&g).await;
}

/// Case 4. A lost answer the tax service DID get: the press sends nothing (the stub's counter),
/// accepts the document with the id `lastChk` shows (`last_chk`), and the drain finishes — no
/// window to wait for, nothing goes on the wire.
#[tokio::test]
async fn a_lost_answer_the_tax_service_got_is_accepted_without_a_send() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
    go_offline(&g, 10).await;
    issue(&g, CASHIER_A, "SELL", "offline-sell-1", CASH_SALE).await;
    issue(&g, CASHIER_A, "SELL", "offline-sell-2", CASH_SALE).await;
    link_back(&g).await;
    g.tax.lose_answer_in(2); // the second sale ← taken, its answer lost
    stop(&g).await;
    let taken = offline_number(pool, "offline-sell-2").await;
    let sends = g.tax.sends();

    let report = press(&g).await;
    assert_accepted(&report, None);
    assert_eq!(g.tax.sends(), sends, "nothing is sent");
    assert_eq!(
        server_number(pool, "offline-sell-2").await.as_deref(),
        Some(taken.as_str())
    );
    let accepted = rows(pool, RETRY_ACCEPTED_EVENT).await;
    assert_eq!(accepted[0].2["proof"], "last_chk", "{:?}", accepted[0]);
    assert!(rows(pool, OPERATOR_DELIVERY_RETRY_EVENT).await.is_empty());
    the_drain_finishes(&g).await;
}

// ─── 5–6. refused again; no answer ─────────────────────────────────────────────

/// Case 5. Refused again, three times: each press changes nothing (the ledger equal; only the
/// attempt's rows are added), the register still stopped, exit 65 with the new code; the fourth
/// press is accepted — five wire attempts in all, beyond the resolver's three (no cap for a
/// person's decision).
#[tokio::test]
async fn refused_again_changes_nothing_and_four_presses_are_possible() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    stopped_online_shift(&g, -5).await;
    for round in 1..=3 {
        let_the_window_pass(pool).await;
        g.tax.reject_send_with(0, -9);
        let before = ledger(pool).await;
        let report = press(&g).await;
        assert_refused(&report, 65, "DELIVERY_RETRY_REFUSED_AGAIN");
        assert!(said(&report).contains("-9"), "the new code: {report:?}");
        assert_eq!(ledger(pool).await, before, "round {round}: nothing changed");
        assert_eq!(node_mode(pool).await, "STOP_MODE");
        assert_eq!(doc_state(pool, "offline-sell-2").await, "SENDING");
    }
    let retried = rows(pool, OPERATOR_DELIVERY_RETRY_EVENT).await;
    assert_eq!(retried.len(), 3);
    assert!(retried
        .iter()
        .all(|r| r.2["verdict"] == "Refused" && r.2["code"] == -9));
    let_the_window_pass(pool).await;
    let report = press(&g).await;
    assert_accepted(&report, Some(5));
    assert_eq!(wire_attempts(pool, "offline-sell-2").await, 5);
    the_drain_finishes(&g).await;
}

/// Case 6a. No answer to the re-send (the tax service took it): the hold stays (exit 75); the
/// next press finds the document in `lastChk` and accepts it without a send.
#[tokio::test]
async fn no_answer_then_the_next_press_accepts_what_the_tax_service_got() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    stopped_online_shift(&g, -5).await;
    let_the_window_pass(pool).await;
    g.tax.lose_answer_in(0);
    let before = ledger(pool).await;
    let report = press(&g).await;
    assert_refused(&report, 75, "DELIVERY_RETRY_NO_ANSWER");
    assert_eq!(ledger(pool).await, before, "the hold stays");
    let sends = g.tax.sends();
    let report = press(&g).await;
    assert_accepted(&report, None);
    assert_eq!(g.tax.sends(), sends, "nothing is sent");
    the_drain_finishes(&g).await;
}

/// Case 6b. No answer to the re-send (the tax service did NOT get it): the hold stays; the next
/// press, after the window, finds the predecessor in `lastChk` and sends again (attempt 3).
#[tokio::test]
async fn no_answer_then_the_next_press_sends_again_what_it_did_not_get() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    stopped_online_shift(&g, -5).await;
    let_the_window_pass(pool).await;
    g.tax.drop_send_in(0);
    let report = press(&g).await;
    assert_refused(&report, 75, "DELIVERY_RETRY_NO_ANSWER");
    assert_eq!(node_mode(pool).await, "STOP_MODE");
    let_the_window_pass(pool).await;
    let report = press(&g).await;
    assert_accepted(&report, Some(3));
    the_drain_finishes(&g).await;
}

/// Case 6c. The tax service took the document but its `lastChk` lags once (still the
/// predecessor): the press sends; the exact copy is refused `-12` naming the document's own hash
/// (as the test server does) — `lastChk` asked once more shows it, and it is accepted
/// (`resend_duplicate_refusal`). Registered once.
#[tokio::test]
async fn a_copy_refusal_then_last_chk_showing_ours_accepts_it() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
    go_offline(&g, 10).await;
    issue(&g, CASHIER_A, "SELL", "offline-sell-1", CASH_SALE).await;
    issue(&g, CASHIER_A, "SELL", "offline-sell-2", CASH_SALE).await;
    link_back(&g).await;
    g.tax.lose_answer_in(2);
    stop(&g).await;
    g.tax.refuse_copies();
    g.tax.lag_once();
    let_the_window_pass(pool).await;
    let report = press(&g).await;
    assert_accepted(&report, Some(2));
    let accepted = rows(pool, RETRY_ACCEPTED_EVENT).await;
    assert_eq!(
        accepted[0].2["proof"], "resend_duplicate_refusal",
        "{:?}",
        accepted[0]
    );
    the_drain_finishes(&g).await;
}

// ─── 7. the refusals ────────────────────────────────────────────────────────────

/// A refusal: exit `exit`, `code` said, nothing sent, the ledger unchanged; `recorded` — one
/// Warning `DELIVERY_RETRY_REFUSED` row besides the call's Info row, else nothing above Info.
async fn assert_refused_changing_nothing(g: &Gateway, exit: i32, code: &str, recorded: bool) {
    let pool = g.app.db();
    let before = ledger(pool).await;
    let sends = g.tax.sends();
    let mark = audit_mark(pool).await;
    let report = press(g).await;
    assert_refused(&report, exit, code);
    assert_eq!(g.tax.sends(), sends, "nothing sent");
    assert_eq!(ledger(pool).await, before, "nothing changed");
    let since = audit_since(pool, mark).await;
    if recorded {
        assert_eq!(
            since,
            vec![
                (RETRY_REFUSED_EVENT.to_string(), "WARNING".to_string()),
                ("OPERATOR_ACTION".to_string(), "INFO".to_string()),
            ]
        );
        let row = &rows(pool, RETRY_REFUSED_EVENT).await[0].2;
        assert_eq!(row["code"], code, "{row}");
    } else {
        nothing_above_info_since(pool, mark).await;
    }
}

/// T1 — nothing held: a register at work online.
#[tokio::test]
async fn t1_a_register_with_nothing_held_is_refused() {
    let g = gateway(Seam::Closed).await;
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
    assert_refused_changing_nothing(&g, 64, "DELIVERY_RETRY_NOT_A_DRAIN_HOLD", true).await;
}

/// T1 — the register at work OFFLINE (its session still `OPEN`, a sale issued in it): nothing is
/// being delivered yet. Since an `OPEN` session may be a drain hold's (after an interrupted drain,
/// `held_resolution::DRAIN_HOLD_SESSION_STATES`), its state alone no longer refuses: the operator
/// is told that no document is held. (The name is from before that; a test is not renamed.)
#[tokio::test]
async fn t1_a_register_working_offline_is_refused_naming_its_session() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
    go_offline(&g, 10).await;
    issue(&g, CASHIER_A, "SELL", "offline-sell-1", CASH_SALE).await;
    assert_eq!(session_states(pool).await, vec!["OPEN"], "fixture");
    assert_refused_changing_nothing(&g, 64, "DELIVERY_RETRY_NOT_A_DRAIN_HOLD", true).await;
    let row = &rows(pool, RETRY_REFUSED_EVENT).await[0].2;
    assert!(
        row["message"]
            .as_str()
            .unwrap()
            .contains("no document of the register is held for a ruling"),
        "{row}"
    );
}

/// T1 — an ONLINE held document that is not one of the kinds sent again: a `SHIFT_CLOSE` (a held
/// online sale, shift open or Z is taken — section 10). The refusal says so and what the document
/// has instead; the page offers no button.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t1_an_online_held_document_is_refused() {
    use admin_ui_common::{get, send};
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
    g.tax.drop_send_in(0);
    drive(&g, CASHIER_A, "SHIFT_CLOSE", "online-close", NO_GOODS).await;
    assert_eq!(node_mode(pool).await, "STOP_MODE", "fixture: held online");
    assert_eq!(doc_state(pool, "online-close").await, "SENDING", "fixture");
    let_the_window_pass(pool).await;
    assert_refused_changing_nothing(&g, 64, "DELIVERY_RETRY_NOT_A_DRAIN_HOLD", true).await;
    let row = &rows(pool, RETRY_REFUSED_EVENT).await[0].2;
    let message = row["message"].as_str().unwrap();
    assert!(
        message.contains("SHIFT_CLOSE) was issued online")
            && message.contains("a document of this type issued online is not sent again")
            && message.contains("resolve-operator-pending"),
        "{message}"
    );
    let router = admin_router(&g, runner(&g));
    let (cookie, _) = operator_actions_common::sign_in(&router).await;
    let path = format!("/kasa/{FN}/obsluhovuvannia");
    let page = send(&router, get(&path, Some(&cookie))).await;
    assert!(
        !offered(&page.body).contains(&"retry-delivery".to_string()),
        "{}",
        page.body
    );
}

/// The name is historical (a rename is a removal for the test inventory): since the held session END
/// became a hold like any other (2026-12-22) a held END is taken by «Передати ще раз», not refused.
///
/// T1 — the session's END held (its answer lost): an online issuance, and still taken — by the
/// resolver's own definition of it (the whole of it: `held_session_end.rs`). Refused, changing
/// nothing, only when its stop put the shift in manual reconciliation: such an END waits for its
/// ruling.
#[tokio::test]
async fn t1_a_held_session_end_is_refused() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
    go_offline(&g, 10).await;
    issue(&g, CASHIER_A, "SELL", "offline-sell-1", CASH_SALE).await;
    link_back(&g).await;
    g.tax.drop_send_in(2); // the BEGIN, the sale, the END ← lost
    let _ = drain_tick(&g).await;
    let end: String = sqlx::query_scalar(
        "SELECT state FROM fiscal_documents WHERE fiscal_number = ? \
         AND doc_type = 'OFFLINE_SESSION_END'",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(end, "SENDING", "fixture: the END held");
    assert_eq!(node_mode(pool).await, "STOP_MODE", "fixture");
    let_the_window_pass(pool).await;
    let sends = g.tax.sends();
    let report = press(&g).await;
    assert_eq!(report.exit_code, 0, "{report:?}");
    assert_eq!(g.tax.sends(), sends + 1, "sent again");
    assert_eq!(node_mode(pool).await, "GOING_ONLINE");

    // The same hold (class of a lost answer) after a stop that escalated the shift: an answer
    // with another document's id.
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
    go_offline(&g, 10).await;
    issue(&g, CASHIER_A, "SELL", "offline-sell-1", CASH_SALE).await;
    link_back(&g).await;
    g.tax.answer_another_id_in(2);
    let _ = drain_tick(&g).await;
    assert_eq!(node_mode(pool).await, "STOP_MODE", "fixture");
    assert_eq!(projection(pool).await.0, RMR, "fixture: the stop escalated");
    let_the_window_pass(pool).await;
    assert_refused_changing_nothing(&g, 64, "DELIVERY_RETRY_NOT_A_DRAIN_HOLD", true).await;
}

/// T2 — the register BLOCKED (`-11`, the 168-hour limit, on an offline sale).
#[tokio::test]
async fn t2_a_blocked_register_is_refused() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
    go_offline(&g, 10).await;
    issue(&g, CASHIER_A, "SELL", "offline-sell-1", CASH_SALE).await;
    link_back(&g).await;
    g.tax.reject_send_with(1, -11);
    let _ = drain_tick(&g).await;
    assert_eq!(node_mode(pool).await, "BLOCKED", "fixture");
    assert_eq!(
        doc_state(pool, "offline-sell-1").await,
        "SENDING",
        "fixture"
    );
    assert_refused_changing_nothing(&g, 64, "DELIVERY_RETRY_NODE_MODE", true).await;
}

/// T3 — an answer whose verdict cannot be read (`-4`, `ProbeRequired`) is not sent again.
#[tokio::test]
async fn t3_an_unreadable_answer_is_not_sent_again() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    stopped_online_shift(&g, -4).await;
    let class: Option<String> = sqlx::query_scalar(
        "SELECT routing_class FROM delivery_reservation \
         WHERE fiscal_number = ? AND apply_state = 'PENDING_APPLY'",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(class.as_deref(), Some("ProbeRequired"), "fixture");
    let_the_window_pass(pool).await;
    assert_refused_changing_nothing(&g, 64, "DELIVERY_RETRY_CLASS_NOT_RETRIED", true).await;
}

/// What the door's own permit says of the register's hold under the operator's authority, in a
/// transaction of its own, as `resend_held` asks it.
async fn the_operators_permit(pool: &SqlitePool) -> Result<&'static str, String> {
    use prro::db::repositories::delivery_reservation::{
        authorize_resend_as_for_testing, ResendAuthority,
    };
    let (reservation, envelope): (Vec<u8>, Vec<u8>) = sqlx::query_as(
        "SELECT reservation_id, envelope_hash FROM delivery_reservation \
         WHERE fiscal_number = ? AND apply_state = 'PENDING_APPLY'",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap();
    let reservation: [u8; 16] = reservation.try_into().unwrap();
    let envelope: [u8; 32] = envelope.try_into().unwrap();
    prro::db::tx::with_immediate(pool, move |tx| {
        Box::pin(async move {
            let authority = ResendAuthority::operator(None);
            let permit =
                authorize_resend_as_for_testing(tx, reservation, &envelope, &authority).await;
            Ok::<_, anyhow::Error>(match permit {
                Ok(_) => Ok("permitted"),
                Err(refused) => Err(format!("{refused:?}")),
            })
        })
    })
    .await
    .expect("the transaction runs")
}

/// T3 is judged twice: by the checks of the press, and by the door's permit in the transaction that
/// would spend the attempt. The checks speak first, so the permit is asked here itself, over the
/// same hold right after the refused press: a hold that is not the session's END and whose class is
/// not sent again gets no permit — a drain's (`-4`) and an online sale's (`-6`) — and no attempt is
/// spent.
#[tokio::test]
async fn t3_the_doors_own_permit_refuses_a_class_not_sent_again() {
    for (online, code, class) in [
        (false, -4, "ProbeRequired"),
        (true, -6, "OperatorEscalation"),
    ] {
        let g = gateway(Seam::Closed).await;
        let pool = g.app.db();
        let held = if online {
            issue_online(&g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
            g.tax.reject_send_with(0, code);
            drive(&g, CASHIER_A, "SELL", "online-sell", CASH_SALE).await;
            "online-sell"
        } else {
            stopped_online_shift(&g, code).await;
            "offline-sell-2"
        };
        assert_eq!(doc_state(pool, held).await, "SENDING", "fixture: held");
        let_the_window_pass(pool).await;
        assert_refused_changing_nothing(&g, 64, "DELIVERY_RETRY_CLASS_NOT_RETRIED", true).await;

        let before = ledger(pool).await;
        assert_eq!(
            the_operators_permit(pool).await,
            Err(format!("ClassNotRetried {{ class: Some({class:?}) }}")),
            "{held}: no permit"
        );
        assert_eq!(ledger(pool).await, before, "{held}: nothing changed");
        assert_eq!(wire_attempts(pool, held).await, 1, "{held}: none spent");
    }
}

/// T4 — a hold boot rebuilt around a lost `node_state` row (its NC-03 mark on the register).
#[tokio::test]
async fn t4_a_restored_hold_is_refused() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    stopped_online_shift(&g, -5).await;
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
    assert_refused_changing_nothing(&g, 64, "DELIVERY_RETRY_RESTORED_HOLD", true).await;
}

/// `CHAIN_POSITION_UNKNOWN` — `lastChk` shows a document that is neither the held one nor its
/// predecessor nor any other of this register: nothing sent, the sentence names what the tax
/// service showed.
#[tokio::test]
async fn a_latest_check_elsewhere_is_refused_chain_position_unknown() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    stopped_online_shift(&g, -5).await;
    let foreign = g.tax.show_a_foreign_check();
    let_the_window_pass(pool).await;
    assert_refused_changing_nothing(&g, 65, "DELIVERY_RETRY_CHAIN_POSITION_UNKNOWN", true).await;
    let row = &rows(pool, RETRY_REFUSED_EVENT).await[0].2;
    assert!(row["message"].as_str().unwrap().contains(foreign), "{row}");
}

/// `ANSWER_BEHIND` — `lastChk` shows an OLDER document of the register's (its online sale before the
/// outage), or says that it holds no document of a register it has already taken documents of: its
/// answer is behind. "Later", exit 75, nothing sent, nothing changed; its next answer (the document
/// before the held one) sends it (G4, G7).
#[tokio::test]
async fn a_latest_check_that_is_behind_is_refused_answer_behind() {
    for behind in ["older", "not-found", "empty"] {
        let g = gateway(Seam::Closed).await;
        let pool = g.app.db();
        stopped_online_shift(&g, -5).await;
        let latest = g.tax.accepted().last().unwrap().clone();
        let_the_window_pass(pool).await;
        match behind {
            "older" => g.tax.show_as_latest("DPS-SFN-1"),
            empty => g.tax.show_no_document(empty == "not-found"),
        }
        assert_refused_changing_nothing(&g, 75, "DELIVERY_RETRY_ANSWER_BEHIND", false).await;

        g.tax.last_chk_holds_none_no_more();
        g.tax.show_as_latest(&latest);
        assert_accepted(&press(&g).await, Some(2));
    }
}

/// The stored signed file no longer hashes to the first send's envelope: never sent — refused
/// `NOT_PERMITTED` (65), the door's one Critical `HELD_RESEND_BYTES_DIFFER` row with the operator's
/// authority, no attempt recorded.
#[tokio::test]
async fn other_stored_bytes_are_never_sent() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    stopped_online_shift(&g, -5).await;
    sqlx::query(
        "UPDATE document_files SET content = ? WHERE kind = 'SIGNED_XML' AND document_id = \
         (SELECT fd.document_id FROM fiscal_documents fd \
          JOIN ingress_inbox i ON i.request_id = fd.request_id \
          WHERE i.idempotency_key = 'offline-sell-2' AND fd.fiscal_number = ?)",
    )
    .bind(b"other bytes".to_vec())
    .bind(FN)
    .execute(pool)
    .await
    .unwrap();
    let_the_window_pass(pool).await;
    let before = ledger(pool).await;
    let sends = g.tax.sends();
    let report = press(&g).await;
    assert_refused(&report, 65, "DELIVERY_RETRY_NOT_PERMITTED");
    assert_eq!(g.tax.sends(), sends, "nothing sent");
    assert_eq!(ledger(pool).await, before, "nothing changed");
    assert_eq!(wire_attempts(pool, "offline-sell-2").await, 1, "no attempt");
    let differ = rows(pool, "HELD_RESEND_BYTES_DIFFER").await;
    assert_eq!(differ.len(), 1, "{differ:?}");
    assert_eq!(differ[0].0, "CRITICAL");
    assert_eq!(differ[0].2["authority"], "operator", "{:?}", differ[0]);
}

/// `TooSoon` — the first send is younger than the window: "wait", exit 75, nothing sent.
#[tokio::test]
async fn inside_the_window_the_press_says_wait() {
    let g = gateway(Seam::Closed).await;
    stopped_online_shift(&g, -5).await;
    assert_refused_changing_nothing(&g, 75, "DELIVERY_RETRY_TOO_SOON", false).await;
}

/// The tax service cannot be asked: "later", exit 75, nothing sent, nothing above Info.
#[tokio::test]
async fn when_the_tax_service_cannot_be_asked_the_press_says_later() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    stopped_online_shift(&g, -5).await;
    let_the_window_pass(pool).await;
    g.tax.last_chk_down(true);
    assert_refused_changing_nothing(&g, 75, "DELIVERY_RETRY_TAX_SERVICE_UNAVAILABLE", false).await;
}

/// A "not accepted offline" ruling right after an operator's re-send that got no answer waits
/// out the resend window (the tax service may still take it) — the guard the resolver's resends
/// have, for a hold the operator resent (here a definite refusal's).
#[tokio::test]
async fn a_not_accepted_ruling_waits_out_the_window_of_an_operator_resend() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    stopped_online_shift(&g, -5).await;
    let_the_window_pass(pool).await;
    g.tax.drop_send_in(0);
    assert_refused(&press(&g).await, 75, "DELIVERY_RETRY_NO_ANSWER");
    let rid: [u8; 16] = sqlx::query_scalar::<_, Vec<u8>>(
        "SELECT reservation_id FROM delivery_reservation \
         WHERE fiscal_number = ? AND apply_state = 'PENDING_APPLY'",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap()
    .try_into()
    .unwrap();
    let refused = prro::admin::resolve_operator_pending(
        pool,
        FN,
        rid,
        prro::db::repositories::delivery_reservation::OperatorResolution::NotAcceptedOffline,
    )
    .await;
    let message = format!("{refused:?}");
    assert!(message.contains("still inside its window"), "{message}");
    assert_eq!(doc_state(pool, "offline-sell-2").await, "SENDING");
}

/// The stub tax service on whose wire the process dies: a send leaves (`left` says so) and its
/// call never returns; every other question is answered by the stub.
struct DiesInTheSend<'a> {
    tax: &'a TaxService,
    left: tokio::sync::Notify,
}

#[async_trait::async_trait]
impl DpsChannel for DiesInTheSend<'_> {
    async fn send_chk(&self, _: CheckEnvelope) -> Result<CheckAck, DpsError> {
        self.left.notify_one();
        std::future::pending().await
    }
    async fn send_chk_observed(
        &self,
        envelope: CheckEnvelope,
    ) -> (Result<CheckAck, DpsError>, RawSendObservation) {
        scripted_observation(self.send_chk(envelope).await)
    }
    async fn last_chk(&self, sign: &CheckSignBlob) -> Result<CheckAck, DpsError> {
        self.tax.last_chk(sign).await
    }
    async fn ping(&self, envelope: CheckEnvelope) -> Result<CheckAck, DpsError> {
        self.tax.ping(envelope).await
    }
    async fn status_rro(&self, sign: &CheckSignBlob) -> Result<StatusSnapshot, DpsError> {
        self.tax.status_rro(sign).await
    }
    async fn info_rro(&self, sign: &CheckSignBlob) -> Result<RroInfo, DpsError> {
        self.tax.info_rro(sign).await
    }
    async fn ask_offline_codes(
        &self,
        envelope: CheckEnvelope,
    ) -> Result<OfflineCodesResponse, DpsError> {
        self.tax.ask_offline_codes(envelope).await
    }
}

/// The process dies between the operator's re-send and its result: the second send's trace row and
/// the intent row are there, the `OPERATOR_DELIVERY_RETRY` row (written only with the result) is
/// not. The hold is a definite refusal's, not a transient one. The tax service may still be taking
/// that send, so a "not accepted offline" ruling inside its window is refused and changes nothing
/// (with it the sale would be written off and the later ones cancelled while the tax service
/// registers it); after the window the ruling passes.
#[tokio::test]
async fn a_not_accepted_ruling_waits_out_the_window_of_a_resend_the_process_died_in() {
    use prro::db::repositories::delivery_reservation::OperatorResolution;
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    stopped_online_shift(&g, -5).await;
    let_the_window_pass(pool).await;

    // The real door, its future dropped inside the wire call.
    let wire = DiesInTheSend {
        tax: &g.tax,
        left: tokio::sync::Notify::new(),
    };
    let sign = fn_sign();
    tokio::select! {
        done = prro::admin::retry_delivery_by(pool, &wire, &sign, FN, None, &SystemClock) => {
            panic!("fixture: the re-send must not return: {done:?}")
        }
        () = wire.left.notified() => {}
    }
    assert_eq!(wire_attempts(pool, "offline-sell-2").await, 2, "fixture");
    assert_eq!(rows(pool, "HELD_RESEND_INTENT").await.len(), 1, "fixture");
    assert!(rows(pool, "HELD_RESEND_RESULT").await.is_empty(), "fixture");
    assert!(
        rows(pool, OPERATOR_DELIVERY_RETRY_EVENT).await.is_empty(),
        "fixture: the death left no mark of the operator's re-send"
    );
    let (rid, class): (Vec<u8>, Option<String>) = sqlx::query_as(
        "SELECT reservation_id, routing_class FROM delivery_reservation \
         WHERE fiscal_number = ? AND apply_state = 'PENDING_APPLY'",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(class.as_deref(), Some("TerminalReject"), "fixture");
    let rid: [u8; 16] = rid.try_into().unwrap();

    let before = ledger(pool).await;
    let refused = prro::admin::resolve_operator_pending(
        pool,
        FN,
        rid,
        OperatorResolution::NotAcceptedOffline,
    )
    .await;
    let message = format!("{refused:?}");
    assert!(
        message.contains("still inside its window (attempt 2, open=true)"),
        "{message}"
    );
    assert_eq!(ledger(pool).await, before, "nothing changed");
    assert!(rows(pool, "OPERATOR_COMPLETION").await.is_empty());

    let_the_window_pass(pool).await;
    prro::admin::resolve_operator_pending(pool, FN, rid, OperatorResolution::NotAcceptedOffline)
        .await
        .expect("allowed once the window has passed, the row still open");
    assert_eq!(node_mode(pool).await, "GOING_ONLINE");
    assert_eq!(doc_state(pool, "offline-sell-2").await, RMR);
    assert_eq!(doc_state(pool, "offline-sell-3").await, "CANCELLED");
}

// ─── 8. the automatic resolver is unchanged ─────────────────────────────────────

/// One automatic resolver pass, as the service's held-probe loop runs it.
async fn resolver_pass(
    g: &Gateway,
) -> prro::services::reconciliation::held_resolution::HeldOutcome {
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

/// Case 8. The automatic resolver still refuses to send an offline document that is not a
/// document of the session being delivered (`OfflineOrigin`, nothing sent; since slice E2 a
/// transient hold of the drain itself is the resolver's — `tests/drain_hold_auto_resend.rs`) —
/// and for an online held document its cap of three wire attempts in total still holds: two
/// resends, then no more.
#[tokio::test]
async fn the_resolver_still_refuses_an_offline_document_and_keeps_its_cap_online() {
    use prro::db::repositories::delivery_reservation::ResendRefused;
    use prro::services::reconciliation::held_resolution::{HeldOutcome, KeepReason};
    // An offline document held after a lost answer the tax service did not get, its session made
    // one that is not being delivered (CLOSED: not the register's live session — since bd
    // `PRRO_GATE-e69` step 3 an OPEN session is the drain hold's too, after an interrupt).
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
    go_offline(&g, 10).await;
    issue(&g, CASHIER_A, "SELL", "offline-sell-1", CASH_SALE).await;
    link_back(&g).await;
    g.tax.drop_send_in(1);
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
    assert_eq!(g.tax.sends(), sends, "the resolver sends nothing");

    // An online sale whose answer is lost twice more: the cap.
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
    g.tax.drop_send_in(0);
    drive(&g, CASHIER_A, "SELL", "online-sell", CASH_SALE).await;
    assert_eq!(node_mode(pool).await, "STOP_MODE", "fixture");
    for pass in 1..=2 {
        let_the_window_pass(pool).await;
        g.tax.drop_send_in(0);
        let outcome = resolver_pass(&g).await;
        assert!(
            matches!(
                outcome,
                HeldOutcome::Kept(KeepReason::ResendUnanswered { .. })
            ),
            "pass {pass}: {outcome:?}"
        );
    }
    assert_eq!(wire_attempts(pool, "online-sell").await, 3);
    let_the_window_pass(pool).await;
    let sends = g.tax.sends();
    assert_eq!(
        resolver_pass(&g).await,
        HeldOutcome::Kept(KeepReason::ResendAttemptsSpent { used: 3 })
    );
    assert_eq!(g.tax.sends(), sends, "no fourth attempt");
}

// ─── 9. the two entrances ───────────────────────────────────────────────────────

/// Case 9a. `prro admin retry-delivery` through the running service's control channel: refused
/// with nothing held (64), "wait" inside the window (75), accepted after it (0) — the command
/// line's actor (none) on its rows.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_command_line_retries_through_the_running_service_with_its_exit_codes() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    let channel = open_channel(&g, runner(&g)).await;
    let request = || ActionRequest::RetryDelivery {
        fiscal_number: FN.into(),
    };
    let nothing = run_command(&g.config_path, request(), None).await;
    assert_refused(&nothing, 64, "DELIVERY_RETRY_NOT_A_DRAIN_HOLD");

    stopped_online_shift(&g, -5).await;
    let early = run_command(&g.config_path, request(), None).await;
    assert_refused(&early, 75, "DELIVERY_RETRY_TOO_SOON");
    let_the_window_pass(pool).await;
    let done = run_command(&g.config_path, request(), None).await;
    assert_accepted(&done, Some(2));
    channel.close().await;
    let retried = rows(pool, OPERATOR_DELIVERY_RETRY_EVENT).await;
    assert_eq!(retried[0].1, None, "the command line's actor");
    the_drain_finishes(&g).await;
}

/// The actions the page offers: the `…/obsluhovuvannia/<command>` its forms post to.
fn offered(body: &str) -> Vec<String> {
    let marker = format!("action=\"/kasa/{FN}/obsluhovuvannia/");
    body.match_indices(&marker)
        .map(|(at, _)| {
            let rest = &body[at + marker.len()..];
            rest[..rest.find('"').unwrap()].to_string()
        })
        .collect()
}

const EXPLAINED: &str = "Податкова не має цього документа. Каса надішле той самий документ ще \
     раз; якщо податкова прийме — передача продовжиться.";

/// Case 9b. The maintenance page offers «Передати ще раз» exactly when step 1 passes: not on a
/// register at work; on a drain stop, with its explanation; the confirmation changes nothing; the
/// confirmed POST sends and accepts (the page's actor on the rows) and says so; then no button.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_page_offers_the_button_exactly_when_step_one_passes() {
    use admin_ui_common::{get, post, send};
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    let router = admin_router(&g, runner(&g));
    let (cookie, csrf) = operator_actions_common::sign_in(&router).await;
    let path = format!("/kasa/{FN}/obsluhovuvannia");

    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
    let at_work = send(&router, get(&path, Some(&cookie))).await;
    assert!(
        !offered(&at_work.body).contains(&"retry-delivery".to_string()),
        "{}",
        at_work.body
    );

    issue_online(&g, CASHIER_A, "SELL", "online-sell", CASH_SALE).await;
    go_offline(&g, 10).await;
    for i in 1..=3 {
        issue(
            &g,
            CASHIER_A,
            "SELL",
            &format!("offline-sell-{i}"),
            CASH_SALE,
        )
        .await;
    }
    link_back(&g).await;
    g.tax.reject_send_in(2);
    stop(&g).await;
    let stopped = send(&router, get(&path, Some(&cookie))).await;
    assert!(
        offered(&stopped.body).contains(&"retry-delivery".to_string()),
        "{}",
        stopped.body
    );
    assert!(
        stopped.body.contains("Передати ще раз…"),
        "{}",
        stopped.body
    );
    assert!(stopped.body.contains(EXPLAINED), "{}", stopped.body);

    let action = format!("{path}/retry-delivery");
    let before = ledger(pool).await;
    let sends = g.tax.sends();
    let confirm = send(
        &router,
        post(&action, Some(&cookie), &[("csrf", csrf.as_str())]),
    )
    .await;
    assert_eq!(confirm.status.as_u16(), 200, "{}", confirm.body);
    assert!(confirm.body.contains(EXPLAINED), "{}", confirm.body);
    assert_eq!(
        ledger(pool).await,
        before,
        "the confirmation changes nothing"
    );
    assert_eq!(g.tax.sends(), sends);

    let_the_window_pass(pool).await;
    let done = send(
        &router,
        post(
            &action,
            Some(&cookie),
            &[("csrf", csrf.as_str()), ("confirm", "1")],
        ),
    )
    .await;
    assert_eq!(done.status.as_u16(), 200, "{}", done.body);
    let id = g.tax.refused_id();
    assert!(
        done.body.contains("Податкова прийняла документ № "),
        "{}",
        done.body
    );
    assert!(done.body.contains(&id), "{}", done.body);
    let retried = rows(pool, OPERATOR_DELIVERY_RETRY_EVENT).await;
    assert_eq!(
        retried[0].1.as_deref(),
        Some(prro::admin_ui::AUDIT_ACTOR),
        "the page's actor"
    );

    let after = send(&router, get(&path, Some(&cookie))).await;
    assert!(
        !offered(&after.body).contains(&"retry-delivery".to_string()),
        "{}",
        after.body
    );
}

// ─── 10. an online document held after a lost answer ─────────────────────────────

/// A shift opened online, then an online sale (`online-sell`) with no answer — `taken` by the tax
/// service or not: held, the register stopped, no offline session. Returns the shift.
async fn held_online_sale(g: &Gateway, taken: bool) -> ShiftId {
    let pool = g.app.db();
    issue_online(g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
    let shift = current(pool).await;
    if taken {
        g.tax.lose_answer_in(0);
    } else {
        g.tax.drop_send_in(0);
    }
    drive(g, CASHIER_A, "SELL", "online-sell", CASH_SALE).await;
    assert_eq!(node_mode(pool).await, "STOP_MODE", "fixture: held online");
    assert_eq!(doc_state(pool, "online-sell").await, "SENDING", "fixture");
    assert!(session_states(pool).await.is_empty(), "fixture: no session");
    shift
}

/// The accepted online sale is confirmed to the end at once and the register sells again: the
/// cashier's repeated request answers with the accepted sale and sends nothing, a new sale goes
/// through, nothing registered twice, the oracle clean.
async fn the_register_sells_again(g: &Gateway, shift: ShiftId, id: &str) {
    let pool = g.app.db();
    assert_eq!(doc_state(pool, "online-sell").await, "ACK");
    assert_eq!(
        server_number(pool, "online-sell").await.as_deref(),
        Some(id)
    );
    assert_eq!(node_mode(pool).await, "ONLINE");
    assert_eq!(projection(pool).await, ("OPENED".to_string(), Some(shift)));
    let sends = g.tax.sends();
    issue_online(g, CASHIER_A, "SELL", "online-sell", CASH_SALE).await;
    assert_eq!(g.tax.sends(), sends, "the repeated request sends nothing");
    issue_online(g, CASHIER_A, "SELL", "online-sell-next", CASH_SALE).await;
    g.tax.assert_nothing_registered_twice();
    prro::db::invariant_scan::assert_clean(pool).await;
}

/// Case 10a. The service's own three attempts of an online sale are lost on their way: it only asks
/// from then on. The operator presses: `lastChk` shows the predecessor, the SAME bytes go a fourth
/// time, accepted — by the resolver's own acceptance (the document to `ACK` at once), the operator's
/// CRITICAL rows; no delivery to resume. The register sells again.
#[tokio::test]
async fn an_online_sale_past_the_services_attempts_is_sent_again() {
    use prro::services::reconciliation::held_resolution::{HeldOutcome, KeepReason};
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    let shift = held_online_sale(&g, false).await;
    for _ in 0..2 {
        let_the_window_pass(pool).await;
        g.tax.drop_send_in(0);
        resolver_pass(&g).await;
    }
    let_the_window_pass(pool).await;
    assert_eq!(
        resolver_pass(&g).await,
        HeldOutcome::Kept(KeepReason::ResendAttemptsSpent { used: 3 }),
        "fixture: the service's attempts are spent"
    );
    let sends = g.tax.sends();

    let report = press(&g).await;
    assert_accepted(&report, Some(4));
    assert!(
        report.stdout[0].contains(" document_state=ACK"),
        "{report:?}"
    );
    assert_eq!(report.stdout.len(), 1, "no delivery to resume: {report:?}");
    assert!(report.stderr.is_empty(), "{report:?}");
    assert_eq!(g.tax.sends(), sends + 1, "one send");
    {
        let all = g.tax.envelopes.lock().unwrap();
        let (first, last) = (&all[1], &all[all.len() - 1]);
        assert_eq!(first.wire_hash(), last.wire_hash(), "the same envelope");
    }
    let stored = stored_signed(pool, "online-sell").await;
    assert_eq!(
        g.tax.envelopes.lock().unwrap().last().unwrap().check_sign,
        stored,
        "the stored signed file"
    );
    let id = format!("DPS-SFN-{sends}");
    let retried = rows(pool, OPERATOR_DELIVERY_RETRY_EVENT).await;
    assert_eq!(retried.len(), 1, "{retried:?}");
    assert_eq!(retried[0].0, "CRITICAL");
    assert_eq!(retried[0].2["wire_attempt"], 4, "{:?}", retried[0]);
    let accepted = rows(pool, RETRY_ACCEPTED_EVENT).await;
    assert_eq!(accepted.len(), 1, "{accepted:?}");
    assert_eq!(accepted[0].0, "CRITICAL");
    assert_eq!(accepted[0].2["proof"], "resend_answer", "{:?}", accepted[0]);
    let completed = rows(pool, "OPERATOR_COMPLETION").await;
    assert_eq!(completed.len(), 1, "{completed:?}");
    assert_eq!(completed[0].0, "CRITICAL", "a person's");
    assert_eq!(completed[0].1, None, "the command line's actor");
    for event in ["DELIVERY_RESUMED_AFTER_STOP", "DELIVERY_RESUME_REFUSED"] {
        assert!(rows(pool, event).await.is_empty(), "{event}");
    }
    the_register_sells_again(&g, shift, &id).await;
}

/// Case 10b. The tax service got the online sale, only its answer was lost: the press sends nothing
/// and accepts it with the id `lastChk` shows.
#[tokio::test]
async fn an_online_sale_the_tax_service_got_is_accepted_without_a_send() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    let shift = held_online_sale(&g, true).await;
    let sends = g.tax.sends();
    let report = press(&g).await;
    assert_accepted(&report, None);
    assert_eq!(g.tax.sends(), sends, "nothing is sent");
    let accepted = rows(pool, RETRY_ACCEPTED_EVENT).await;
    assert_eq!(accepted[0].2["proof"], "last_chk", "{:?}", accepted[0]);
    assert!(rows(pool, OPERATOR_DELIVERY_RETRY_EVENT).await.is_empty());
    the_register_sells_again(&g, shift, "DPS-SFN-1").await;
}

/// Case 10c. `lastChk` shows a document that is neither the held online sale nor the one before it:
/// refused, nothing sent.
#[tokio::test]
async fn an_online_sale_over_a_foreign_tip_is_refused_and_nothing_is_sent() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
    issue_online(&g, CASHIER_A, "SELL", "online-sell-0", CASH_SALE).await;
    g.tax.drop_send_in(0);
    drive(&g, CASHIER_A, "SELL", "online-sell", CASH_SALE).await;
    assert_eq!(node_mode(pool).await, "STOP_MODE", "fixture: held online");
    let foreign = g.tax.show_a_foreign_check();
    let_the_window_pass(pool).await;
    assert_refused_changing_nothing(&g, 65, "DELIVERY_RETRY_CHAIN_POSITION_UNKNOWN", true).await;
    let row = &rows(pool, RETRY_REFUSED_EVENT).await[0].2;
    assert!(row["message"].as_str().unwrap().contains(foreign), "{row}");

    // An older document of the register's is not foreign: the answer is behind (G7).
    g.tax.show_as_latest("DPS-SFN-0");
    assert_refused(&press(&g).await, 75, "DELIVERY_RETRY_ANSWER_BEHIND");
}

/// Case 10d. An online SHIFT_OPEN held after a lost answer, the tax service showing its predecessor
/// (the Z before it): since 2026-12-22 taken like a sale (the test's name is from before; the kind
/// still refused, with its message, is in `t1_an_online_held_document_is_refused`) — the page
/// offers the button, the press sends it once and accepts it, the shift opens.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_online_shift_open_is_still_refused_and_the_refusal_says_why() {
    use admin_ui_common::{get, send};
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
    issue_online(&g, CASHIER_A, "SELL", "online-sell", CASH_SALE).await;
    issue_online(&g, CASHIER_A, "Z_REPORT", "online-z", NO_GOODS).await;
    g.tax.drop_send_in(0);
    drive(&g, CASHIER_A, "SHIFT_OPEN", "online-open-2", NO_GOODS).await;
    assert_eq!(node_mode(pool).await, "STOP_MODE", "fixture: held online");
    assert_eq!(doc_state(pool, "online-open-2").await, "SENDING", "fixture");
    let_the_window_pass(pool).await;
    let router = admin_router(&g, runner(&g));
    let (cookie, _) = operator_actions_common::sign_in(&router).await;
    let path = format!("/kasa/{FN}/obsluhovuvannia");
    let page = send(&router, get(&path, Some(&cookie))).await;
    assert!(
        offered(&page.body).contains(&"retry-delivery".to_string()),
        "{}",
        page.body
    );
    let sends = g.tax.sends();
    let report = press(&g).await;
    assert_accepted(&report, Some(2));
    assert_eq!(g.tax.sends(), sends + 1, "one send");
    assert_eq!(doc_state(pool, "online-open-2").await, "ACK");
    assert_eq!(projection(pool).await.0, "OPENED");
    assert_eq!(node_mode(pool).await, "ONLINE");
    issue_online(&g, CASHIER_A, "SELL", "online-sell-2", CASH_SALE).await;
    g.tax.assert_nothing_registered_twice();
    prro::db::invariant_scan::assert_clean(pool).await;
}

/// Case 10e. Inside the resend window of the first send: "wait", exit 75, nothing sent.
#[tokio::test]
async fn an_online_sale_inside_the_window_says_wait() {
    let g = gateway(Seam::Closed).await;
    held_online_sale(&g, false).await;
    assert_refused_changing_nothing(&g, 75, "DELIVERY_RETRY_TOO_SOON", false).await;
}

/// Case 10f. An online sale held for a definite answer (`-6`, the previous Z missing) — a class the
/// action sends again for a document of the drain, not for an online one: refused, nothing sent.
#[tokio::test]
async fn an_online_sale_held_for_a_definite_answer_is_refused() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
    g.tax.reject_send_with(0, -6);
    drive(&g, CASHIER_A, "SELL", "online-sell", CASH_SALE).await;
    assert_eq!(node_mode(pool).await, "STOP_MODE", "fixture: held online");
    let class: Option<String> = sqlx::query_scalar(
        "SELECT routing_class FROM delivery_reservation \
         WHERE fiscal_number = ? AND apply_state = 'PENDING_APPLY'",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(class.as_deref(), Some("OperatorEscalation"), "fixture");
    let_the_window_pass(pool).await;
    assert_refused_changing_nothing(&g, 64, "DELIVERY_RETRY_CLASS_NOT_RETRIED", true).await;
}

const ONLINE_EXPLAINED: &str = "Податкова не має цього документа. Каса надішле той самий документ \
     ще раз; якщо податкова прийме — каса знову прийматиме чеки.";

/// Case 10g. The maintenance page offers the button on a held online sale, with the words of an
/// online document (no delivery of offline documents to go on); the confirmed press accepts it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_page_offers_the_button_on_a_held_online_sale() {
    use admin_ui_common::{get, post, send};
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    let router = admin_router(&g, runner(&g));
    let (cookie, csrf) = operator_actions_common::sign_in(&router).await;
    let path = format!("/kasa/{FN}/obsluhovuvannia");
    let action = format!("{path}/retry-delivery");
    let shift = held_online_sale(&g, false).await;

    let stopped = send(&router, get(&path, Some(&cookie))).await;
    assert!(
        offered(&stopped.body).contains(&"retry-delivery".to_string()),
        "{}",
        stopped.body
    );
    assert!(stopped.body.contains(ONLINE_EXPLAINED), "{}", stopped.body);
    let confirm = send(
        &router,
        post(&action, Some(&cookie), &[("csrf", csrf.as_str())]),
    )
    .await;
    assert_eq!(confirm.status.as_u16(), 200, "{}", confirm.body);
    assert!(confirm.body.contains(ONLINE_EXPLAINED), "{}", confirm.body);

    let_the_window_pass(pool).await;
    let done = send(
        &router,
        post(
            &action,
            Some(&cookie),
            &[("csrf", csrf.as_str()), ("confirm", "1")],
        ),
    )
    .await;
    assert_eq!(done.status.as_u16(), 200, "{}", done.body);
    assert!(
        done.body.contains("Податкова прийняла документ № "),
        "{}",
        done.body
    );
    the_register_sells_again(&g, shift, "DPS-SFN-2").await;
}

/// Case 10h. The link drops right after the acceptance of an online sale: it stands (`SENT`), and the
/// operator is told, by the command line and by the page alike, that the document is not confirmed
/// yet and who will do it. The service's convergence does; the register sells again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_accepted_online_sale_not_confirmed_at_once_is_said_so() {
    use admin_ui_common::{post, send};
    for by_the_page in [false, true] {
        let g = gateway(Seam::Closed).await;
        let pool = g.app.db();
        let shift = held_online_sale(&g, true).await;
        // The question before the acceptance is answered, the confirmation after it is not.
        g.tax.last_chk_down_after(Some(1));
        if by_the_page {
            let router = admin_router(&g, runner(&g));
            let (cookie, csrf) = operator_actions_common::sign_in(&router).await;
            let done = send(
                &router,
                post(
                    &format!("/kasa/{FN}/obsluhovuvannia/retry-delivery"),
                    Some(&cookie),
                    &[("csrf", csrf.as_str()), ("confirm", "1")],
                ),
            )
            .await;
            assert_eq!(done.status.as_u16(), 200, "{}", done.body);
            assert!(
                done.body.contains(
                    "Підтвердити документ у ДПС зараз не вдалося — служба зробить це сама."
                ),
                "the page says it is not confirmed yet: {}",
                done.body
            );
        } else {
            let report = press(&g).await;
            assert_accepted(&report, None);
            assert!(
                report.stdout[0].contains(" document_state=SENT"),
                "{report:?}"
            );
            assert_eq!(
                report.stderr,
                vec![
                    "prro admin retry-delivery: the accepted document could not be confirmed with \
                     the tax service now; the service confirms it once it runs"
                        .to_string()
                ],
                "the command line says it is not confirmed yet"
            );
        }
        assert_eq!(doc_state(pool, "online-sell").await, "SENT", "accepted");

        g.tax.last_chk_down_after(None);
        let ctx = signing_ctx_for(CASHIER_A);
        let sign = fn_sign();
        let view = prro::services::reconciliation::RuntimeView {
            dps: &*g.tax,
            signing_ctx: &ctx,
            fn_sign: &sign,
        };
        for _ in 0..7 {
            g.app
                .converge_online_for_fn(FN, &view)
                .await
                .expect("a convergence tick");
        }
        the_register_sells_again(&g, shift, "DPS-SFN-1").await;
    }
}

/// The page says a refusal again in plain words, with the tax service's text (409).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_page_says_refused_again_in_plain_words() {
    use admin_ui_common::{post, send};
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    stopped_online_shift(&g, -5).await;
    let router = admin_router(&g, runner(&g));
    let (cookie, csrf) = operator_actions_common::sign_in(&router).await;
    let_the_window_pass(pool).await;
    g.tax.reject_send_with(0, -9);
    let r = send(
        &router,
        post(
            &format!("/kasa/{FN}/obsluhovuvannia/retry-delivery"),
            Some(&cookie),
            &[("csrf", csrf.as_str()), ("confirm", "1")],
        ),
    )
    .await;
    assert_eq!(r.status.as_u16(), 409, "{}", r.body);
    assert!(
        r.body
            .contains("Податкова знову відмовила: stub: refused (код -9). Нічого не змінено."),
        "{}",
        r.body
    );
}
