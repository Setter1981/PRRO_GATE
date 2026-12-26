//! The offline drain told an answer that is BEHIND (bd `PRRO_GATE-acif`).
//!
//! The drain asks `lastChk` about a document the tax service took, and is told one of this
//! register's own OLDER taken documents. That is time missing, not a defect: the document waits
//! where it is, recorded by the SENT probe's own rows (`tests/sent_probe_answer_behind.rs`), no hold
//! is counted, the supervisor sends the register back to selling offline in the same session, and
//! the next due drain asks again. So does "no document of this register", in both its shapes, and a
//! code request of ours that stood before the document; one made after the document confirms it by
//! the chain. A document of ours a person ruled out, or has yet to rule on, is named in a row of its
//! own. A check that is not ours, another register's, or of a document of ours never owed to the tax
//! service, is the drift it always was.
//!
//! The same answer to the question right after an online send (bd `PRRO_GATE-dhll`), where no answer
//! refuses the document, issued already — neither one that is behind, nor an empty one, nor a
//! foreign number: the program is told "in progress", and the online convergence settles it.
//!
//! The real ingress, write path, drain, supervisor ticks and rulings over a stub tax service;
//! made-up names. Beside `tests/backlog_drain_per_doc_loop.rs` and
//! `tests/backlog_drain_state_dispatch.rs`, whose files are frozen (`tests/cs1_test_provenance.rs`)
//! and keep the drift tests with foreign numbers.

mod admin_ui_common;
mod common;
mod drain_stop_common;
mod operator_actions_common;

use std::io;
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Utc};
use drain_stop_common::*;
use prro::operator_actions::{run_command, ActionRequest};
use prro::problems::journal::{Journal, Thresholds};
use prro::problems::store::{self, ProblemRow};
use prro::problems::{ProblemClass, KIND_DOC_STUCK};
use prro::runtime::supervisor::{drain_tick_for_testing, probe_tick_for_testing};
use prro::services::offline_sync::offline_code_replenish::{
    outstanding_ambiguity, OfflineCodeReplenishService, RequestedBy,
};
use prro::services::reconciliation::online_convergence::TickSummary;
use prro::services::reconciliation::RuntimeView;
use prro::services::time_budget::Clock;
use sqlx::SqlitePool;

const BEHIND: &str = "SENT_PROBE_LAST_CHK_BEHIND";
const WAITS: &str = "SENT_DOCUMENT_WAITS_ANSWER_BEHIND";
const CODE: &str = "TAX_ANSWER_BEHIND";
const DRIFT: &str = "KVT2_CONFIRM_STRUCTURAL_DRIFT";
const HOLD: &str = "KVT2_CONFIRM_HOLD";
const INTERRUPTED: &str = "OFFLINE_DRAIN_INTERRUPTED";
const NOT_CONFIRMED: &str = "ACCEPTED_RULING_NOT_CONFIRMED";
const MINUTE: std::time::Duration = std::time::Duration::from_secs(60);

async fn clean(pool: &SqlitePool) {
    prro::db::invariant_scan::assert_clean(pool).await;
}

/// A shift opened online with a confirmed sale `older`, the link lost, three offline sales
/// `offline-sell-1…3`, the link back (`GOING_ONLINE`): the BEGIN and the sales wait for the drain.
async fn backlog_of_three() -> Gateway {
    let g = gateway(Seam::Closed).await;
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "open", NO_GOODS).await;
    issue_online(&g, CASHIER_A, "SELL", "older", CASH_SALE).await;
    go_offline(&g, 16).await;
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
    clean(g.app.db()).await;
    g
}

/// The same, the drain's first run stopped at the BEGIN: taken, its receipt not shown yet — an
/// ordinary hold of a `SENT` head, counted once.
async fn begin_rests_sent() -> Gateway {
    let g = backlog_of_three().await;
    g.tax.last_chk_without_receipt(true);
    let summary = drain_tick(&g).await.expect("the first run");
    g.tax.last_chk_without_receipt(false);
    assert_eq!(summary.held_at_sent(), 1, "fixture");
    assert!(!summary.held_because_answer_behind(), "an ordinary hold");
    let begin = begin(g.app.db()).await;
    assert_eq!((begin.state.as_str(), begin.holds), ("SENT", 1), "fixture");
    g
}

struct Doc {
    id: String,
    state: String,
    lnd: i64,
    number: String,
    holds: i64,
}

async fn doc_where(pool: &SqlitePool, which: &str, value: &str) -> Doc {
    let (id, state, lnd, number, holds) = sqlx::query_as(&format!(
        "SELECT lower(hex(document_id)), state, lnd, COALESCE(server_fiscal_no, ''), \
                consecutive_holds \
         FROM fiscal_documents WHERE fiscal_number = ? AND {which}"
    ))
    .bind(FN)
    .bind(value)
    .fetch_one(pool)
    .await
    .unwrap();
    Doc {
        id,
        state,
        lnd,
        number,
        holds,
    }
}

async fn begin(pool: &SqlitePool) -> Doc {
    doc_where(pool, "doc_type = ?", "OFFLINE_SESSION_BEGIN").await
}

async fn end(pool: &SqlitePool) -> Doc {
    doc_where(pool, "doc_type = ?", "OFFLINE_SESSION_END").await
}

async fn doc(pool: &SqlitePool, idem: &str) -> Doc {
    doc_where(
        pool,
        "request_id = (SELECT request_id FROM ingress_inbox WHERE idempotency_key = ?)",
        idem,
    )
    .await
}

/// `(outcome, error kind, number)` of every completed question kept in `transport_trace` about the
/// document `id`, oldest first; an unfinished one is named.
async fn questions(pool: &SqlitePool, id: &str) -> Vec<(String, String, String)> {
    sqlx::query_as(
        "SELECT COALESCE(outcome_kind, 'UNFINISHED'), COALESCE(error_kind, ''), \
                COALESCE(server_fiscal_no, '') \
         FROM transport_trace WHERE lower(hex(document_id)) = ? AND is_probe = 1 \
         ORDER BY attempt_no",
    )
    .bind(id)
    .fetch_all(pool)
    .await
    .unwrap()
}

/// The one Info row of an answer behind: the drain asked about `asked`, was told `named`.
async fn said_behind_once(pool: &SqlitePool, asked: &Doc, named: &Doc) -> serde_json::Value {
    let rows = audit_rows(pool, BEHIND).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    let (entity, row) = rows.into_iter().next().unwrap();
    assert_eq!(entity, asked.id);
    assert_eq!(row["document_id"], asked.id.as_str());
    assert_eq!(row["asked_by"], "drain", "{row}");
    assert_eq!(row["doc_lnd"], asked.lnd);
    assert_eq!(row["actual_id_from_dps"], named.number.as_str());
    assert_eq!(row["returned_lnd"], named.lnd);
    assert!(named.lnd < asked.lnd, "fixture: an older document");
    row
}

/// Every row written since `mark` about the documents: neither drift, nor a counted hold, nor
/// anything above a Warning.
async fn nothing_wrong_was_said(pool: &SqlitePool, mark: i64) {
    let written = audit_since(pool, mark).await;
    assert!(
        !written.iter().any(|(event, severity)| event == DRIFT
            || event == HOLD
            || severity == "ERROR"
            || severity == "CRITICAL"),
        "{written:?}"
    );
}

/// Every document of the delivery is `ACK`, the session closed, the register `ONLINE`, nothing
/// registered twice.
async fn delivered(g: &Gateway, sales: usize) {
    let pool = g.app.db();
    assert_eq!(node_mode(pool).await, "ONLINE");
    assert_eq!(session_states(pool).await, vec!["CLOSED".to_string()]);
    let other: Vec<(i64, String)> = sqlx::query_as(
        "SELECT lnd, state FROM fiscal_documents WHERE fiscal_number = ? AND state <> 'ACK'",
    )
    .bind(FN)
    .fetch_all(pool)
    .await
    .unwrap();
    assert!(other.is_empty(), "not confirmed: {other:?}");
    let accepted = g.tax.accepted();
    // The opening, `older`, the BEGIN, the offline sales, the END.
    assert_eq!(accepted.len(), 4 + sales, "{accepted:?}");
    g.tax.assert_nothing_registered_twice();
    clean(pool).await;
}

// ─── the drain itself ────────────────────────────────────────────────────────────────────────

/// Just sent (`SentFresh`): the third document of the run is taken, and `lastChk` still shows the
/// one before it. The run ends well: the document `SENT`, no hold counted, nothing after it sent;
/// the summary says why. The next run, told the truth, delivers the rest.
#[tokio::test]
async fn just_sent_and_the_answer_behind_the_document_waits_and_the_next_run_delivers() {
    let g = backlog_of_three().await;
    let pool = g.app.db();
    let (mark, sends) = (audit_mark(pool).await, g.tax.sends());
    g.tax.lag_in(2);

    let summary = drain_tick(&g).await.expect("the run is no error");
    assert!(summary.held_because_answer_behind(), "{summary:?}");
    assert!(!summary.held_because_lastchk_not_asked(), "{summary:?}");
    assert_eq!((summary.advanced_to_ack(), summary.held_at_sent()), (2, 1));
    assert!(!summary.finalized());
    assert_eq!(
        g.tax.sends(),
        sends + 3,
        "the BEGIN and two sales, no further"
    );
    let waiting = doc(pool, "offline-sell-2").await;
    assert_eq!((waiting.state.as_str(), waiting.holds), ("SENT", 0));
    assert_eq!(
        doc_state(pool, "offline-sell-3").await,
        "OFFLINE_LOCAL_ACK",
        "not sent past a waiting one"
    );
    let row = said_behind_once(pool, &waiting, &doc(pool, "offline-sell-1").await).await;
    assert!(row["attempt_no"].is_null(), "no row of its own: {row}");
    assert!(questions(pool, &waiting.id).await.is_empty());
    let written = audit_since(pool, mark).await;
    assert!(
        written.contains(&(BEHIND.to_string(), "INFO".to_string())),
        "{written:?}"
    );
    nothing_wrong_was_said(pool, mark).await;
    // The drain reports; it does not decide about the mode (an operator's own drain).
    assert_eq!(node_mode(pool).await, "GOING_ONLINE");
    assert_eq!(session_states(pool).await, vec!["DRAINING".to_string()]);
    clean(pool).await;

    let summary = drain_tick(&g).await.expect("the next run");
    assert!(summary.finalized(), "{summary:?}");
    assert!(!summary.held_because_answer_behind());
    assert_eq!(doc(pool, "offline-sell-2").await.holds, 0);
    nothing_wrong_was_said(pool, mark).await;
    delivered(&g, 3).await;
}

