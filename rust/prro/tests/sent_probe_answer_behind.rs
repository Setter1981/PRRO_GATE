//! A `lastChk` answer that is BEHIND our own proof (bd `PRRO_GATE-l78f`).
//!
//! A `SENT` document carries the tax service's own answer: its send was answered with a fiscal
//! number. When the probe of such a document is told one of our OLDER taken documents, the answer
//! is behind: the document stays `SENT`, nothing is escalated, and it is asked about again on the
//! next pass; the start's tip guard told the same does not block the register. The same for "no
//! document of this register" in either shape, for a code request of ours, and for a document of
//! ours a person ruled "not accepted" or has still to decide on. Only a check that is not ours — or
//! one of ours that was never sent — still sends the document to manual reconciliation. The offline
//! session's BEGIN under the same answer is in `invariant_fuzzer_reads.rs`.
//!
//! Driven through the real ingress core, write path, boot and convergence tick over a stub tax
//! service that keeps what it took; made-up names.

mod admin_ui_common;
mod common;
mod drain_stop_common;
mod operator_actions_common;

use std::sync::Arc;

use chrono::{DateTime, Utc};
use common::attached_check::attached_check;
use drain_stop_common::*;
use prro::db::models::enums::DocType;
use prro::db::models::ids::DocumentId;
use prro::db::repositories::fiscal_documents::AnswerBehindDocument;
use prro::problems::journal::{Journal, Thresholds};
use prro::problems::store::{self, ProblemRow};
use prro::problems::{ProblemClass, KIND_DOC_STUCK};
use prro::services::reconciliation::boot_phase::ANSWER_BEHIND_SHOWN_AFTER_SECS;
use prro::services::reconciliation::online_convergence::TickSummary;
use prro::services::reconciliation::RuntimeView;
use prro::services::time_budget::Clock;
use sqlx::SqlitePool;

const Z: &str = "Z_REPORT";
const BEHIND: &str = "SENT_PROBE_LAST_CHK_BEHIND";
const WAITS: &str = "SENT_DOCUMENT_WAITS_ANSWER_BEHIND";
const CODE: &str = "TAX_ANSWER_BEHIND";
/// The first words of the maintenance page's line.
const LINE: &str = "ДПС відповідає із запізненням";
/// The first words of what stands under it.
const UNDER_THE_LINE: &str = "Поки каса онлайн, шлюз питає ДПС щохвилини";
const GUARD_BEHIND: &str = "TIP_GUARD_DEFERRED_ANSWER_BEHIND";
const MISMATCH: &str = "BOOT_SENT_LAST_CHK_MISMATCH_RM";
const TICKS: usize = 7;

/// Who asks about the document.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Asker {
    Start,
    Tick,
}

/// One online-convergence tick, as the service's loop runs it (under the register's lease).
async fn tick_online(g: &Gateway) -> TickSummary {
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

async fn asked_by(g: Gateway, asker: Asker) -> Gateway {
    match asker {
        Asker::Start => g.restart().await,
        Asker::Tick => {
            tick_online(&g).await;
            g
        }
    }
}

/// A shift with a confirmed sale `older`, then the online document `command` (`probed`): the tax
/// service answered its send, the confirmation did not come — it rests `SENT`.
async fn a_sent_document(command: &str) -> Gateway {
    a_sent_document_after(command, None).await
}

/// [`a_sent_document`], with a request for offline codes the tax service granted just before the
/// document of request `codes_before` (`"older"` or `"probed"`).
async fn a_sent_document_after(command: &str, codes_before: Option<&str>) -> Gateway {
    let g = gateway(Seam::Closed).await;
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "open", NO_GOODS).await;
    if codes_before == Some("older") {
        granted_code_request(g.app.db()).await;
    }
    issue_online(&g, CASHIER_A, "SELL", "older", CASH_SALE).await;
    if codes_before == Some("probed") {
        granted_code_request(g.app.db()).await;
    }
    g.tax.last_chk_down(true);
    let payload = if command == Z { NO_GOODS } else { CASH_SALE };
    let answer = drive(&g, CASHIER_A, command, "probed", payload).await;
    g.tax.last_chk_down(false);
    let pool = g.app.db();
    assert_eq!(doc_state(pool, "probed").await, "SENT", "{answer:?}");
    assert_eq!(node_mode(pool).await, "ONLINE", "fixture");
    g
}

/// The signed content of the code request [`granted_code_request`] leaves.
const CODE_REQUEST: &[u8] = b"<RQ V=\"1\">T112</RQ>";

/// What an accepted code request leaves behind, written by hand: the chain seed moved to its
/// content's hash and the witness row at the ordinal the next document will take.
async fn granted_code_request(pool: &SqlitePool) {
    use sha2::Digest;
    let seed: [u8; 32] = sha2::Sha256::digest(CODE_REQUEST).into();
    sqlx::query(
        "INSERT INTO chain_seed_transitions (fiscal_number, lnd_at_write, new_seed, source) \
         SELECT fiscal_number, next_lnd, ?, 'T112' FROM node_state WHERE fiscal_number = ?",
    )
    .bind(&seed[..])
    .bind(FN)
    .execute(pool)
    .await
    .unwrap();
    prro::db::repositories::node_state::seed_prevhash(pool, FN, &seed)
        .await
        .unwrap();
}

/// The number and the `lnd` of the document of request `idem`.
async fn number_and_lnd(pool: &SqlitePool, idem: &str) -> (String, i64) {
    let lnd = sqlx::query_scalar(
        "SELECT fd.lnd FROM fiscal_documents fd \
         JOIN ingress_inbox i ON i.request_id = fd.request_id \
         WHERE i.idempotency_key = ? AND fd.fiscal_number = ?",
    )
    .bind(idem)
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap();
    (server_number(pool, idem).await.expect("its number"), lnd)
}

