//! A `lastChk` answer that is BEHIND our own proof (bd `PRRO_GATE-l78f`).
//!
//! A `SENT` document carries the tax service's own answer: its send was answered with a fiscal
//! number. When the probe of such a document is told one of our OLDER taken documents, the answer
//! is behind: the document stays `SENT`, nothing is escalated, and it is asked about again on the
//! next pass; the start's tip guard told the same does not block the register. Only a check that is not ours — or not one the tax service took from us — still
//! sends the document to manual reconciliation. The offline session's BEGIN under the same answer
//! is in `invariant_fuzzer_reads.rs`.
//!
//! Driven through the real ingress core, write path, boot and convergence tick over a stub tax
//! service that keeps what it took; made-up names.

mod admin_ui_common;
mod common;
mod drain_stop_common;

use drain_stop_common::*;
use prro::services::reconciliation::online_convergence::TickSummary;
use prro::services::reconciliation::RuntimeView;
use sqlx::SqlitePool;

const Z: &str = "Z_REPORT";
const BEHIND: &str = "SENT_PROBE_LAST_CHK_BEHIND";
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
    let g = gateway(Seam::Closed).await;
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "open", NO_GOODS).await;
    issue_online(&g, CASHIER_A, "SELL", "older", CASH_SALE).await;
    g.tax.last_chk_down(true);
    let payload = if command == Z { NO_GOODS } else { CASH_SALE };
    let answer = drive(&g, CASHIER_A, command, "probed", payload).await;
    g.tax.last_chk_down(false);
    let pool = g.app.db();
    assert_eq!(doc_state(pool, "probed").await, "SENT", "{answer:?}");
    assert_eq!(node_mode(pool).await, "ONLINE", "fixture");
    g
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
            vec![(BEHIND.to_string(), "WARNING".to_string())],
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

/// A check whose number is none of ours: manual reconciliation, as ever.
#[tokio::test]
async fn a_check_that_is_not_ours_still_goes_to_manual_reconciliation() {
    for asker in [Asker::Start, Asker::Tick] {
        let g = a_sent_document("SELL").await;
        g.tax
            .show_content_as_latest("DPS-SOMEBODY-ELSE", &[0x5A; 96]);
        let g = asked_by(g, asker).await;
        went_to_manual(g.app.db(), "DPS-SOMEBODY-ELSE", &format!("{asker:?}")).await;
    }
}

/// Constructed by hand: the older document's state (a document with a number the tax service gave
/// rests in none of these but by a ruling or an escalation). Its number is ours and below, but it is
/// not one of our taken documents: manual reconciliation, as ever.
#[tokio::test]
async fn our_older_document_that_is_not_a_taken_one_is_no_proof() {
    for state in ["REJECTED", RMR] {
        for asker in [Asker::Start, Asker::Tick] {
            let g = a_sent_document("SELL").await;
            let pool = g.app.db();
            let (older, lnd) = number_and_lnd(pool, "older").await;
            sqlx::query(
                "UPDATE fiscal_documents SET state = ? WHERE fiscal_number = ? AND lnd = ?",
            )
            .bind(state)
            .bind(FN)
            .bind(lnd)
            .execute(pool)
            .await
            .unwrap();
            assert_eq!(doc_state(pool, "older").await, state, "fixture");
            g.tax.show_as_latest(&older);
            let g = asked_by(g, asker).await;
            went_to_manual(g.app.db(), &older, &format!("{state}, {asker:?}")).await;
        }
    }
}

async fn went_to_manual(pool: &SqlitePool, returned: &str, row: &str) {
    assert_eq!(doc_state(pool, "probed").await, RMR, "{row}");
    let rows = audit_rows(pool, MISMATCH).await;
    assert_eq!(rows.len(), 1, "{row}: {rows:?}");
    assert_eq!(rows[0].1["actual_id_from_dps"], returned, "{row}");
    assert!(audit_rows(pool, BEHIND).await.is_empty(), "{row}");
}