/// The replay of a document that rests `SENT` (`SentReplay`): the same, and the question's own trace
/// row is completed as the SENT probe completes its own. The holds counted before stay as they are.
#[tokio::test]
async fn a_sent_head_and_the_answer_behind_the_question_is_completed_and_no_hold_counted() {
    let g = begin_rests_sent().await;
    let pool = g.app.db();
    let older = doc(pool, "older").await;
    g.tax.show_as_latest(&older.number);
    let (mark, sends) = (audit_mark(pool).await, g.tax.sends());

    let summary = drain_tick(&g).await.expect("the run is no error");
    assert!(summary.held_because_answer_behind(), "{summary:?}");
    assert_eq!((summary.held_at_sent(), summary.held_at_kvt1()), (1, 0));
    assert_eq!(g.tax.sends(), sends, "nothing sent");
    let head = begin(pool).await;
    assert_eq!((head.state.as_str(), head.holds), ("SENT", 1));
    assert_eq!(
        questions(pool, &head.id).await,
        vec![(
            "RETRYABLE_SERVER".to_string(),
            "LAST_CHK_BEHIND".to_string(),
            older.number.clone()
        )]
    );
    let row = said_behind_once(pool, &head, &older).await;
    assert!(row["attempt_no"].is_i64(), "the question's row: {row}");
    nothing_wrong_was_said(pool, mark).await;
    clean(pool).await;

    g.tax.show_as_latest(&head.number);
    let summary = drain_tick(&g).await.expect("the next run");
    assert!(summary.finalized(), "{summary:?}");
    nothing_wrong_was_said(pool, mark).await;
    delivered(&g, 3).await;
}

/// A head that rests `KVT1` (`Kvt1Reentry`; the state set by hand): the same, held at `KVT1`. The
/// fifteen-minute sign reads `SENT` documents only, so such a document is not shown however long it
/// waits.
#[tokio::test]
async fn a_kvt1_head_and_the_answer_behind_waits_at_kvt1() {
    let g = begin_rests_sent().await;
    let pool = g.app.db();
    set_state(pool, begin(pool).await.lnd, "KVT1").await;
    let older = doc(pool, "older").await;
    g.tax.show_as_latest(&older.number);
    let (mark, sends) = (audit_mark(pool).await, g.tax.sends());

    let summary = drain_tick(&g).await.expect("the run is no error");
    assert!(summary.held_because_answer_behind(), "{summary:?}");
    assert_eq!((summary.held_at_sent(), summary.held_at_kvt1()), (0, 1));
    assert_eq!(g.tax.sends(), sends, "nothing sent");
    let head = begin(pool).await;
    assert_eq!((head.state.as_str(), head.holds), ("KVT1", 1));
    let row = said_behind_once(pool, &head, &older).await;
    assert!(row["attempt_no"].is_null(), "no row of its own: {row}");
    first_seen_behind_long_ago(pool).await;
    let summary = drain_tick(&g).await.expect("asked again");
    assert!(summary.held_because_answer_behind(), "{summary:?}");
    assert!(audit_rows(pool, WAITS).await.is_empty());
    assert!(!attention(pool).await.contains(&CODE.to_string()));
    nothing_wrong_was_said(pool, mark).await;

    g.tax.show_as_latest(&head.number);
    let summary = drain_tick(&g).await.expect("the next run");
    assert!(summary.finalized(), "{summary:?}");
    nothing_wrong_was_said(pool, mark).await;
    delivered(&g, 3).await;
}

/// Constructed by hand: the state of the document `lnd`.
async fn set_state(pool: &SqlitePool, lnd: i64, state: &str) {
    let done =
        sqlx::query("UPDATE fiscal_documents SET state = ? WHERE fiscal_number = ? AND lnd = ?")
            .bind(state)
            .bind(FN)
            .bind(lnd)
            .execute(pool)
            .await
            .unwrap();
    assert_eq!(done.rows_affected(), 1, "fixture");
}

// ─── still drift ─────────────────────────────────────────────────────────────────────────────

/// The run about the `SENT` head, told `shown`, ends as it always did: an error, one drift row
/// naming that number, the document where it was — and nothing said of an answer behind.
async fn is_still_drift(g: &Gateway, shown: &str, case: &str) {
    let pool = g.app.db();
    let ran = drain_tick(g).await;
    assert!(ran.is_err(), "{case}: {ran:?}");
    let rows = audit_rows(pool, DRIFT).await;
    assert_eq!(rows.len(), 1, "{case}: {rows:?}");
    assert_eq!(rows[0].1["drift_reason"], "LASTCHK_ID_MISMATCH", "{case}");
    assert!(rows[0].1.to_string().contains(shown), "{case}: {rows:?}");
    assert!(audit_rows(pool, BEHIND).await.is_empty(), "{case}");
    assert_eq!(begin(pool).await.state, "SENT", "{case}");
}

#[tokio::test]
async fn a_number_that_is_not_ours_is_still_drift() {
    let g = begin_rests_sent().await;
    g.tax
        .show_content_as_latest("DPS-SOMEBODY-ELSE", &attached_cms(FOREIGN));
    is_still_drift(&g, "DPS-SOMEBODY-ELSE", "a foreign number").await;
}

/// The content of a check no ledger of ours knows.
const FOREIGN: &[u8] = b"<CHECK>of another program</CHECK>";

/// Just sent (`SentFresh`), and the latest check is a LATER document of ours, one that waits for its
/// own send: there can be none after the one just taken, so it is drift, not the hold of a document
/// that stands behind a later one. CRAFTED: the service shows what it was given before the send.
#[tokio::test]
async fn a_later_document_of_ours_right_after_the_send_is_drift() {
    let g = backlog_of_three().await;
    let pool = g.app.db();
    let later = doc(pool, "offline-sell-2").await;
    assert_eq!(later.state, "OFFLINE_LOCAL_ACK", "fixture: not sent");
    assert!(later.lnd > begin(pool).await.lnd, "fixture: a later one");
    let sends = g.tax.sends();
    g.tax
        .show_content_as_latest("DPS-LATER", &stored_signed(pool, "offline-sell-2").await);
    g.tax.lag_in(0);
    is_still_drift(&g, "DPS-LATER", "a later document of ours").await;
    assert_eq!(g.tax.sends(), sends + 1, "the BEGIN, nothing past it");
    assert!(audit_rows(pool, "TIP_SUPERSEDED").await.is_empty());
}

/// The other register's document is taken, older by its `lnd`, and in the same database.
#[tokio::test]
async fn the_number_of_another_registers_document_is_still_drift() {
    let g = begin_rests_sent().await;
    another_registers_document(g.app.db(), "DPS-OTHER-REGISTER").await;
    g.tax
        .show_content_as_latest("DPS-OTHER-REGISTER", &attached_cms(FOREIGN));
    is_still_drift(&g, "DPS-OTHER-REGISTER", "another register's").await;
}

/// Constructed by hand: another register of the same database holds a taken document numbered
/// `number`, a copy of `older` with its `lnd`.
async fn another_registers_document(pool: &SqlitePool, number: &str) {
    let other = "4000005552";
    sqlx::query(
        "INSERT INTO fiscal_number_config (fiscal_number, tax_number, fiscal_mode) \
         VALUES (?, '12345678', 'test')",
    )
    .bind(other)
    .execute(pool)
    .await
    .unwrap();
    let copied = sqlx::query(
        "INSERT INTO fiscal_documents (document_id, request_id, fiscal_number, lnd, doc_type, \
            state, backend_profile_id, transport_profile_id, fs_mode, business_ts, payload_json, \
            payload_sha256_canonical, signed_by_cashier_id, server_fiscal_no) \
         SELECT randomblob(16), randomblob(16), ?, lnd, doc_type, state, backend_profile_id, \
            transport_profile_id, fs_mode, business_ts, payload_json, payload_sha256_canonical, \
            signed_by_cashier_id, ? \
         FROM fiscal_documents WHERE fiscal_number = ? AND server_fiscal_no = ? AND state = 'ACK'",
    )
    .bind(other)
    .bind(number)
    .bind(FN)
    .bind(doc(pool, "older").await.number)
    .execute(pool)
    .await
    .unwrap();
    assert_eq!(copied.rows_affected(), 1, "fixture");
}

/// Constructed by hand: the state the ledger keeps the older document in. It is what the document
/// asked about chains from, so the tax service took it whatever the ledger says, and the answer is
/// behind (rule G6 of the one reading). The name is of the time when only an older document the
/// ledger calls taken was read so.
#[tokio::test]
async fn our_older_document_that_is_not_a_taken_one_is_still_drift() {
    for state in ["REJECTED", RMR] {
        let g = begin_rests_sent().await;
        let pool = g.app.db();
        let older = doc(pool, "older").await;
        set_state(pool, older.lnd, state).await;
        g.tax.show_as_latest(&older.number);
        let row = waits_as_behind(&g, How::Sent, state).await;
        assert_eq!(row["answer"], "predecessor", "{state}: {row}");
        assert_eq!(row["actual_id_from_dps"], older.number.as_str(), "{state}");
    }
}