/// `(outcome, error kind)` of every probe of `probed`, oldest first.
async fn probes(pool: &SqlitePool) -> Vec<(Option<String>, Option<String>)> {
    sqlx::query_as(
        "SELECT tt.outcome_kind, tt.error_kind FROM transport_trace tt \
         JOIN fiscal_documents fd ON fd.document_id = tt.document_id \
         JOIN ingress_inbox i ON i.request_id = fd.request_id \
         WHERE i.idempotency_key = 'probed' AND fd.fiscal_number = ? AND tt.is_probe = 1 \
         ORDER BY tt.attempt_no",
    )
    .bind(FN)
    .fetch_all(pool)
    .await
    .unwrap()
}

/// The one row an answer that is behind leaves, however many passes asked.
async fn said_behind_once(pool: &SqlitePool) {
    let (returned, returned_lnd) = number_and_lnd(pool, "older").await;
    let (_, lnd) = number_and_lnd(pool, "probed").await;
    let rows = audit_rows(pool, BEHIND).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    let (entity, payload) = &rows[0];
    assert_eq!(payload["document_id"], entity.as_str());
    assert_eq!(payload["doc_lnd"], lnd);
    assert_eq!(payload["actual_id_from_dps"], returned.as_str());
    assert_eq!(payload["returned_lnd"], returned_lnd);
    assert!(returned_lnd < lnd, "fixture: an older document");
    assert!(audit_rows(pool, MISMATCH).await.is_empty());
}

/// The start: told the older document once, it leaves the `SENT` one where it is and the register
/// working; the next pass, told the truth, confirms it as ever.
#[tokio::test]
async fn a_start_told_our_older_document_leaves_the_sent_one_for_the_next_pass() {
    let g = a_sent_document("SELL").await;
    let mark = audit_mark(g.app.db()).await;
    g.tax.lag_once();
    let g = g.restart().await;
    let pool = g.app.db();
    assert_eq!(doc_state(pool, "probed").await, "SENT");
    assert_eq!(node_mode(pool).await, "ONLINE");
    said_behind_once(pool).await;
    let behind = (
        Some("RETRYABLE_SERVER".to_string()),
        Some("LAST_CHK_BEHIND".to_string()),
    );
    assert_eq!(probes(pool).await, vec![behind]);
    // The start's own summary counts it with the probes that settled nothing: asked once, deferred.
    let summaries = audit_rows(pool, "NODE_STATE_BOOT_RECONCILED").await;
    let (_, summary) = summaries.last().expect("the start's summary row");
    assert_eq!(
        summary["by_outcome"]["sent_probe_failure_deferred"], 1,
        "{summary}"
    );
    assert_eq!(summary["by_outcome"]["sent_mismatch_to_manual"], 0);
    let written = audit_since(pool, mark).await;
    assert!(
        !written.iter().any(|(_, s)| s == "CRITICAL" || s == "ERROR"),
        "{written:?}"
    );

    let (sends, shift) = (g.tax.sends(), projection(pool).await);
    let summary = tick_online(&g).await;
    assert_eq!(summary.advanced_sent_to_kvt1, 1, "{summary:?}");
    assert_eq!(doc_state(pool, "probed").await, "ACK");
    assert_eq!(projection(pool).await, shift);
    assert_eq!(g.tax.sends(), sends, "nothing sent");
    issue_online(&g, CASHIER_A, "SELL", "after", CASH_SALE).await;
    prro::db::invariant_scan::assert_clean(pool).await;
}

/// Every question of one start answered with the older document — the probe's, then the tip
/// guard's: the register is not `BLOCKED` and the document stays `SENT`; the truth later confirms
/// it and the register sells.
#[tokio::test]
async fn a_start_told_our_older_document_twice_does_not_block_the_register() {
    let g = a_sent_document("SELL").await;
    let (older, _) = number_and_lnd(g.app.db(), "older").await;
    let (own, _) = number_and_lnd(g.app.db(), "probed").await;
    g.tax.show_as_latest(&older);
    let (asked, mark) = (g.tax.last_chks(), audit_mark(g.app.db()).await);
    let g = g.restart().await;
    let pool = g.app.db();
    assert_eq!(node_mode(pool).await, "ONLINE");
    assert_eq!(doc_state(pool, "probed").await, "SENT");
    assert_eq!(g.tax.last_chks(), asked + 2, "the probe, then the guard");
    said_behind_once(pool).await;
    let rows = audit_rows(pool, GUARD_BEHIND).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    let (entity, payload) = &rows[0];
    assert_eq!(entity, FN);
    assert_eq!(payload["fiscal_number"], FN);
    assert_eq!(payload["expected_server_fiscal_no"], own.as_str());
    assert_eq!(payload["dps_last_chk_id"], older.as_str());
    let written = audit_since(pool, mark).await;
    assert!(
        written.contains(&(GUARD_BEHIND.to_string(), "WARNING".to_string()))
            && !written.iter().any(|(_, s)| s == "CRITICAL" || s == "ERROR"),
        "{written:?}"
    );

    g.tax.show_as_latest(&own);
    let summary = tick_online(&g).await;
    assert_eq!(summary.advanced_sent_to_kvt1, 1, "{summary:?}");
    assert_eq!(doc_state(pool, "probed").await, "ACK");
    issue_online(&g, CASHIER_A, "SELL", "after", CASH_SALE).await;
    prro::db::invariant_scan::assert_clean(pool).await;
}

/// The convergence tick, the answer behind for many ticks: nothing moves, no limit counts, one row
/// is written; then the truth confirms the document — a sale, and a Z whose shift waits for it.
#[tokio::test]
async fn ticks_told_our_older_document_change_nothing_and_say_it_once() {
    for command in ["SELL", Z] {
        let g = a_sent_document(command).await;
        let pool = g.app.db();
        let (older, _) = number_and_lnd(pool, "older").await;
        let (own, _) = number_and_lnd(pool, "probed").await;
        g.tax.show_as_latest(&older);
        let (was, mark, asked) = (
            ledger(pool).await,
            audit_mark(pool).await,
            g.tax.last_chks(),
        );
        for n in 1..=TICKS {
            let summary = tick_online(&g).await;
            assert_eq!(summary.sent_not_converged, 1, "{command}, tick {n}");
            assert_eq!(summary.errors, 0, "{command}, tick {n}: {summary:?}");
        }
        assert_eq!(ledger(pool).await, was, "{command}: the ledger");
        assert_eq!(g.tax.last_chks(), asked + TICKS, "{command}: asked again");
        assert_eq!(
            audit_since(pool, mark).await,
            vec![(BEHIND.to_string(), "INFO".to_string())],
            "{command}: the rows written"
        );
        said_behind_once(pool).await;

        g.tax.show_as_latest(&own);
        let summary = tick_online(&g).await;
        assert_eq!(summary.advanced_sent_to_kvt1, 1, "{command}: {summary:?}");
        assert_eq!(doc_state(pool, "probed").await, "ACK", "{command}");
        prro::db::invariant_scan::assert_clean(pool).await;
    }
}

/// The question's own row says in words which document came back — its number and its `lnd` — and so
/// does the reason in the row of the answer that is behind.
#[tokio::test]
async fn the_questions_row_names_the_older_document_that_came_back() {
    let g = a_sent_document("SELL").await;
    let pool = g.app.db();
    let (older, older_lnd) = number_and_lnd(pool, "older").await;
    let (_, lnd) = number_and_lnd(pool, "probed").await;
    g.tax.show_as_latest(&older);
    tick_online(&g).await;
    let said: Vec<String> = sqlx::query_scalar(
        "SELECT COALESCE(tt.error_message, '') FROM transport_trace tt \
         JOIN fiscal_documents fd ON fd.document_id = tt.document_id \
         WHERE fd.fiscal_number = ? AND fd.lnd = ? AND tt.is_probe = 1 \
           AND tt.error_kind = 'LAST_CHK_BEHIND'",
    )
    .bind(FN)
    .bind(lnd)
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(said.len(), 1, "one question: {said:?}");
    let came_back = format!("id={older}, our own document (lnd={older_lnd})");
    assert!(said[0].contains(&came_back), "the question's row: {said:?}");
    let rows = audit_rows(pool, BEHIND).await;
    let rationale = rows[0].1["rationale"].as_str().expect("a rationale");
    assert!(rationale.contains(&came_back), "the reason: {rationale}");
}

/// An answer whose body does not decode is named as one in the question's own row, not as any
/// unexpected answer; the document stays `SENT`.
#[tokio::test]
async fn an_answer_that_does_not_decode_is_named_so_in_the_questions_row() {
    let g = a_sent_document("SELL").await;
    let pool = g.app.db();
    g.tax.answer_last_chk_in(0, LastChkReply::Undecodable);
    tick_online(&g).await;
    let undecodable = (
        Some("RETRYABLE_SERVER".to_string()),
        Some("LAST_CHK_DECODE_ESCALATE".to_string()),
    );
    assert_eq!(probes(pool).await, vec![undecodable]);
    assert_eq!(doc_state(pool, "probed").await, "SENT");
}

/// A start whose question got no answer counts it in its own summary: one probe that settled
/// nothing.
#[tokio::test]
async fn a_start_without_an_answer_counts_the_deferred_probe() {
    let g = a_sent_document("SELL").await;
    g.tax.last_chk_down(true);
    let g = g.restart().await;
    let pool = g.app.db();
    assert_eq!(doc_state(pool, "probed").await, "SENT");
    let summaries = audit_rows(pool, "NODE_STATE_BOOT_RECONCILED").await;
    let (_, summary) = summaries.last().expect("the start's summary row");
    assert_eq!(
        summary["by_outcome"]["sent_probe_failure_deferred"], 1,
        "{summary}"
    );
}

/// A check that opens and is nothing of ours: manual reconciliation, as ever.
#[tokio::test]
async fn a_check_that_is_not_ours_still_goes_to_manual_reconciliation() {
    for asker in [Asker::Start, Asker::Tick] {
        let g = a_sent_document("SELL").await;
        g.tax.show_content_as_latest(
            "DPS-SOMEBODY-ELSE",
            &attached_check(b"<RQ V=\"1\">NOT OURS</RQ>"),
        );
        let g = asked_by(g, asker).await;
        went_to_manual(g.app.db(), "DPS-SOMEBODY-ELSE", &format!("{asker:?}")).await;
    }
}

/// `probed` still rests `SENT` in a working register, told `answer` (the reading's name) about it:
/// one Info row that says so, the row the sign of the fifteen minutes is read from.
async fn waits(pool: &SqlitePool, answer: &str, row: &str) -> serde_json::Value {
    assert_eq!(node_mode(pool).await, "ONLINE", "{row}");
    rests_sent(pool, answer, row).await
}

/// [`waits`], whatever became of the register.
async fn rests_sent(pool: &SqlitePool, answer: &str, row: &str) -> serde_json::Value {
    assert_eq!(doc_state(pool, "probed").await, "SENT", "{row}");
    assert!(audit_rows(pool, MISMATCH).await.is_empty(), "{row}");
    let rows = audit_rows(pool, BEHIND).await;
    assert_eq!(rows.len(), 1, "{row}: {rows:?}");
    assert_eq!(rows[0].1["answer"], answer, "{row}: {rows:?}");
    rows[0].1.clone()
}

/// Constructed by hand: the older document's state (a document with a number the tax service gave
/// rests in none of these but by a ruling or an escalation). (The name is from when it escalated.)
/// Its number is ours, and it is what `probed` was chained from: the tax service had it BEFORE it
/// answered the send of `probed` with a number, whatever became of it here — the answer is behind.
#[tokio::test]
async fn our_older_document_that_is_not_a_taken_one_is_no_proof() {
    for state in ["REJECTED", RMR] {
        for asker in [Asker::Start, Asker::Tick] {
            let g = a_sent_document("SELL").await;
            let pool = g.app.db();
            let (older, _) = number_and_lnd(pool, "older").await;
            put_by_hand(pool, "older", state, false).await;
            g.tax.show_as_latest(&older);
            // At a start the tip guard asks too: a document that waits for a person defers it, one
            // our ledger does not count as taken blocks the register.
            let g = asked_by(g, asker).await;
            let row = format!("{state}, {asker:?}");
            rests_sent(g.app.db(), "predecessor", &row).await;
            let blocks = state == "REJECTED" && asker == Asker::Start;
            let mode = if blocks { "BLOCKED" } else { "ONLINE" };
            assert_eq!(node_mode(g.app.db()).await, mode, "{row}");
        }
    }
}