// ─── every other answer, read by the one rule ────────────────────────────────────────────────

/// How the drain asks about its first document, the session's BEGIN.
#[derive(Clone, Copy, Debug, PartialEq)]
enum How {
    /// Right after its send (`SentFresh`).
    JustSent,
    /// It rests `SENT` (`SentReplay`).
    Sent,
    /// It rests `KVT1` (`Kvt1Reentry`; the state set by hand).
    Kvt1,
}

const EVERY_HOW: [How; 3] = [How::JustSent, How::Sent, How::Kvt1];

/// The next `lastChk` of the next run is the question `how` about the BEGIN.
async fn asks_about_the_begin(how: How) -> Gateway {
    let g = match how {
        How::JustSent => backlog_of_three().await,
        How::Sent | How::Kvt1 => begin_rests_sent().await,
    };
    if how == How::Kvt1 {
        let pool = g.app.db();
        set_state(pool, begin(pool).await.lnd, "KVT1").await;
    }
    g
}

/// One run whose question `how` about the BEGIN stops it: the summary, the documents sent in it
/// (the BEGIN when it was not yet), the BEGIN where it was, the register as the drain leaves it.
async fn the_run_stops_at_the_begin(
    g: &Gateway,
    how: How,
    case: &str,
) -> prro::services::offline_sync::backlog_drain::DrainSummary {
    let pool = g.app.db();
    let sends = g.tax.sends();
    let summary = drain_tick(g)
        .await
        .unwrap_or_else(|e| panic!("{case}: {e}"));
    assert!(!summary.finalized(), "{case}");
    assert_eq!(
        (summary.held_at_sent(), summary.held_at_kvt1()),
        match how {
            How::Kvt1 => (0, 1),
            _ => (1, 0),
        },
        "{case}: {summary:?}"
    );
    assert_eq!(
        g.tax.sends(),
        sends + usize::from(how == How::JustSent),
        "{case}: nothing sent past the BEGIN"
    );
    let state = begin(pool).await.state;
    assert_eq!(
        state,
        if how == How::Kvt1 { "KVT1" } else { "SENT" },
        "{case}"
    );
    assert_eq!(node_mode(pool).await, "GOING_ONLINE", "{case}: not stopped");
    assert_eq!(session_states(pool).await, ["DRAINING"], "{case}");
    assert_eq!(projection(pool).await.0, "OPENED", "{case}: the shift");
    assert!(audit_rows(pool, HALTED).await.is_empty(), "{case}");
    summary
}

/// The holds the BEGIN has before the run `how`.
fn holds_before(how: How) -> i64 {
    i64::from(how != How::JustSent)
}

/// The run `how` reads the answer as one that is behind: the BEGIN waits, no hold counted, and the
/// one row of it, returned, names no `returned_lnd` unless a document of ours was shown.
async fn waits_as_behind(g: &Gateway, how: How, case: &str) -> serde_json::Value {
    let pool = g.app.db();
    let mark = audit_mark(pool).await;
    let summary = the_run_stops_at_the_begin(g, how, case).await;
    assert!(summary.held_because_answer_behind(), "{case}: {summary:?}");
    assert!(!summary.held_because_lastchk_not_asked(), "{case}");
    let head = begin(pool).await;
    assert_eq!(head.holds, holds_before(how), "{case}: no hold counted");
    let mut rows = audit_rows(pool, BEHIND).await;
    assert_eq!(rows.len(), 1, "{case}: {rows:?}");
    let (entity, row) = rows.remove(0);
    assert_eq!(entity, head.id, "{case}");
    assert_eq!(row["asked_by"], "drain", "{case}: {row}");
    let written = audit_since(pool, mark).await;
    assert!(
        !written
            .iter()
            .any(|(event, severity)| event == DRIFT || event == HOLD || severity == "CRITICAL"),
        "{case}: {written:?}"
    );
    row
}

/// "No document of this register", in both its shapes, about a document the tax service answered
/// with its number (rule G4): however the drain asks, the document waits as for any answer that is
/// behind — the run does not fail, nothing is stopped, no shift goes to manual reconciliation — and
/// the next run, told the truth, delivers everything.
#[tokio::test]
async fn an_empty_answer_leaves_the_document_waiting_however_the_drain_asks() {
    for how in EVERY_HOW {
        for empty in NO_DOCUMENT {
            let case = format!("{how:?}, {empty:?}");
            let g = asks_about_the_begin(how).await;
            let pool = g.app.db();
            let mark = audit_mark(pool).await;
            g.tax.answer_last_chk_in(0, empty);
            let row = waits_as_behind(&g, how, &case).await;
            assert_eq!(row["answer"], "empty", "{case}: {row}");
            assert!(row["actual_id_from_dps"].is_null(), "{case}: {row}");
            assert!(row["returned_lnd"].is_null(), "{case}: {row}");
            assert_eq!(
                row["attempt_no"].is_i64(),
                how == How::Sent,
                "{case}: {row}"
            );
            clean(pool).await;

            let summary = drain_tick(&g).await.expect("the next run");
            assert!(summary.finalized(), "{case}: {summary:?}");
            nothing_wrong_was_said(pool, mark).await;
            delivered(&g, 3).await;
        }
    }
}

/// The same under the supervisor: the register goes back to selling offline, and the sign of the
/// fifteen minutes is shown as for any answer that is behind.
#[tokio::test]
async fn an_empty_answer_sends_the_register_back_to_selling_offline_and_is_shown() {
    for empty in NO_DOCUMENT {
        let g = begin_rests_sent().await;
        let pool = g.app.db();
        g.tax.answer_last_chk_in(0, empty);
        supervisor_drain(&g).await;
        interrupted(&g, 1).await;
        issue(&g, CASHIER_A, "SELL", "offline-sell-4", CASH_SALE).await;

        first_seen_behind_long_ago(pool).await;
        g.app
            .advance_drain_backoff_for_testing(FN, 2 * MINUTE)
            .await;
        g.tax.answer_last_chk_in(0, empty);
        supervisor_probe(&g).await;
        interrupted(&g, 2).await;
        let rows = audit_rows(pool, WAITS).await;
        assert_eq!(rows.len(), 1, "{empty:?}: {rows:?}");
        assert_eq!(rows[0].1["answer"], "empty");
        assert!(attention(pool).await.contains(&CODE.to_string()));

        g.app
            .advance_drain_backoff_for_testing(FN, 4 * MINUTE)
            .await;
        supervisor_probe(&g).await;
        delivered(&g, 4).await;
    }
}

/// An answer that says nothing about what the tax service holds is no answer (rule G2): a counted
/// hold, and the drain interrupted as when it could not ask — the register sells offline.
#[tokio::test]
async fn an_answer_that_says_nothing_interrupts_the_drain_however_it_asks() {
    for how in EVERY_HOW {
        for nothing in [
            LastChkReply::CarrierStatus,
            LastChkReply::Coded(-3),
            LastChkReply::Coded(-4),
            LastChkReply::Undecodable,
            LastChkReply::Named("DPS-SOMEBODY-ELSE"),
        ] {
            let case = format!("{how:?}, {nothing:?}");
            let g = asks_about_the_begin(how).await;
            let pool = g.app.db();
            g.tax.answer_last_chk_in(0, nothing);
            supervisor_drain(&g).await;
            assert_eq!(node_mode(pool).await, "OFFLINE", "{case}");
            assert_eq!(session_states(pool).await, ["OPEN"], "{case}");
            let rows = audit_rows(pool, INTERRUPTED).await;
            assert_eq!(rows.len(), 1, "{case}: {rows:?}");
            assert_eq!(rows[0].1["cause"], "lastchk_unreachable", "{case}");
            assert_eq!(begin(pool).await.holds, holds_before(how) + 1, "{case}");
            assert!(audit_rows(pool, DRIFT).await.is_empty(), "{case}");
            assert!(audit_rows(pool, BEHIND).await.is_empty(), "{case}");
            issue(&g, CASHIER_A, "SELL", "offline-sell-4", CASH_SALE).await;
            clean(pool).await;
        }
    }
}

/// The question refused with a definite code is an answer (rule G3): a counted hold, one Error row
/// naming the code, the drain not interrupted. (One test per question: the row is written once per
/// document per run of the gateway, which here is the test's process.)
async fn the_question_is_refused(how: How) {
    let g = asks_about_the_begin(how).await;
    let pool = g.app.db();
    g.tax.answer_last_chk_in(0, LastChkReply::Coded(-5));
    supervisor_drain(&g).await;
    assert_eq!(node_mode(pool).await, "GOING_ONLINE");
    assert!(audit_rows(pool, INTERRUPTED).await.is_empty());
    assert_eq!(begin(pool).await.holds, holds_before(how) + 1);
    let rows = audit_rows(pool, REFUSED).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].1["code"], -5);
    assert_eq!(severity_of(pool, REFUSED).await, "ERROR");
    clean(pool).await;
}

#[tokio::test]
async fn a_question_refused_right_after_the_send_is_a_counted_hold() {
    the_question_is_refused(How::JustSent).await;
}

#[tokio::test]
async fn a_question_refused_about_a_sent_document_is_a_counted_hold() {
    the_question_is_refused(How::Sent).await;
}