/// The document of request `idem` put into `state` by hand; `ruled_out`: with a "not accepted"
/// ruling.
async fn put_by_hand(pool: &SqlitePool, idem: &str, state: &str, ruled_out: bool) {
    let (_, lnd) = number_and_lnd(pool, idem).await;
    sqlx::query(
        "UPDATE fiscal_documents SET state = ?, chain_superseded_at = ? \
         WHERE fiscal_number = ? AND lnd = ?",
    )
    .bind(state)
    .bind(ruled_out.then_some("2020-01-15 09:00:00"))
    .bind(FN)
    .bind(lnd)
    .execute(pool)
    .await
    .unwrap();
    assert_eq!(doc_state(pool, idem).await, state, "fixture");
}

/// "No document of this register", in both shapes, about a document the tax service itself numbered:
/// the document waits, the register works (at a start, the tip guard told the same does not block
/// it), and the truth confirms the document later.
#[tokio::test]
async fn an_empty_answer_leaves_the_sent_document_waiting_in_either_shape() {
    for not_found in [true, false] {
        for asker in [Asker::Start, Asker::Tick] {
            let g = a_sent_document("SELL").await;
            let (own, _) = number_and_lnd(g.app.db(), "probed").await;
            if not_found {
                g.tax.last_chk_holds_none();
            } else {
                g.tax.show_content_as_latest("", &[]);
            }
            let sends = g.tax.sends();
            let g = asked_by(g, asker).await;
            let pool = g.app.db();
            let row = format!("NotFound: {not_found}, {asker:?}");
            let payload = waits(pool, "empty", &row).await;
            assert!(payload["returned_lnd"].is_null(), "{row}: {payload}");
            assert!(audit_rows(pool, "SENT_NOT_FOUND_ESCALATED_MANUAL")
                .await
                .is_empty());
            let deferred = audit_rows(pool, "TIP_GUARD_DEFERRED_EMPTY_ANSWER").await;
            assert_eq!(deferred.len(), usize::from(asker == Asker::Start), "{row}");
            assert_eq!(g.tax.sends(), sends, "{row}: nothing sent");

            if not_found {
                continue;
            }
            g.tax.show_as_latest(&own);
            tick_online(&g).await;
            assert_eq!(doc_state(pool, "probed").await, "ACK", "{row}");
            prro::db::invariant_scan::assert_clean(pool).await;
        }
    }
}

/// The tax service names a request for offline codes it granted: what stood just before the
/// document, or further back. Ours, and older than the document: the answer is behind.
#[tokio::test]
async fn a_code_request_of_ours_before_the_document_is_an_answer_that_is_behind() {
    for (codes_before, answer) in [("probed", "predecessor"), ("older", "own_request")] {
        for asker in [Asker::Start, Asker::Tick] {
            let g = a_sent_document_after("SELL", Some(codes_before)).await;
            g.tax
                .show_content_as_latest("T112-1", &attached_check(CODE_REQUEST));
            let g = asked_by(g, asker).await;
            let row = format!("before {codes_before}, {asker:?}");
            let payload = waits(g.app.db(), answer, &row).await;
            assert!(payload["returned_lnd"].is_null(), "{row}: {payload}");
            assert_eq!(payload["actual_id_from_dps"], "T112-1", "{row}");
        }
    }
}

/// The tax service names a document of ours a person ruled "not accepted": the document asked about
/// waits as for an answer that is behind, and an Error row says which one the tax service holds.
#[tokio::test]
async fn a_ruled_out_document_as_the_latest_check_leaves_the_sent_one_waiting() {
    let g = a_sent_document("SELL").await;
    let pool = g.app.db();
    let (open, open_lnd) = number_and_lnd(pool, "open").await;
    put_by_hand(pool, "open", RMR, true).await;
    g.tax.show_as_latest(&open);
    tick_online(&g).await;
    tick_online(&g).await;
    waits(pool, "own_ruled_out", "ruled out").await;
    let named = audit_rows(pool, "TAX_SERVICE_NAMES_RULED_OUT_DOCUMENT").await;
    assert_eq!(named.len(), 1, "once in a run: {named:?}");
    assert_eq!(named[0].1["named_document_lnd"], open_lnd);
    assert_eq!(named[0].1["dps_last_chk_id"], open.as_str());
}

/// The tax service names a document of ours that waits for a person: it took that one, and says
/// nothing about the document asked about. It waits; an Info row says so once in a run.
#[tokio::test]
async fn an_undecided_document_as_the_latest_check_leaves_the_sent_one_waiting() {
    let g = a_sent_document("SELL").await;
    let pool = g.app.db();
    let (open, open_lnd) = number_and_lnd(pool, "open").await;
    put_by_hand(pool, "open", RMR, false).await;
    g.tax.show_as_latest(&open);
    let mark = audit_mark(pool).await;
    tick_online(&g).await;
    tick_online(&g).await;
    assert_eq!(doc_state(pool, "probed").await, "SENT");
    assert_eq!(node_mode(pool).await, "ONLINE");
    assert_eq!(
        audit_since(pool, mark).await,
        vec![(
            "TAX_SERVICE_NAMES_UNDECIDED_DOCUMENT".to_string(),
            "INFO".to_string()
        )]
    );
    let named = audit_rows(pool, "TAX_SERVICE_NAMES_UNDECIDED_DOCUMENT").await;
    assert_eq!(named[0].1["named_document_lnd"], open_lnd);
    let said = probes(pool).await;
    assert!(
        said.iter()
            .all(|(_, kind)| kind.as_deref() == Some("LAST_CHK_OWN_UNDECIDED")),
        "{said:?}"
    );
}