#[tokio::test]
async fn a_question_refused_about_a_kvt1_document_is_a_counted_hold() {
    the_question_is_refused(How::Kvt1).await;
}

const REFUSED: &str = "TAX_SERVICE_REFUSED_QUESTION";
const RULED_OUT: &str = "TAX_SERVICE_NAMES_RULED_OUT_DOCUMENT";
const UNDECIDED: &str = "TAX_SERVICE_NAMES_UNDECIDED_DOCUMENT";
const NEVER_OWED: &str = "TAX_SERVICE_NAMES_NEVER_OWED_DOCUMENT";
const DISAGREE: &str = "TAX_ANSWER_ID_CONTENT_DISAGREE";
/// The number of the shift's opening, the register's first document: older than what stands before
/// the document asked about.
const OPENING: &str = "DPS-SFN-0";

async fn severity_of(pool: &SqlitePool, event: &str) -> String {
    sqlx::query_scalar("SELECT severity FROM audit_log WHERE event_type = ?")
        .bind(event)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Constructed by hand: a person ruled the shift's opening "not accepted".
async fn rule_the_opening_out(pool: &SqlitePool) {
    set_state(pool, 1, RMR).await;
    sqlx::query("UPDATE fiscal_documents SET chain_superseded_at = datetime('now') WHERE lnd = 1")
        .execute(pool)
        .await
        .unwrap();
}

/// A document of ours a person ruled out is the tax service's latest check (rule G10): the document
/// asked about waits with the sign of an answer behind, and one Error row, however many times it is
/// asked, names the ruled-out one.
#[tokio::test]
async fn a_ruled_out_document_is_named_and_the_document_waits() {
    let g = begin_rests_sent().await;
    let pool = g.app.db();
    rule_the_opening_out(pool).await;
    g.tax.answer_last_chk_in(0, LastChkReply::Held(OPENING));
    let row = waits_as_behind(&g, How::Sent, "ruled out").await;
    assert_eq!(row["answer"], "own_ruled_out", "{row}");
    assert_eq!(row["returned_lnd"], 1, "{row}");
    g.tax.answer_last_chk_in(0, LastChkReply::Held(OPENING));
    drain_tick(&g).await.expect("asked again");
    let rows = audit_rows(pool, RULED_OUT).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].0, begin(pool).await.id);
    assert_eq!(rows[0].1["named_document_lnd"], 1);
    assert_eq!(severity_of(pool, RULED_OUT).await, "ERROR");
}

/// One a person has yet to rule on (rule G11): the document waits; one Info row, and no sign of an
/// answer behind.
#[tokio::test]
async fn an_undecided_document_is_named_and_the_document_waits() {
    let g = begin_rests_sent().await;
    let pool = g.app.db();
    set_state(pool, 1, RMR).await;
    for _ in 0..2 {
        g.tax.answer_last_chk_in(0, LastChkReply::Held(OPENING));
        let summary = the_run_stops_at_the_begin(&g, How::Sent, "undecided").await;
        assert!(summary.held_because_answer_behind(), "{summary:?}");
    }
    assert_eq!(begin(pool).await.holds, 1, "no hold counted");
    let rows = audit_rows(pool, UNDECIDED).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].1["named_document_lnd"], 1);
    assert_eq!(severity_of(pool, UNDECIDED).await, "INFO");
    assert!(audit_rows(pool, BEHIND).await.is_empty());
    let asked = questions(pool, &begin(pool).await.id).await;
    assert!(
        asked.iter().all(|(outcome, ..)| outcome != "UNFINISHED"),
        "{asked:?}"
    );
}

/// One our ledger calls never owed (rule G12) is the drift a foreign check is, and one Critical row
/// says which. (The two states: the reading's own tests; the row is once per run of the gateway.)
#[tokio::test]
async fn a_never_owed_document_is_drift_and_named_critical() {
    let g = begin_rests_sent().await;
    let pool = g.app.db();
    set_state(pool, 1, "ABORTED").await;
    g.tax.answer_last_chk_in(0, LastChkReply::Held(OPENING));
    is_still_drift(&g, OPENING, "never owed").await;
    let rows = audit_rows(pool, NEVER_OWED).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(severity_of(pool, NEVER_OWED).await, "CRITICAL");
}

/// The document's own bytes under a number that is not ours: what a check IS is its content, so the
/// document is confirmed; the disagreement is one Warning row (rule G14).
#[tokio::test]
async fn the_documents_own_content_under_a_strange_number_confirms_it() {
    let g = begin_rests_sent().await;
    let pool = g.app.db();
    let own = g.tax.envelopes.lock().unwrap().last().unwrap().clone();
    g.tax
        .show_content_as_latest("DPS-SOMEBODY-ELSE", &own.check_sign);
    let summary = drain_tick(&g).await.expect("the run");
    assert!(summary.finalized(), "{summary:?}");
    assert_eq!(audit_rows(pool, DISAGREE).await.len(), 1);
    assert_eq!(severity_of(pool, DISAGREE).await, "WARNING");
    assert!(audit_rows(pool, DRIFT).await.is_empty());
    delivered(&g, 3).await;
}

// ─── a code request of ours in the answer ────────────────────────────────────────────────────

/// A code request whose answer is lost, built on the register's present chain seed. CRAFTED over an
/// offline session: the register is put `ONLINE` and its undelivered documents out of sight for it (a
/// request is made online only, with nothing left to deliver).
async fn lose_a_code_request(g: &Gateway) {
    let pool = g.app.db();
    let mode = node_mode(pool).await;
    set_mode(pool, "ONLINE").await;
    move_state(pool, "OFFLINE_LOCAL_ACK", "CANCELLED").await;
    g.tax.last_chk_down(true);
    let asked = OfflineCodeReplenishService::replenish_signed_by(
        &g.app,
        g.tax.as_ref(),
        &signing_ctx_for(CASHIER_A),
        FN,
        "12345678",
        1,
        10,
        RequestedBy::Operator,
    )
    .await;
    assert!(asked.is_err(), "fixture: the answer is lost: {asked:?}");
    g.tax.last_chk_down(false);
    move_state(pool, "CANCELLED", "OFFLINE_LOCAL_ACK").await;
    set_mode(pool, &mode).await;
    assert!(waits_for_its_check(pool).await, "fixture: {asked:?}");
}

async fn move_state(pool: &SqlitePool, from: &str, to: &str) {
    sqlx::query("UPDATE fiscal_documents SET state = ? WHERE state = ?")
        .bind(to)
        .bind(from)
        .execute(pool)
        .await
        .unwrap();
}

async fn set_mode(pool: &SqlitePool, mode: &str) {
    sqlx::query("UPDATE node_state SET mode = ? WHERE fiscal_number = ?")
        .bind(mode)
        .bind(FN)
        .execute(pool)
        .await
        .unwrap();
}

/// The lost code request is not settled yet.
async fn waits_for_its_check(pool: &SqlitePool) -> bool {
    let waits = outstanding_ambiguity(pool, FN).await.unwrap();
    waits.is_some()
}

async fn chain_seed(pool: &SqlitePool) -> Option<Vec<u8>> {
    sqlx::query_scalar(
        "SELECT last_known_unsigned_xml_sha256 FROM node_state WHERE fiscal_number = ?",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// A code request of ours made after the document is the tax service's latest check: it checks every
/// link, so it holds the document too — the same chain check the SENT probe makes acknowledges it
/// (rule G9). Nothing is left to deliver, so the same answer settles the request, and the session's
/// END, chained from it, is taken by a tax service that checks its chain. (A document just sent is
/// newer than any request on record: the next test.)
/// CRAFTED: a request over an undelivered session (see [`lose_a_code_request`]).
#[tokio::test]
async fn a_code_request_above_the_document_confirms_it_by_the_chain() {
    for how in [How::Sent, How::Kvt1] {
        let case = format!("{how:?}");
        let g = backlog_of_three().await;
        let pool = g.app.db();
        g.tax.check_the_chain();
        // The BEGIN and the first two sales confirmed; the question about the last one is the
        // fourth.
        g.tax.answer_last_chk_in(3, LastChkReply::Coded(-3));
        let summary = drain_tick(&g).await.expect("the first run");
        assert_eq!(summary.held_at_sent(), 1, "fixture: {summary:?}");
        lose_a_code_request(&g).await;
        if how == How::Kvt1 {
            rests_kvt1_with_its_receipt(pool, "offline-sell-3").await;
        }
        g.tax.process_code_request();
        let mark = audit_mark(pool).await;
        let summary = drain_tick(&g).await.expect("the run");
        assert!(summary.finalized(), "{case}: {summary:?}");
        let proven = match how {
            How::Kvt1 => "KVT1_HELD_BY_NEWER_CHAIN_CHECK",
            _ => "SENT_HELD_BY_NEWER_CHAIN_CHECK",
        };
        let rows = audit_rows(pool, proven).await;
        assert_eq!(rows.len(), 1, "{case}: {rows:?}");
        assert_eq!(rows[0].0, doc(pool, "offline-sell-3").await.id, "{case}");
        assert!(!waits_for_its_check(pool).await, "{case}: settled");
        assert!(audit_rows(pool, DRIFT).await.is_empty(), "{case}");
        assert!(audit_rows(pool, BEHIND).await.is_empty(), "{case}");
        let written = audit_since(pool, mark).await;
        assert!(
            !written.iter().any(|(_, severity)| severity == "CRITICAL"),
            "{case}: {written:?}"
        );
        delivered(&g, 3).await;
    }
}

/// The code request shown right after the send of a document taken later than it, another of ours
/// between them: an answer behind (rule G7), not a drift.
#[tokio::test]
async fn an_older_code_request_right_after_the_send_is_an_answer_behind() {
    let g = sells_online().await;
    let pool = g.app.db();
    g.tax.check_the_chain();
    lose_a_code_request(&g).await;
    go_offline(&g, 16).await;
    issue(&g, CASHIER_A, "SELL", "offline-sell-1", CASH_SALE).await;
    link_back(&g).await;
    let request = g.tax.process_code_request();
    // The look, the BEGIN's own question, the sale's.
    g.tax.answer_last_chk_in(2, LastChkReply::TheCodeRequest);
    supervisor_drain(&g).await;
    assert_eq!(doc(pool, "offline-sell-1").await.state, "SENT");
    interrupted(&g, 1).await;
    let rows = audit_rows(pool, BEHIND).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].1["answer"], "own_request");
    assert_eq!(rows[0].1["actual_id_from_dps"], request.as_str());
    assert!(rows[0].1["returned_lnd"].is_null());
    assert!(audit_rows(pool, DRIFT).await.is_empty());
}