/// The tax service holds a document of ours that, by the ledger, was never sent: that is our own
/// defect — manual reconciliation as for a foreign check, and a Critical row that names it.
#[tokio::test]
async fn a_never_sent_document_as_the_latest_check_goes_to_manual_reconciliation() {
    let g = a_sent_document("SELL").await;
    let pool = g.app.db();
    let (open, open_lnd) = number_and_lnd(pool, "open").await;
    put_by_hand(pool, "open", "CANCELLED", false).await;
    g.tax.show_as_latest(&open);
    let mark = audit_mark(pool).await;
    tick_online(&g).await;
    went_to_manual(pool, &open, "never owed").await;
    let named = audit_rows(pool, "TAX_SERVICE_NAMES_NEVER_OWED_DOCUMENT").await;
    assert_eq!(named.len(), 1, "{named:?}");
    assert_eq!(named[0].1["named_document_lnd"], open_lnd);
    assert!(audit_since(pool, mark).await.contains(&(
        "TAX_SERVICE_NAMES_NEVER_OWED_DOCUMENT".to_string(),
        "CRITICAL".to_string()
    )));
}

/// A check that cannot be opened, under an id we do not know, and a refusal of the question: neither
/// says anything about the document. It waits; the row of a failed question says what came (for a
/// refusal an Error row, with the code).
#[tokio::test]
async fn an_unopenable_check_and_a_refused_question_settle_nothing() {
    for (how, label, severity, said) in [
        (
            LastChkReply::Named("DPS-SOMEBODY-ELSE"),
            "LAST_CHK_UNOPENABLE",
            "WARNING",
            "DPS-SOMEBODY-ELSE",
        ),
        (
            LastChkReply::Coded(-2),
            "LAST_CHK_UNEXPECTED",
            "ERROR",
            "-2",
        ),
    ] {
        let g = a_sent_document("SELL").await;
        let pool = g.app.db();
        let mark = audit_mark(pool).await;
        g.tax.answer_last_chk_in(0, how);
        let summary = tick_online(&g).await;
        assert_eq!(summary.sent_not_converged, 1, "{how:?}: {summary:?}");
        assert_eq!(doc_state(pool, "probed").await, "SENT", "{how:?}");
        assert_eq!(node_mode(pool).await, "ONLINE", "{how:?}");
        assert_eq!(
            audit_since(pool, mark).await,
            vec![("BOOT_SENT_PROBE_DEFERRED".to_string(), severity.to_string())],
            "{how:?}"
        );
        let rows = audit_rows(pool, "BOOT_SENT_PROBE_DEFERRED").await;
        assert_eq!(rows[0].1["failure_label"], label, "{how:?}: {rows:?}");
        assert!(rows[0].1.to_string().contains(said), "{how:?}: {rows:?}");
        let kinds: Vec<_> = probes(pool).await.into_iter().map(|(_, k)| k).collect();
        assert_eq!(kinds, vec![Some(label.to_string())], "{how:?}");

        tick_online(&g).await;
        assert_eq!(doc_state(pool, "probed").await, "ACK", "{how:?}");
    }
}

/// The document named as the latest check without the check itself (only a double answers so): there
/// is no receipt to keep and nothing speaks against the document. It waits, a Warning row says so,
/// and the next pass confirms it. (It went to manual reconciliation.)
#[tokio::test]
async fn the_document_named_without_its_check_waits_for_the_next_pass() {
    use common::scripted_dps::ScriptedDps;
    use prro::transports::dps::error::DpsError;
    let g = a_sent_document("SELL").await;
    let pool = g.app.db();
    let (own, _) = number_and_lnd(pool, "probed").await;
    let mark = audit_mark(pool).await;
    let tax = ScriptedDps::new(Arc::default(), Arc::default());
    tax.push_last(Err(DpsError::ServerFiscalIdMismatch {
        expected_id: "ANOTHER".into(),
        actual_id: own,
    }));
    let ctx = signing_ctx_for(CASHIER_A);
    let sign = fn_sign();
    let view = RuntimeView {
        dps: &tax,
        signing_ctx: &ctx,
        fn_sign: &sign,
    };
    let summary = g.app.converge_online_for_fn(FN, &view).await.unwrap();
    assert_eq!(summary.sent_not_converged, 1, "{summary:?}");
    assert_eq!(summary.errors, 0, "{summary:?}");
    assert_eq!(doc_state(pool, "probed").await, "SENT");
    assert_eq!(node_mode(pool).await, "ONLINE");
    assert_eq!(
        audit_since(pool, mark).await,
        vec![(
            "BOOT_SENT_PROBE_DEFERRED".to_string(),
            "WARNING".to_string()
        )]
    );
    let rows = audit_rows(pool, "BOOT_SENT_PROBE_DEFERRED").await;
    assert_eq!(
        rows[0].1["failure_label"], "LAST_CHK_WITHOUT_THE_CHECK",
        "{rows:?}"
    );

    tick_online(&g).await;
    assert_eq!(doc_state(pool, "probed").await, "ACK");
    prro::db::invariant_scan::assert_clean(pool).await;
}

/// The check's id and its content name different things: the content is believed, and a Warning row
/// says so once in a run.
#[tokio::test]
async fn the_content_is_believed_over_the_id_and_the_disagreement_is_written_once() {
    const DISAGREE: &str = "TAX_ANSWER_ID_CONTENT_DISAGREE";
    let g = a_sent_document("SELL").await;
    let pool = g.app.db();
    let (own, _) = number_and_lnd(pool, "probed").await;
    let older = stored_signed(pool, "older").await;
    let probed = stored_signed(pool, "probed").await;

    // The document's own number over the content of the one before it: it is NOT confirmed.
    g.tax.show_content_as_latest(&own, &older);
    tick_online(&g).await;
    tick_online(&g).await;
    waits(pool, "predecessor", "own number, older content").await;
    let rows = audit_rows(pool, DISAGREE).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].1["kind"], "ID_OURS_CONTENT_OTHER");

    // An unknown number over the document's own content: the probe takes it for the document. (The
    // step to `ACK` is the confirm's own question, `kvt2_confirm.rs`.)
    g.tax.show_content_as_latest("DPS-ANOTHER-LABEL", &probed);
    tick_online(&g).await;
    let state = doc_state(pool, "probed").await;
    assert!(state == "KVT1" || state == "ACK", "{state}");
}