/// CRAFTED: the document rests `KVT1` with a receipt of its own.
async fn rests_kvt1_with_its_receipt(pool: &SqlitePool, idem: &str) {
    let lnd = doc(pool, idem).await.lnd;
    set_state(pool, lnd, "KVT1").await;
    sqlx::query(
        "INSERT INTO document_files (document_id, kind, content) \
         SELECT document_id, 'KVT1_RAW', X'AABBCCDD' FROM fiscal_documents \
         WHERE fiscal_number = ? AND lnd = ?",
    )
    .bind(FN)
    .bind(lnd)
    .execute(pool)
    .await
    .unwrap();
}

/// The same with documents still to deliver behind the one confirmed: they chain from it, not from
/// the request, so none of them may go on the wire in that run (its bytes, once gone, could never be
/// re-chained). The next run looks first, re-chains them onto the request and delivers everything.
/// CRAFTED: a request built on the BEGIN while sales stand behind it.
#[tokio::test]
async fn a_code_request_above_the_document_sends_nothing_that_chains_past_it() {
    let g = begin_rests_sent().await;
    let pool = g.app.db();
    g.tax.check_the_chain();
    let tip = chain_seed(pool).await;
    let own: Option<Vec<u8>> = sqlx::query_scalar(
        "SELECT unsigned_xml_sha256 FROM fiscal_documents WHERE doc_type = 'OFFLINE_SESSION_BEGIN'",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    set_seed(pool, own).await;
    lose_a_code_request(&g).await;
    set_seed(pool, tip).await;
    g.tax.process_code_request();
    let sends = g.tax.sends();

    let summary = drain_tick(&g).await.expect("the run");
    assert_eq!(begin(pool).await.state, "ACK", "confirmed by the chain");
    assert_eq!(g.tax.sends(), sends, "nothing sent past it");
    assert!(!summary.finalized(), "{summary:?}");
    assert_eq!(node_mode(pool).await, "GOING_ONLINE");
    assert!(waits_for_its_check(pool).await, "the re-chain settles it");
    clean(pool).await;

    supervisor_drain(&g).await;
    assert_eq!(audit_rows(pool, "OFFLINE_TAIL_RECHAINED").await.len(), 1);
    assert!(!waits_for_its_check(pool).await);
    assert!(audit_rows(pool, DRIFT).await.is_empty());
    delivered(&g, 3).await;
}

async fn set_seed(pool: &SqlitePool, seed: Option<Vec<u8>>) {
    sqlx::query("UPDATE node_state SET last_known_unsigned_xml_sha256 = ? WHERE fiscal_number = ?")
        .bind(seed)
        .bind(FN)
        .execute(pool)
        .await
        .unwrap();
}

/// A code request of ours that stood right before the document (the offline tail was re-chained onto
/// it) is what the late answer shows: behind (rule G6), told so by the drain and by the sale's own
/// question alike.
#[tokio::test]
async fn the_code_request_before_the_document_is_an_answer_behind() {
    let g = sells_online().await;
    let pool = g.app.db();
    g.tax.check_the_chain();
    lose_a_code_request(&g).await;
    go_offline(&g, 16).await;
    issue(&g, CASHIER_A, "SELL", "offline-sell-1", CASH_SALE).await;
    link_back(&g).await;
    let request = g.tax.process_code_request();
    g.tax.lag_in(1); // the look, then the BEGIN's own question
    supervisor_drain(&g).await;
    interrupted(&g, 1).await;
    let rows = audit_rows(pool, BEHIND).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].1["answer"], "predecessor");
    assert_eq!(rows[0].1["actual_id_from_dps"], request.as_str());
    assert!(rows[0].1["returned_lnd"].is_null());
    assert!(audit_rows(pool, DRIFT).await.is_empty());
    g.app
        .advance_drain_backoff_for_testing(FN, 2 * MINUTE)
        .await;
    supervisor_probe(&g).await;
    delivered(&g, 1).await;

    let g = sells_online().await;
    let pool = g.app.db();
    g.tax.check_the_chain();
    lose_a_code_request(&g).await;
    let request = g.tax.process_code_request();
    g.tax.lag_in(1); // the request settled before the sale, then the sale's own question
    let asked = is_issued_and_in_progress(&g, "SELL", "asked", CASH_SALE).await;
    let rows = audit_rows(pool, BEHIND).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].0, asked.id);
    assert_eq!(rows[0].1["asked_by"], "sale");
    assert_eq!(rows[0].1["actual_id_from_dps"], request.as_str());
    assert!(audit_rows(pool, "INLINE_CONFIRM_DRIFT").await.is_empty());
    the_next_tick_confirms(&g, "SELL", "asked", CASH_SALE).await;
}

// ─── the whole gateway ───────────────────────────────────────────────────────────────────────

/// Everything the gateway logs as an error, in this thread, while the guard lives.
#[derive(Clone, Default)]
struct Errors(Arc<Mutex<Vec<u8>>>);

impl io::Write for Errors {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Errors {
    fn watch() -> (Self, tracing::subscriber::DefaultGuard) {
        let errors = Errors::default();
        let writer = errors.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_max_level(tracing::Level::ERROR)
            .with_ansi(false)
            .finish();
        (errors, tracing::subscriber::set_default(subscriber))
    }
    fn said(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

/// One pass of the supervisor's real drain loop.
async fn supervisor_drain(g: &Gateway) {
    drain_tick_for_testing(&g.app, &g.registry, &[FN.to_string()]).await;
}

/// One pass of the supervisor's real return-online loop.
async fn supervisor_probe(g: &Gateway) {
    probe_tick_for_testing(&g.app, &g.registry, &[FN.to_string()]).await;
}

/// The register sells offline in its one session, the drain interrupted `times` times, each time
/// because the answer was behind.
async fn interrupted(g: &Gateway, times: usize) {
    let pool = g.app.db();
    assert_eq!(node_mode(pool).await, "OFFLINE");
    assert_eq!(session_states(pool).await, vec!["OPEN".to_string()]);
    let rows = audit_rows(pool, INTERRUPTED).await;
    assert_eq!(rows.len(), times, "{rows:?}");
    for (entity, row) in &rows {
        assert_eq!(entity, FN);
        assert_eq!(row["cause"], "answer_behind", "{row}");
        assert_eq!(row["mode_from"], "GOING_ONLINE", "{row}");
        assert!(row["held_document_id"].is_null(), "{row}");
    }
}

/// An outage with offline sales, the link returns, and the tax service's answers lag behind three
/// questions of the drain: every one of them sends the register back to selling offline in the same
/// session, the sales in between are accepted, and the next question waits for the back-off. Told
/// the truth, the register delivers everything and is `ONLINE`. In the whole run no drift row, no
/// error in the log.
#[tokio::test]
async fn while_the_answer_lags_the_register_sells_offline_and_then_delivers_everything() {
    let g = backlog_of_three().await;
    let pool = g.app.db();
    let (errors, _watching) = Errors::watch();
    let mark = audit_mark(pool).await;

    g.tax.lag_once();
    supervisor_drain(&g).await;
    interrupted(&g, 1).await;
    let head = begin(pool).await;
    assert_eq!((head.state.as_str(), head.holds), ("SENT", 0));
    issue(&g, CASHIER_A, "SELL", "offline-sell-4", CASH_SALE).await;
    clean(pool).await;

    g.tax.show_as_latest(&doc(pool, "older").await.number);
    for (n, wait) in [(2usize, MINUTE), (3, 2 * MINUTE)] {
        // Not due yet: nobody asks, the register goes on selling.
        let asked = g.tax.last_chks();
        supervisor_drain(&g).await;
        supervisor_probe(&g).await;
        assert_eq!(g.tax.last_chks(), asked, "question {n} waits its turn");
        assert_eq!(node_mode(pool).await, "OFFLINE");
        // Due: asked once, still behind.
        g.app.advance_drain_backoff_for_testing(FN, wait).await;
        supervisor_probe(&g).await;
        assert_eq!(g.tax.last_chks(), asked + 1, "question {n}");
        interrupted(&g, n).await;
        issue(
            &g,
            CASHIER_A,
            "SELL",
            &format!("offline-sell-{}", n + 3),
            CASH_SALE,
        )
        .await;
        clean(pool).await;
    }
    assert_eq!(begin(pool).await.holds, 0, "no hold was ever counted");
    said_behind_once(pool, &head, &doc(pool, "older").await).await;

    g.tax.show_as_latest(&head.number);
    g.app
        .advance_drain_backoff_for_testing(FN, 4 * MINUTE)
        .await;
    supervisor_probe(&g).await;
    delivered(&g, 6).await;
    let session: i64 = sqlx::query_scalar(
        "SELECT COUNT(DISTINCT offline_session_id) FROM fiscal_documents \
         WHERE fiscal_number = ? AND offline_session_id IS NOT NULL",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(session, 1, "every offline document in the same session");
    assert_eq!(audit_rows(pool, INTERRUPTED).await.len(), 3);
    nothing_wrong_was_said(pool, mark).await;
    assert_eq!(errors.said(), "", "no error in the log");
    tracing::error!("the watcher hears an error");
    assert!(
        errors.said().contains("the watcher hears"),
        "a deaf watcher"
    );
}

/// The first BEHIND row moved back by years.
async fn first_seen_behind_long_ago(pool: &SqlitePool) {
    let moved = sqlx::query(
        "UPDATE audit_log SET created_at = '2020-01-15 10:00:00' \
         WHERE audit_id = (SELECT MIN(audit_id) FROM audit_log WHERE event_type = ?)",
    )
    .bind(BEHIND)
    .execute(pool)
    .await
    .unwrap();
    assert_eq!(moved.rows_affected(), 1, "fixture: the first row");
}

async fn attention(pool: &SqlitePool) -> Vec<String> {
    prro::runtime::ingress::server::build_status(pool, FN, None)
        .await
        .expect("the status")
        .attention
}

struct At(DateTime<Utc>);
impl Clock for At {
    fn now_utc(&self) -> DateTime<Utc> {
        self.0
    }
}

/// The register's problems after one tick of the journal a day later (every document then older
/// than the watchdog's limit).
async fn problems(pool: &SqlitePool) -> Vec<ProblemRow> {
    let thresholds = Thresholds::from_cfg(&prro::config::ProblemsCfg::default());
    let clock = Arc::new(At(Utc::now() + chrono::Duration::hours(24)));
    Journal::new(pool.clone(), thresholds, clock)
        .tick()
        .await
        .expect("a journal tick");
    store::list(pool, Some(FN)).await.unwrap()
}

/// The answer to the drain stays behind past the fifteen minutes: one Warning row for good, the
/// status carries the code while the register sells offline, and the journal counts it as the tax
/// service's — the waiting document is no defect of ours.
#[tokio::test]
async fn past_fifteen_minutes_the_waiting_document_is_shown_as_the_tax_services() {
    let g = backlog_of_three().await;
    let pool = g.app.db();
    g.tax.lag_once();
    supervisor_drain(&g).await;
    interrupted(&g, 1).await;
    let older = doc(pool, "older").await;
    g.tax.show_as_latest(&older.number);
    assert!(audit_rows(pool, WAITS).await.is_empty());
    assert!(!attention(pool).await.contains(&CODE.to_string()));

    first_seen_behind_long_ago(pool).await;
    for n in 2..=3 {
        g.app
            .advance_drain_backoff_for_testing(FN, 2 * MINUTE)
            .await;
        supervisor_probe(&g).await;
        interrupted(&g, n).await;
    }
    let head = begin(pool).await;
    let rows = audit_rows(pool, WAITS).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    let (entity, row) = &rows[0];
    assert_eq!(entity, &head.id);
    assert_eq!(row["asked_by"], "drain", "{row}");
    assert_eq!(row["doc_lnd"], head.lnd);
    assert_eq!(row["server_fiscal_no"], head.number.as_str());
    assert_eq!(row["actual_id_from_dps"], older.number.as_str());
    assert_eq!(row["first_behind_at"], "2020-01-15 10:00:00");
    assert!(attention(pool).await.contains(&CODE.to_string()));

    let found = problems(pool).await;
    let of = |kind: &str| -> Vec<&ProblemRow> { found.iter().filter(|r| r.kind == kind).collect() };
    let waits = of(WAITS);
    assert_eq!(waits.len(), 1, "{found:#?}");
    assert_eq!(waits[0].class(), ProblemClass::TaxService);
    assert!(of(DRIFT).is_empty(), "{found:#?}");
    assert!(
        !of(KIND_DOC_STUCK).iter().any(|r| r.code == "SENT"),
        "{found:#?}"
    );

    g.tax.show_as_latest(&head.number);
    g.app
        .advance_drain_backoff_for_testing(FN, 4 * MINUTE)
        .await;
    supervisor_probe(&g).await;
    delivered(&g, 3).await;
    assert!(!attention(pool).await.contains(&CODE.to_string()));
}

// ─── the session's END ───────────────────────────────────────────────────────────────────────

async fn converge(g: &Gateway) -> TickSummary {
    let ctx = signing_ctx_for(CASHIER_A);
    let sign = fn_sign();
    let view = RuntimeView {
        dps: &*g.tax,
        signing_ctx: &ctx,
        fn_sign: &sign,
    };
    g.app
        .converge_online_for_fn(FN, &view)
        .await
        .expect("a convergence tick")
}

/// The END of the session taken, and the answer about it behind: any other hold of the END. The run
/// ends well with nothing escalated and the drain not interrupted (nothing may follow an END in its
/// session); the next tick, due at once, finalizes over the issued END without asking or sending
/// again, and the online convergence confirms the END.
#[tokio::test]
async fn the_sessions_end_and_the_answer_behind_the_next_tick_closes_the_session() {
    let g = backlog_of_three().await;
    let pool = g.app.db();
    let (errors, _watching) = Errors::watch();
    let (mark, sends) = (audit_mark(pool).await, g.tax.sends());
    g.tax.lag_in(4); // the BEGIN, three sales, the END

    supervisor_drain(&g).await;
    assert_eq!(g.tax.sends(), sends + 5, "the END sent");
    let last = end(pool).await;
    assert_eq!((last.state.as_str(), last.holds), ("SENT", 0));
    said_behind_once(pool, &last, &doc(pool, "offline-sell-3").await).await;
    assert_eq!(node_mode(pool).await, "GOING_ONLINE");
    assert_eq!(session_states(pool).await, vec!["DRAINING".to_string()]);
    assert!(audit_rows(pool, INTERRUPTED).await.is_empty());
    assert!(audit_rows(pool, HALTED).await.is_empty());
    clean(pool).await;

    let asked = g.tax.last_chks();
    supervisor_drain(&g).await;
    assert_eq!(node_mode(pool).await, "ONLINE");
    assert_eq!(session_states(pool).await, vec!["CLOSED".to_string()]);
    assert_eq!((g.tax.sends(), g.tax.last_chks()), (sends + 5, asked));
    assert_eq!(end(pool).await.state, "SENT", "issued, not confirmed yet");
    converge(&g).await;
    nothing_wrong_was_said(pool, mark).await;
    assert_eq!(errors.said(), "", "no error in the log");
    delivered(&g, 3).await;
}

// ─── the sale's own confirmation ─────────────────────────────────────────────────────────────

/// The state of the request `idem`.
async fn request_state(pool: &SqlitePool, idem: &str) -> String {
    sqlx::query_scalar(
        "SELECT status FROM ingress_inbox WHERE fiscal_number = ? AND idempotency_key = ?",
    )
    .bind(FN)
    .bind(idem)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// A register that trades online: its shift open, the sale `older` confirmed.
async fn sells_online() -> Gateway {
    let g = gateway(Seam::Closed).await;
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "open", NO_GOODS).await;
    issue_online(&g, CASHIER_A, "SELL", "older", CASH_SALE).await;
    g
}

/// The document `idem`, asked for with `command`, is taken and the question right after its send
/// answered without its number: "in progress" to the program, the document `SENT` with its number,
/// its request open, the register in no other mode.
async fn is_issued_and_in_progress(g: &Gateway, command: &str, idem: &str, payload: &str) -> Doc {
    let pool = g.app.db();
    let answer = drive(g, CASHIER_A, command, idem, payload).await;
    assert_eq!(
        (answer.status, answer.code.as_str()),
        (202, "IN_PROGRESS"),
        "{command} {idem}: {answer:?}"
    );
    let asked = doc(pool, idem).await;
    assert_eq!((asked.state.as_str(), asked.holds), ("SENT", 0), "{idem}");
    assert_eq!(g.tax.accepted().last(), Some(&asked.number), "it is taken");
    assert_eq!(request_state(pool, idem).await, "PROCESSING", "{idem}");
    assert_eq!(node_mode(pool).await, "ONLINE", "{idem}");
    asked
}

/// The one row of `event` about `asked`, with its severity; nothing said of an answer behind.
async fn said_about(pool: &SqlitePool, event: &str, asked: &Doc) -> (String, serde_json::Value) {
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT severity, entity_type, event_payload_json FROM audit_log \
         WHERE event_type = ? AND entity_id = ?",
    )
    .bind(event)
    .bind(&asked.id)
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(rows.len(), 1, "{event}: {rows:?}");
    assert_eq!(rows[0].1, "fiscal_document");
    assert!(audit_rows(pool, BEHIND).await.is_empty());
    let row: serde_json::Value = serde_json::from_str(&rows[0].2).unwrap();
    assert_eq!(row["fiscal_number"], FN, "{row}");
    assert_eq!(row["doc_lnd"], asked.lnd, "{row}");
    (rows[0].0.clone(), row)
}

/// The sale `asked` is taken and told of `shown`, a check of the kind `kind` that is no older taken
/// document of ours: not refused, the divergence in one Error row.
async fn the_sale_is_issued_and_the_drift_recorded(
    g: &Gateway,
    shown: &str,
    kind: &str,
    case: &str,
) {
    let pool = g.app.db();
    let asked = is_issued_and_in_progress(g, "SELL", "asked", CASH_SALE).await;
    let (severity, row) = said_about(pool, "INLINE_CONFIRM_DRIFT", &asked).await;
    assert_eq!(severity, "ERROR", "{case}");
    assert_eq!(row["expected"], asked.number.as_str(), "{case}: {row}");
    assert_eq!(row["observed"], shown, "{case}: {row}");
    assert_eq!(row["kind"], kind, "{case}: {row}");
}

/// A foreign number at the question right after the send: the sale is issued, not refused; the
/// divergence is one Error row. Told the truth, the next tick confirms it as any other `SENT`
/// document, and the shift's Z is accepted. (Before bd `PRRO_GATE-dhll`: a 500, the request closed
/// as refused, the document at `KVT2` for good and the shift's Z a 500 too.)
#[tokio::test]
async fn a_taken_sale_whose_confirmation_names_a_foreign_check_is_not_refused() {
    let g = sells_online().await;
    let foreign = "DPS-SOMEBODY-ELSE";
    g.tax.answer_last_chk_in(0, LastChkReply::Foreign(foreign));
    the_sale_is_issued_and_the_drift_recorded(&g, foreign, "foreign", "a foreign number").await;
    clean(g.app.db()).await;

    the_next_tick_confirms(&g, "SELL", "asked", CASH_SALE).await;
    issue_online(&g, CASHIER_A, "Z_REPORT", "z", NO_GOODS).await;
    clean(g.app.db()).await;
}

/// Every other check is recorded as a drift at the sale, its kind named, never as an answer behind:
/// another register's, one of ours never owed, and a taken document of ours NEWER than the sale (the
/// states and the row's `lnd` set by hand).
///
/// The document right before the sale is what the sale chains from: shown whatever state the ledger
/// keeps it in, it is an answer behind (rule G6 of the one reading; it was a drift for `REJECTED`
/// and manual reconciliation).
#[tokio::test]
async fn a_sale_told_any_other_number_is_a_recorded_drift_and_not_an_answer_behind() {
    let g = sells_online().await;
    let other = "DPS-OTHER-REGISTER";
    another_registers_document(g.app.db(), other).await;
    g.tax.answer_last_chk_in(0, LastChkReply::Foreign(other));
    the_sale_is_issued_and_the_drift_recorded(&g, other, "foreign", "another register's").await;

    for state in ["REJECTED", RMR] {
        let g = sells_online().await;
        let pool = g.app.db();
        let older = doc(pool, "older").await;
        set_state(pool, older.lnd, state).await;
        g.tax.lag_once();
        is_issued_and_in_progress(&g, "SELL", "asked", CASH_SALE).await;
        let rows = audit_rows(pool, BEHIND).await;
        assert_eq!(rows.len(), 1, "{state}: {rows:?}");
        assert_eq!(rows[0].1["answer"], "predecessor", "{state}");
        assert_eq!(rows[0].1["actual_id_from_dps"], older.number.as_str());
        assert!(audit_rows(pool, "INLINE_CONFIRM_DRIFT").await.is_empty());
    }

    let g = sells_online().await;
    let pool = g.app.db();
    set_state(pool, 1, "CANCELLED").await;
    g.tax.answer_last_chk_in(0, LastChkReply::Held(OPENING));
    the_sale_is_issued_and_the_drift_recorded(&g, OPENING, "own_never_owed", "never owed").await;
    assert_eq!(audit_rows(pool, NEVER_OWED).await.len(), 1);

    let g = sells_online().await;
    let pool = g.app.db();
    sqlx::query("UPDATE fiscal_documents SET lnd = lnd + 100 WHERE lnd = 1")
        .execute(pool)
        .await
        .unwrap();
    g.tax.answer_last_chk_in(0, LastChkReply::Held(OPENING));
    the_sale_is_issued_and_the_drift_recorded(&g, OPENING, "own_later", "a newer one").await;
    let (opening, asked) = (doc(pool, "open").await, doc(pool, "asked").await);
    assert!(
        opening.lnd > asked.lnd && opening.state == "ACK",
        "fixture: taken, and newer than the sale"
    );
}

/// What else the question right after the send may bring, none of it against the sale: a document of
/// ours a person ruled out (named, and the sign of an answer behind), one a person has yet to rule on
/// (named), the question refused (its code recorded), an answer that says nothing (no row at all).
#[tokio::test]
async fn a_sale_told_of_a_persons_document_or_nothing_is_in_progress() {
    let g = sells_online().await;
    let pool = g.app.db();
    rule_the_opening_out(pool).await;
    g.tax.answer_last_chk_in(0, LastChkReply::Held(OPENING));
    let asked = is_issued_and_in_progress(&g, "SELL", "asked", CASH_SALE).await;
    assert_eq!(audit_rows(pool, RULED_OUT).await[0].0, asked.id);
    let rows = audit_rows(pool, BEHIND).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].1["answer"], "own_ruled_out");