/// The whole road of a document the tax service shows under a number we do not know: a start takes it
/// for the document by its content and leaves it `KVT1`; the online tick, told the same, completes it
/// — its own confirmation believes the content too. Its number stays the one its send was answered
/// with, its request is done, the register sells.
#[tokio::test]
async fn a_document_taken_by_its_content_under_an_unknown_id_is_completed_by_the_tick() {
    let g = a_sent_document("SELL").await;
    let (own, _) = number_and_lnd(g.app.db(), "probed").await;
    let probed = stored_signed(g.app.db(), "probed").await;
    g.tax.show_content_as_latest("DPS-ANOTHER-LABEL", &probed);
    let sends = g.tax.sends();
    let g = g.restart().await;
    let pool = g.app.db();
    assert_eq!(doc_state(pool, "probed").await, "KVT1");
    assert_eq!(
        node_mode(pool).await,
        "ONLINE",
        "the tip guard told the same"
    );

    let summary = tick_online(&g).await;
    assert_eq!(summary.errors, 0, "{summary:?}");
    assert_eq!(doc_state(pool, "probed").await, "ACK");
    assert_eq!(number_and_lnd(pool, "probed").await.0, own);
    assert_eq!(g.tax.sends(), sends, "nothing sent");
    let request: String =
        sqlx::query_scalar("SELECT status FROM ingress_inbox WHERE idempotency_key = 'probed'")
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(request, "DONE");
    issue_online(&g, CASHIER_A, "SELL", "after", CASH_SALE).await;
    prro::db::invariant_scan::assert_clean(pool).await;
}

async fn went_to_manual(pool: &SqlitePool, returned: &str, row: &str) {
    assert_eq!(doc_state(pool, "probed").await, RMR, "{row}");
    let rows = audit_rows(pool, MISMATCH).await;
    assert_eq!(rows.len(), 1, "{row}: {rows:?}");
    assert_eq!(rows[0].1["actual_id_from_dps"], returned, "{row}");
    assert!(audit_rows(pool, BEHIND).await.is_empty(), "{row}");
}

// ─── shown to a person after fifteen minutes ────────────────────────────────────────────────────

/// A `SENT` document (`command`) the tax service has been asked about once and answered with the
/// older one — and goes on answering so.
async fn an_answer_behind(command: &str) -> Gateway {
    let g = a_sent_document(command).await;
    let (older, _) = number_and_lnd(g.app.db(), "older").await;
    g.tax.show_as_latest(&older);
    tick_online(&g).await;
    said_behind_once(g.app.db()).await;
    g
}

/// The first `BEHIND` row written at `at` (an SQL expression of SQLite's clock, or a literal).
async fn first_seen_behind(pool: &SqlitePool, at: &str) {
    let moved = sqlx::query(&format!(
        "UPDATE audit_log SET created_at = {at} \
         WHERE audit_id = (SELECT MIN(audit_id) FROM audit_log WHERE event_type = ?)"
    ))
    .bind(BEHIND)
    .execute(pool)
    .await
    .unwrap();
    assert_eq!(moved.rows_affected(), 1, "fixture: the first row");
}

fn seconds_ago(secs: i64) -> String {
    format!("datetime('now', '-{secs} seconds')")
}

/// 10:00 UTC of a winter day long past: 12:00 in Kyiv.
const LONG_AGO: &str = "'2020-01-15 10:00:00'";

async fn attention(pool: &SqlitePool) -> Vec<String> {
    prro::runtime::ingress::server::build_status(pool, FN, None)
        .await
        .expect("the status")
        .attention
}

/// What the register's maintenance page says.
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

struct At(DateTime<Utc>);
impl Clock for At {
    fn now_utc(&self) -> DateTime<Utc> {
        self.0
    }
}

/// The problems of the register after one tick of the journal, its clock `ahead` hours ahead: the
/// documents are then older than the watchdog's limit (their `updated_at` is left alone).
async fn problems(pool: &SqlitePool, ahead: i64) -> Vec<ProblemRow> {
    let thresholds = Thresholds::from_cfg(&prro::config::ProblemsCfg::default());
    let clock = Arc::new(At(Utc::now() + chrono::Duration::hours(ahead)));
    Journal::new(pool.clone(), thresholds, clock)
        .tick()
        .await
        .expect("a journal tick");
    store::list(pool, Some(FN)).await.unwrap()
}

/// The codes of the "a document rests in a state" problems.
fn stuck(rows: &[ProblemRow]) -> Vec<&str> {
    rows.iter()
        .filter(|r| r.kind == KIND_DOC_STUCK)
        .map(|r| r.code.as_str())
        .collect()
}

fn of_kind<'a>(rows: &'a [ProblemRow], kind: &str) -> Vec<&'a ProblemRow> {
    rows.iter().filter(|r| r.kind == kind).collect()
}

/// Before the fifteen minutes: an Info row and nothing for a person — no Warning, no code, no line,
/// no problem.
#[tokio::test]
async fn an_answer_behind_for_less_than_the_limit_is_shown_to_nobody() {
    let g = a_sent_document("SELL").await;
    let pool = g.app.db();
    let (older, _) = number_and_lnd(pool, "older").await;
    g.tax.show_as_latest(&older);
    let mark = audit_mark(pool).await;
    tick_online(&g).await;
    first_seen_behind(pool, &seconds_ago(ANSWER_BEHIND_SHOWN_AFTER_SECS - 60)).await;
    tick_online(&g).await;

    assert_eq!(
        audit_since(pool, mark).await,
        vec![(BEHIND.to_string(), "INFO".to_string())]
    );
    assert!(!attention(pool).await.contains(&CODE.to_string()));
    let said = page(&g).await;
    assert!(
        !said.contains(LINE) && !said.contains(UNDER_THE_LINE),
        "{said}"
    );
    let found = problems(pool, 0).await;
    assert!(
        of_kind(&found, BEHIND).is_empty() && of_kind(&found, WAITS).is_empty(),
        "{found:#?}"
    );
}

/// The limit itself: shown from the 900th second on.
#[test]
fn the_limit_is_fifteen_minutes_and_belongs_to_what_is_shown() {
    let aged = |age_secs| AnswerBehindDocument {
        document_id: DocumentId::from_bytes([7; 16]),
        lnd: 3,
        doc_type: DocType::Sell,
        server_fiscal_no: "N".into(),
        first_behind_at: "2020-01-15 10:00:00".into(),
        age_secs,
    };
    assert_eq!(ANSWER_BEHIND_SHOWN_AFTER_SECS, 15 * 60);
    assert!(!aged(899).is_shown());
    assert!(aged(900).is_shown());
    assert!(aged(901).is_shown());
}

/// A register waits with its Z report for the receipts only (the types of
/// `list_shift_pending_receipts_for_z_quiescence`).
#[test]
fn only_a_receipt_holds_the_z_report() {
    let holds = |doc_type| {
        AnswerBehindDocument {
            document_id: DocumentId::from_bytes([7; 16]),
            lnd: 3,
            doc_type,
            server_fiscal_no: "N".into(),
            first_behind_at: "2020-01-15 10:00:00".into(),
            age_secs: 0,
        }
        .blocks_z_report()
    };
    for receipt in [
        DocType::Sell,
        DocType::Return,
        DocType::ServiceIn,
        DocType::ServiceOut,
        DocType::CashAdvanceEpz,
    ] {
        assert!(holds(receipt), "{receipt:?}");
    }
    for other in [
        DocType::ShiftOpen,
        DocType::ShiftClose,
        DocType::ZReport,
        DocType::OfflineSessionBegin,
        DocType::OfflineSessionEnd,
    ] {
        assert!(!holds(other), "{other:?}");
    }
}

/// At the limit the next pass writes one Warning row about the document; the passes after it, a
/// later run's own `BEHIND` row and a restart write no second one. The row says which document,
/// what the tax service named instead, since when, and — for a receipt — that the Z waits.
#[tokio::test]
async fn at_the_limit_one_warning_row_is_written_for_the_documents_whole_life() {
    for command in ["SELL", Z] {
        let g = an_answer_behind(command).await;
        let pool = g.app.db();
        first_seen_behind(pool, LONG_AGO).await;
        // Another run of the gateway said it again just now: the first row counts.
        sqlx::query(
            "INSERT INTO audit_log (entity_type, entity_id, event_type, severity) \
             SELECT entity_type, entity_id, event_type, severity FROM audit_log \
             WHERE event_type = ?",
        )
        .bind(BEHIND)
        .execute(pool)
        .await
        .unwrap();
        let (was, mark) = (ledger(pool).await, audit_mark(pool).await);
        tick_online(&g).await;
        assert_eq!(
            audit_since(pool, mark).await,
            vec![(WAITS.to_string(), "WARNING".to_string())],
            "{command}"
        );
        tick_online(&g).await;
        assert_eq!(ledger(pool).await, was, "{command}: the ledger");
        let g = g.restart().await;
        let pool = g.app.db();
        tick_online(&g).await;

        let rows = audit_rows(pool, WAITS).await;
        assert_eq!(rows.len(), 1, "{command}: {rows:?}");
        let (entity, payload) = &rows[0];
        let (own, lnd) = number_and_lnd(pool, "probed").await;
        let (older, _) = number_and_lnd(pool, "older").await;
        assert_eq!(payload["document_id"], entity.as_str());
        assert_eq!(payload["doc_lnd"], lnd);
        assert_eq!(payload["doc_type"], command);
        assert_eq!(payload["server_fiscal_no"], own.as_str());
        assert_eq!(payload["actual_id_from_dps"], older.as_str());
        assert_eq!(payload["first_behind_at"], "2020-01-15 10:00:00");
        assert!(payload["age_secs"].as_i64().unwrap() > ANSWER_BEHIND_SHOWN_AFTER_SECS);
        let blocks = payload.get("blocks").and_then(|b| b.as_str());
        assert_eq!(blocks, (command == "SELL").then_some(Z), "{command}");
        assert_eq!(doc_state(pool, "probed").await, "SENT", "{command}");
        prro::db::invariant_scan::assert_clean(pool).await;
    }
}

/// The status and the maintenance page of a register whose document waits: the code; the document's
/// number, its type, since when; that the register sells — and that the Z waits, for a receipt only.
#[tokio::test]
async fn a_waiting_document_is_in_the_status_and_on_the_maintenance_page() {
    for (command, word, z_waits) in [
        (
            "SELL",
            "продаж",
            " Поки каса онлайн, Z-звіт вона не прийме, доки документ не підтверджено.",
        ),
        (Z, "Z-звіт", ""),
    ] {
        let g = an_answer_behind(command).await;
        let pool = g.app.db();
        first_seen_behind(pool, LONG_AGO).await;
        tick_online(&g).await;
        assert!(attention(pool).await.contains(&CODE.to_string()));
        let said = page(&g).await;
        let (own, _) = number_and_lnd(pool, "probed").await;
        let line = format!(
            "{LINE}: документ № {own} ({word}) чекає підтвердження з 15.01.2020 12:00. Продавати \
             можна.{z_waits} "
        );
        assert!(said.contains(&line), "{command}: {said}");
        assert_eq!(
            said.contains("доки документ не підтверджено"),
            command == "SELL",
            "{command}: {said}"
        );
        assert!(
            said.contains(&format!(
                "{UNDER_THE_LINE} й підтвердить документ сам. Якщо це триває довше години — \
                 зверніться до підтримки."
            )),
            "{command}: {said}"
        );
    }
}