    let g = sells_online().await;
    let pool = g.app.db();
    set_state(pool, 1, RMR).await;
    g.tax.answer_last_chk_in(0, LastChkReply::Held(OPENING));
    let asked = is_issued_and_in_progress(&g, "SELL", "asked", CASH_SALE).await;
    assert_eq!(audit_rows(pool, UNDECIDED).await[0].0, asked.id);
    assert!(audit_rows(pool, BEHIND).await.is_empty());

    let g = sells_online().await;
    g.tax.answer_last_chk_in(0, LastChkReply::Coded(-5));
    is_issued_and_in_progress(&g, "SELL", "asked", CASH_SALE).await;
    assert_eq!(audit_rows(g.app.db(), REFUSED).await.len(), 1);

    let g = sells_online().await;
    let mark = audit_mark(g.app.db()).await;
    g.tax
        .answer_last_chk_in(0, LastChkReply::Named("DPS-SOMEBODY-ELSE"));
    is_issued_and_in_progress(&g, "SELL", "asked", CASH_SALE).await;
    let written = audit_since(g.app.db(), mark).await;
    assert!(
        !written
            .iter()
            .any(|(event, _)| event.starts_with("INLINE_CONFIRM") || event == BEHIND),
        "{written:?}"
    );
}

/// "No document of this register" right after the send — for the register's FIRST document that is
/// what an answer behind looks like — says nothing against it, nor against a later one: a Warning
/// row with the number the send was answered with, no sign of an answer behind. Told the truth, the
/// next tick confirms each.
#[tokio::test]
async fn an_empty_answer_right_after_the_send_refuses_nothing() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    g.tax.say_no_document();
    for (command, idem, payload, empty) in [
        ("SHIFT_OPEN", "the-first", NO_GOODS, None),
        ("SELL", "a-later-one", CASH_SALE, Some(NO_DOCUMENT[0])),
        ("SELL", "one-more", CASH_SALE, Some(NO_DOCUMENT[1])),
    ] {
        match empty {
            None => g.tax.lag_once(),
            Some(empty) => g.tax.answer_last_chk_in(0, empty),
        }
        let asked = is_issued_and_in_progress(&g, command, idem, payload).await;
        let (severity, row) = said_about(pool, "INLINE_CONFIRM_EMPTY_ANSWER", &asked).await;
        assert_eq!(severity, "WARNING", "{row}");
        assert_eq!(row["server_fiscal_no"], asked.number.as_str(), "{row}");
        assert!(audit_rows(pool, "INLINE_CONFIRM_DRIFT").await.is_empty());
        assert!(!attention(pool).await.contains(&CODE.to_string()));
        clean(pool).await;
        the_next_tick_confirms(&g, command, idem, payload).await;
    }
    issue_online(&g, CASHIER_A, "Z_REPORT", "z", NO_GOODS).await;
}

/// The document `idem`, asked for with `command`, is taken and the question about it answered
/// behind: in progress, the one row about it (`asked_by` = `sale`), no drift.
async fn waits_and_the_program_is_told_in_progress(
    g: &Gateway,
    command: &str,
    idem: &str,
    payload: &str,
    named: &Doc,
) -> Doc {
    let pool = g.app.db();
    let mark = audit_mark(pool).await;
    g.tax.lag_once();
    let asked = is_issued_and_in_progress(g, command, idem, payload).await;
    assert!(audit_rows(pool, "INLINE_CONFIRM_DRIFT").await.is_empty());
    let said: Vec<_> = (audit_rows(pool, BEHIND).await.into_iter())
        .filter(|(entity, _)| *entity == asked.id)
        .collect();
    assert_eq!(said.len(), 1, "{command}: {said:?}");
    let row = &said[0].1;
    assert_eq!(row["asked_by"], "sale", "{row}");
    assert_eq!(row["doc_lnd"], asked.lnd, "{row}");
    assert_eq!(row["actual_id_from_dps"], named.number.as_str(), "{row}");
    assert_eq!(row["returned_lnd"], named.lnd, "{row}");
    assert!(row["attempt_no"].is_null(), "no row of its own: {row}");
    nothing_wrong_was_said(pool, mark).await;
    clean(pool).await;
    asked
}

/// Told the truth, one convergence tick confirms the document and closes its request; the replay of
/// the same key is answered with the receipt, and nothing is sent again.
async fn the_next_tick_confirms(g: &Gateway, command: &str, idem: &str, payload: &str) {
    let pool = g.app.db();
    let sends = g.tax.sends();
    let summary = converge(g).await;
    assert_eq!(summary.errors, 0, "{command}: {summary:?}");
    assert_eq!(doc_state(pool, idem).await, "ACK", "{command}");
    assert_eq!(request_state(pool, idem).await, "DONE", "{command}");
    let replay = drive(g, CASHIER_A, command, idem, payload).await;
    assert_eq!((replay.status, replay.code.as_str()), (200, "ACK"));
    assert_eq!(g.tax.sends(), sends, "{command}: nothing sent again");
    clean(pool).await;
}