/// The new waits are shown like the old one: "no document of this register", and a document of ours
/// ruled "not accepted".
#[tokio::test]
async fn an_empty_or_ruled_out_answer_is_shown_after_the_limit_too() {
    for ruled_out in [false, true] {
        let g = a_sent_document("SELL").await;
        let pool = g.app.db();
        if ruled_out {
            let (open, _) = number_and_lnd(pool, "open").await;
            put_by_hand(pool, "open", RMR, true).await;
            g.tax.show_as_latest(&open);
        } else {
            g.tax.last_chk_holds_none();
        }
        tick_online(&g).await;
        assert!(!attention(pool).await.contains(&CODE.to_string()));
        first_seen_behind(pool, LONG_AGO).await;
        tick_online(&g).await;
        let row = format!("ruled out: {ruled_out}");
        assert_eq!(audit_rows(pool, WAITS).await.len(), 1, "{row}");
        assert!(attention(pool).await.contains(&CODE.to_string()), "{row}");
        assert!(page(&g).await.contains(LINE), "{row}");
        let found = problems(pool, 0).await;
        let waits = of_kind(&found, WAITS);
        assert_eq!(waits.len(), 1, "{row}: {found:#?}");
        assert_eq!(waits[0].class(), ProblemClass::TaxService, "{row}");
    }
}

/// The register went offline before the limit: nobody asks any more and no Warning row is ever
/// written — the code and the line are there all the same, and the journal's watchdog names the
/// document (nothing else in the journal does).
#[tokio::test]
async fn a_register_that_stopped_asking_still_shows_the_document() {
    let g = an_answer_behind("SELL").await;
    let pool = g.app.db();
    go_offline(&g, 3).await;
    assert_eq!(node_mode(pool).await, "OFFLINE", "fixture");
    first_seen_behind(pool, &seconds_ago(ANSWER_BEHIND_SHOWN_AFTER_SECS + 1)).await;
    let asked = g.tax.last_chks();
    tick_online(&g).await;
    assert_eq!(g.tax.last_chks(), asked, "nobody asks");

    assert!(attention(pool).await.contains(&CODE.to_string()));
    let (own, _) = number_and_lnd(pool, "probed").await;
    let said = page(&g).await;
    assert!(
        said.contains(&format!("{LINE}: документ № {own} (продаж)")),
        "{said}"
    );
    let found = problems(pool, 24).await;
    assert!(of_kind(&found, WAITS).is_empty(), "{found:#?}");
    assert_eq!(stuck(&found), ["SENT"], "{found:#?}");
}

/// The problem journal: one problem of the tax service's class, and no second one of our defect for
/// the same document; another document resting in another state is recorded as ever.
#[tokio::test]
async fn a_waiting_document_is_one_problem_of_the_tax_service() {
    let g = an_answer_behind("SELL").await;
    let pool = g.app.db();
    first_seen_behind(pool, LONG_AGO).await;
    tick_online(&g).await;
    tick_online(&g).await;

    let found = problems(pool, 24).await;
    let waits = of_kind(&found, WAITS);
    assert_eq!(waits.len(), 1, "{found:#?}");
    assert_eq!(waits[0].class(), ProblemClass::TaxService);
    assert_eq!(waits[0].count, 1);
    assert!(waits[0].last_document_id.is_some());
    assert!(of_kind(&found, BEHIND).is_empty(), "{found:#?}");
    assert!(stuck(&found).is_empty(), "{found:#?}");

    // Constructed by hand: another document, resting before its confirmation.
    let (_, lnd) = number_and_lnd(pool, "older").await;
    sqlx::query("UPDATE fiscal_documents SET state = 'KVT1' WHERE fiscal_number = ? AND lnd = ?")
        .bind(FN)
        .bind(lnd)
        .execute(pool)
        .await
        .unwrap();
    let found = problems(pool, 24).await;
    assert_eq!(stuck(&found), ["KVT1"], "{found:#?}");
}

/// The document that waited has moved on (constructed by hand: it rests `KVT1`): its Warning row
/// was about the answer to a `SENT` one, the watchdog names the new rest.
#[tokio::test]
async fn a_document_that_waited_and_then_rests_elsewhere_is_named_by_the_watchdog() {
    let g = an_answer_behind("SELL").await;
    let pool = g.app.db();
    first_seen_behind(pool, LONG_AGO).await;
    tick_online(&g).await;
    let (_, lnd) = number_and_lnd(pool, "probed").await;
    sqlx::query("UPDATE fiscal_documents SET state = 'KVT1' WHERE fiscal_number = ? AND lnd = ?")
        .bind(FN)
        .bind(lnd)
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(stuck(&problems(pool, 24).await), ["KVT1"]);
    assert!(!attention(pool).await.contains(&CODE.to_string()));
}

/// It ends by itself: the tax service names the document, the code and the line are gone.
#[tokio::test]
async fn a_true_answer_takes_the_code_and_the_line_away() {
    let g = an_answer_behind("SELL").await;
    let pool = g.app.db();
    first_seen_behind(pool, LONG_AGO).await;
    tick_online(&g).await;
    assert!(attention(pool).await.contains(&CODE.to_string()));
    assert!(page(&g).await.contains(LINE));

    let (own, _) = number_and_lnd(pool, "probed").await;
    g.tax.show_as_latest(&own);
    tick_online(&g).await;
    assert_eq!(doc_state(pool, "probed").await, "ACK");
    assert!(!attention(pool).await.contains(&CODE.to_string()));
    let said = page(&g).await;
    assert!(
        !said.contains(LINE) && !said.contains(UNDER_THE_LINE),
        "{said}"
    );
    prro::db::invariant_scan::assert_clean(pool).await;
}