const CASH_RETURN: &str = r#"{"direction":"RETURN","goods":[{"name":"Item","quantity_milli":1000,"price_kopecks":1500,"tax_group_1":1,"tax_group_2":0,"article_code":1}],"payments":[{"type":"CASH","amount_kopecks":1500}],"totals":{"sale_kopecks":0,"return_kopecks":1500}}"#;
const SERVICE_IN: &str = r#"{"direction":"SALE","goods":[],"payments":[],"totals":{"sale_kopecks":5000,"return_kopecks":0}}"#;
const SERVICE_OUT: &str = r#"{"direction":"SALE","goods":[],"payments":[],"totals":{"sale_kopecks":0,"return_kopecks":1000}}"#;

/// The question right after an online send answered with the document before it, for every kind of
/// document in turn — a sale, service cash, a return, the shift's Z, the next shift's opening:
/// none is refused, each is confirmed by the next tick, and the document after it is accepted.
#[tokio::test]
async fn a_document_just_taken_and_the_answer_behind_is_in_progress_and_then_confirmed() {
    let g = sells_online().await;
    let pool = g.app.db();
    let mut named = doc(pool, "older").await;
    for (command, payload) in [
        ("SELL", CASH_SALE),
        ("SERVICE_IN", SERVICE_IN),
        ("SERVICE_OUT", SERVICE_OUT),
        ("RETURN", CASH_RETURN),
        ("Z_REPORT", NO_GOODS),
        ("SHIFT_OPEN", NO_GOODS),
    ] {
        let idem = format!("asked-{command}");
        waits_and_the_program_is_told_in_progress(&g, command, &idem, payload, &named).await;
        the_next_tick_confirms(&g, command, &idem, payload).await;
        named = doc(pool, &idem).await;
    }
    issue_online(&g, CASHIER_A, "SELL", "in-the-next-shift", CASH_SALE).await;
    let shifts: Vec<String> = (shift_rows(pool).await.into_iter())
        .map(|(_, state)| state)
        .collect();
    assert_eq!(shifts, vec!["CLOSED".to_string(), "OPENED".to_string()]);
    g.tax.assert_nothing_registered_twice();
}

/// The answers stay one document behind for two sales: neither is refused, and the second is told
/// the number of the first, which is itself still waiting. The truth confirms both.
#[tokio::test]
async fn two_sales_in_a_row_with_the_answer_behind_are_both_confirmed() {
    let g = sells_online().await;
    let pool = g.app.db();
    let older = doc(pool, "older").await;
    let first =
        waits_and_the_program_is_told_in_progress(&g, "SELL", "one", CASH_SALE, &older).await;
    waits_and_the_program_is_told_in_progress(&g, "SELL", "two", CASH_SALE, &first).await;
    for _ in 0..2 {
        assert_eq!(converge(&g).await.errors, 0);
    }
    for idem in ["one", "two"] {
        assert_eq!(doc_state(pool, idem).await, "ACK", "{idem}");
        assert_eq!(request_state(pool, idem).await, "DONE", "{idem}");
    }
    issue_online(&g, CASHIER_A, "Z_REPORT", "z", NO_GOODS).await;
    clean(pool).await;
}

/// The answer about the sale stays behind past the fifteen minutes, counted from the sale's own
/// row: one Warning row for good, the status carries the code, the journal counts it as the tax
/// service's. The truth ends it.
#[tokio::test]
async fn a_sale_waiting_past_fifteen_minutes_is_shown_as_the_tax_services() {
    let g = sells_online().await;
    let pool = g.app.db();
    let older = doc(pool, "older").await;
    let asked =
        waits_and_the_program_is_told_in_progress(&g, "SELL", "asked", CASH_SALE, &older).await;
    g.tax.show_as_latest(&older.number);
    converge(&g).await;
    assert!(audit_rows(pool, WAITS).await.is_empty(), "not yet");
    assert!(!attention(pool).await.contains(&CODE.to_string()));

    first_seen_behind_long_ago(pool).await;
    for _ in 0..2 {
        converge(&g).await;
    }
    let rows = audit_rows(pool, WAITS).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].0, asked.id);
    assert_eq!(rows[0].1["first_behind_at"], "2020-01-15 10:00:00");
    assert!(attention(pool).await.contains(&CODE.to_string()));
    let found = problems(pool).await;
    let waits: Vec<_> = found.iter().filter(|r| r.kind == WAITS).collect();
    assert_eq!(waits.len(), 1, "{found:#?}");
    assert_eq!(waits[0].class(), ProblemClass::TaxService);

    g.tax.show_as_latest(&asked.number);
    the_next_tick_confirms(&g, "SELL", "asked", CASH_SALE).await;
    assert!(!attention(pool).await.contains(&CODE.to_string()));
}

/// The rows about the answer cannot be written (a trigger refuses them): the taken sale is not
/// refused for that — it waits, the failure is in the log, and the next tick's question writes them.
#[tokio::test]
async fn a_sale_is_not_refused_because_the_answer_behind_could_not_be_recorded() {
    let g = sells_online().await;
    let pool = g.app.db();
    sqlx::query(&format!(
        "CREATE TRIGGER refuse_behind BEFORE INSERT ON audit_log \
         WHEN NEW.event_type = '{BEHIND}' BEGIN SELECT RAISE(ABORT, 'refused by the test'); END"
    ))
    .execute(pool)
    .await
    .unwrap();
    let (errors, _watching) = Errors::watch();
    let older = doc(pool, "older").await;
    g.tax.lag_once();
    let answer = drive(&g, CASHIER_A, "SELL", "asked", CASH_SALE).await;
    assert_eq!((answer.status, answer.code.as_str()), (202, "IN_PROGRESS"));
    assert_eq!(doc_state(pool, "asked").await, "SENT");
    assert_eq!(request_state(pool, "asked").await, "PROCESSING");
    assert!(audit_rows(pool, BEHIND).await.is_empty());
    let said = errors.said();
    assert!(said.contains("the document waits SENT"), "{said}");

    sqlx::query("DROP TRIGGER refuse_behind")
        .execute(pool)
        .await
        .unwrap();
    let asked = doc(pool, "asked").await;
    g.tax.show_as_latest(&older.number);
    converge(&g).await;
    let rows = audit_rows(pool, BEHIND).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].1["asked_by"], "probe");
    g.tax.show_as_latest(&asked.number);
    the_next_tick_confirms(&g, "SELL", "asked", CASH_SALE).await;
}

// ─── the other readers of the same question ──────────────────────────────────────────────────

/// The online convergence asks about a resting `KVT1` document (the state set by hand) the same
/// question: an answer behind is a hold there too, told as the drain's; no error. Then the truth
/// confirms it.
#[tokio::test]
async fn an_online_kvt1_document_and_the_answer_behind_is_held_by_the_convergence() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "open", NO_GOODS).await;
    issue_online(&g, CASHIER_A, "SELL", "older", CASH_SALE).await;
    g.tax.last_chk_down(true);
    let answer = drive(&g, CASHIER_A, "SELL", "asked", CASH_SALE).await;
    g.tax.last_chk_down(false);
    assert_eq!(doc_state(pool, "asked").await, "SENT", "{answer:?}");
    set_state(pool, doc(pool, "asked").await.lnd, "KVT1").await;
    let older = doc(pool, "older").await;
    g.tax.show_as_latest(&older.number);
    let mark = audit_mark(pool).await;

    for _ in 0..2 {
        let summary = converge(&g).await;
        assert_eq!((summary.held_kvt1, summary.errors), (1, 0), "{summary:?}");
    }
    let asked = doc(pool, "asked").await;
    assert_eq!((asked.state.as_str(), asked.holds), ("KVT1", 0));
    said_behind_once(pool, &asked, &older).await;
    nothing_wrong_was_said(pool, mark).await;

    g.tax.show_as_latest(&asked.number);
    let summary = converge(&g).await;
    assert_eq!(summary.acked_from_kvt1, 1, "{summary:?}");
    assert_eq!(doc_state(pool, "asked").await, "ACK");
    clean(pool).await;
}

/// The operator's `Accepted` ruling on the held document of a drain stop, with its true number,
/// while `lastChk` names an older document of ours: refused as today, the Warning row naming the
/// number shown; nothing of the wait is recorded about the document (the question is a person's).
/// Once the tax service shows it, the same ruling passes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_accepted_ruling_is_not_confirmed_by_an_answer_that_is_behind() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    stopped_online_shift(&g, -5).await;
    let own = g.tax.refused_id();
    let older = doc(pool, "online-sell").await;
    g.tax.show_as_latest(&older.number);
    let channel = open_channel(&g, runner(&g)).await;
    let ruling = ActionRequest::ResolveOperatorPending {
        fiscal_number: FN.into(),
        reservation_id: pending_reservation_hex(pool).await,
        resolution: "accepted".into(),
        accepted_fiscal_number: Some(own.clone()),
        mac_seed: None,
    };
    let before = ledger(pool).await;

    let refused = run_command(&g.config_path, ruling.clone(), None).await;
    assert_eq!(refused.exit_code, 65, "{refused:?}");
    assert_eq!(ledger(pool).await, before, "nothing changed");
    let rows = audit_rows(pool, NOT_CONFIRMED).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].1["typed_fiscal_number"], own.as_str());
    assert_eq!(rows[0].1["tax_service_last"], older.number.as_str());
    assert!(audit_rows(pool, BEHIND).await.is_empty());
    assert_eq!(node_mode(pool).await, "STOP_MODE");

    g.tax.show_as_latest(&own);
    let accepted = run_command(&g.config_path, ruling, None).await;
    channel.close().await;
    assert_eq!(accepted.exit_code, 0, "{accepted:?}");
    let (_, _, finalized) = tick(&g).await;
    assert!(finalized, "the drain finishes");
    clean(pool).await;
}
