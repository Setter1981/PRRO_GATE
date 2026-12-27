//! An old Z under a flapping link leaves the open shift alone (bd `PRRO_GATE-d6ix`).
//!
//! A shift document rests `KVT1` (the service went down before its confirmation) and newer
//! documents of ours are the tax service's latest check. Every online-convergence tick asks
//! `lastChk` twice about it: the confirmation ("a newer document of ours is the latest" — held),
//! then the chain proof (the newer check is our delivered tip, so the tax service holds this
//! document too → `ACK`). Two rules pinned here:
//!
//!   * a proof that could not be asked — no answer, or an answer that says nothing — is not a tick
//!     of the bound that sends the shift to manual reconciliation;
//!   * the bound is the CURRENT shift's own: a document of an earlier shift never moves the shift
//!     that is open now.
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

const OPEN: &str = "SHIFT_OPEN";
const Z: &str = "Z_REPORT";
const HELD: &str = "CONVERGE_SUPERSEDED_SHIFT_HELD";
const BOUND: &str = "CONVERGE_SUPERSEDED_SHIFT_BOUND_ESCALATE_MANUAL";
const BOUND_CAS: &str = "CONVERGE_SUPERSEDED_SHIFT_BOUND_CAS";
/// The bound (`SUPERSEDED_SHIFT_HOLD_TICKS`), and more ticks than it takes.
const BOUND_TICKS: usize = 5;
const TICKS: usize = 7;

// ─── drivers ─────────────────────────────────────────────────────────────────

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

/// Issue the online shift document `command`; the tax service takes it, its confirmation does not
/// come back and the service goes down. The start finds the document as the latest check: it rests
/// `KVT1`.
async fn rests_at_kvt1(g: Gateway, command: &str, idem: &str) -> Gateway {
    g.tax.last_chk_down(true);
    let answer = drive(&g, CASHIER_A, command, idem, NO_GOODS).await;
    assert_eq!(
        doc_state(g.app.db(), idem).await,
        "SENT",
        "fixture: {answer:?}"
    );
    g.tax.last_chk_down(false);
    let g = g.restart().await;
    assert_eq!(doc_state(g.app.db(), idem).await, "KVT1", "fixture");
    g
}

/// The current shift's own document `KVT1`, held behind two newer sales of the shift. The shift's
/// open is driven all the way (the online shift document that newer documents of the SAME shift
/// overtake). `own` = `Z_REPORT`: the same row re-typed by hand — after an online Z the next
/// document is the next shift's open, so a superseded Z of the current shift cannot be driven.
async fn own_document_held(own: &str) -> Gateway {
    let g = gateway(Seam::Closed).await;
    let g = rests_at_kvt1(g, OPEN, "own").await;
    issue_online(&g, CASHIER_A, "SELL", "sell-1", CASH_SALE).await;
    issue_online(&g, CASHIER_A, "SELL", "sell-2", CASH_SALE).await;
    let pool = g.app.db();
    if own != OPEN {
        let retyped = sqlx::query(
            "UPDATE fiscal_documents SET doc_type = ? WHERE fiscal_number = ? AND lnd = 1",
        )
        .bind(own)
        .bind(FN)
        .execute(pool)
        .await
        .unwrap();
        assert_eq!(retyped.rows_affected(), 1, "fixture");
    }
    assert_eq!(doc_state(pool, "own").await, "KVT1", "fixture");
    assert_eq!(projection(pool).await.0, "OPENED", "fixture");
    assert_eq!(shift_of(pool, "own").await, Some(current(pool).await));
    g
}

/// The defect's ledger, all of it driven: a day whose Z rests `KVT1`, the next shift open with a
/// sale.
async fn old_z_under_the_next_shift() -> Gateway {
    let g = gateway(Seam::Closed).await;
    issue_online(&g, CASHIER_A, OPEN, "day-open", NO_GOODS).await;
    issue_online(&g, CASHIER_A, "SELL", "day-sell", CASH_SALE).await;
    let g = rests_at_kvt1(g, Z, "old-z").await;
    issue_online(&g, CASHIER_A, OPEN, "next-open", NO_GOODS).await;
    issue_online(&g, CASHIER_A, "SELL", "next-sell", CASH_SALE).await;
    let pool = g.app.db();
    assert_eq!(doc_state(pool, "old-z").await, "KVT1", "fixture");
    assert_eq!(projection(pool).await.0, "OPENED", "fixture");
    let old = shift_of(pool, "old-z").await.expect("the old Z's shift");
    assert_ne!(old, current(pool).await, "fixture: an earlier shift's Z");
    assert_eq!(
        row_state(pool, old).await,
        "CLOSED",
        "the shift of an online Z closes when the tax service accepts it"
    );
    g
}

async fn shift_of(pool: &SqlitePool, idem: &str) -> Option<prro::db::models::ids::ShiftId> {
    let id: Option<Vec<u8>> = sqlx::query_scalar(
        "SELECT fd.shift_id FROM fiscal_documents fd \
         JOIN ingress_inbox i ON i.request_id = fd.request_id \
         WHERE i.idempotency_key = ? AND fd.fiscal_number = ?",
    )
    .bind(idem)
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap();
    id.map(shift_id)
}

/// How many of `rows` are of `event`.
fn count(rows: &[(String, String)], event: &str) -> usize {
    rows.iter().filter(|(e, _)| e == event).count()
}

/// `TICKS` ticks, each prepared by `before`, that must change nothing: the document is held and
/// counted, both questions are asked, and the ONLY rows written are the confirmation's own
/// `TIP_SUPERSEDED` warnings — no marker, nothing critical; the ledger (node, documents, shifts)
/// is what it was.
async fn ticks_change_nothing(g: &Gateway, row: &str, before: impl Fn(&TaxService)) {
    let pool = g.app.db();
    let (was, mark, asked) = (
        ledger(pool).await,
        audit_mark(pool).await,
        g.tax.last_chks(),
    );
    for n in 1..=TICKS {
        before(&g.tax);
        let summary = tick_online(g).await;
        assert_eq!(summary.superseded_held_kvt1, 1, "{row}, tick {n}: held");
        assert_eq!(summary.errors, 0, "{row}, tick {n}: {summary:?}");
        assert_eq!(
            summary.superseded_shift_bound_escalated, 0,
            "{row}, tick {n}: the shift escalated"
        );
    }
    assert_eq!(
        g.tax.last_chks(),
        asked + 2 * TICKS,
        "{row}: the confirmation and the proof, every tick"
    );
    let warning = ("TIP_SUPERSEDED".to_string(), "WARNING".to_string());
    assert_eq!(
        audit_since(pool, mark).await,
        vec![warning; TICKS],
        "{row}: the rows written"
    );
    assert_eq!(ledger(pool).await, was, "{row}: the ledger");
}

/// The link works: the next tick proves the document held and completes it, nothing sent.
async fn the_proof_completes_it(g: &Gateway, idem: &str) {
    let pool = g.app.db();
    let (sends, shift) = (g.tax.sends(), projection(pool).await);
    let summary = tick_online(g).await;
    assert_eq!(summary.acked_held_by_newer_chain_check, 1, "{summary:?}");
    assert_eq!(summary.superseded_held_kvt1, 0, "completed, not held");
    assert_eq!(doc_state(pool, idem).await, "ACK");
    assert_eq!(projection(pool).await, shift, "the shift is where it was");
    assert_eq!(node_mode(pool).await, "ONLINE");
    assert_eq!(g.tax.sends(), sends, "nothing sent");
}

// ─── F1. a proof that could not be asked is not a tick ─────────────────────────

/// Constructed by hand: the `Z_REPORT` pass only — the driven shift open re-typed. The current
/// shift's own document, the link gone at the second `lastChk` of every tick: nothing counted, the
/// shift where it was; then the link works and the proof completes the document.
#[tokio::test]
async fn t1_a_proof_that_got_no_answer_is_not_a_tick() {
    for own in [Z, OPEN] {
        let g = own_document_held(own).await;
        ticks_change_nothing(&g, own, |tax| tax.last_chk_down_after(Some(1))).await;
        g.tax.last_chk_down_after(None);
        the_proof_completes_it(&g, "own").await;
        if own == OPEN {
            prro::db::invariant_scan::assert_clean(g.app.db()).await;
        }
    }
}

/// Nothing constructed by hand. The same over every answer that says nothing about what the tax
/// service holds: an error status of the call, `-3`, `-4`, a body that does not decode, a check
/// that cannot be opened.
#[tokio::test]
async fn t2_an_answer_that_says_nothing_is_not_a_tick() {
    let g = own_document_held(OPEN).await;
    for how in SAYS_NOTHING {
        ticks_change_nothing(&g, &format!("{how:?}"), |tax| {
            tax.answer_last_chk_in(1, how)
        })
        .await;
    }
    the_proof_completes_it(&g, "own").await;
    prro::db::invariant_scan::assert_clean(g.app.db()).await;
}

/// Nothing constructed by hand. "No document of this register", in either shape, is an answer that
/// is late (rule G4 of the one reading): however many ticks bring it, it never walks the shift to
/// manual reconciliation.
#[tokio::test]
async fn t2b_an_empty_answer_is_not_a_tick() {
    let g = own_document_held(OPEN).await;
    for how in NO_DOCUMENT {
        ticks_change_nothing(&g, &format!("{how:?}"), |tax| {
            tax.answer_last_chk_in(1, how)
        })
        .await;
    }
    the_proof_completes_it(&g, "own").await;
    prro::db::invariant_scan::assert_clean(g.app.db()).await;
}

/// Nothing constructed by hand. The proof's question answered with what stood before the document
/// (rule G6) or with an older document of ours (rule G7): behind, not a tick.
#[tokio::test]
async fn t2c_an_older_document_in_the_answer_is_not_a_tick() {
    let g = gateway(Seam::Closed).await;
    issue_online(&g, CASHIER_A, OPEN, "day-open", NO_GOODS).await;
    issue_online(&g, CASHIER_A, "SELL", "day-sell", CASH_SALE).await;
    issue_online(&g, CASHIER_A, Z, "day-z", NO_GOODS).await;
    let g = rests_at_kvt1(g, OPEN, "own").await;
    issue_online(&g, CASHIER_A, "SELL", "sell-1", CASH_SALE).await;
    let pool = g.app.db();
    assert_eq!(shift_of(pool, "own").await, Some(current(pool).await));
    for (idem, number) in [("day-z", "DPS-SFN-2"), ("day-sell", "DPS-SFN-1")] {
        assert_eq!(
            server_number(pool, idem).await.as_deref(),
            Some(number),
            "fixture"
        );
        ticks_change_nothing(&g, idem, |tax| {
            tax.answer_last_chk_in(1, LastChkReply::Held(number))
        })
        .await;
    }
    the_proof_completes_it(&g, "own").await;
    prro::db::invariant_scan::assert_clean(pool).await;
}

/// The proof's question answered with a code request of ours whose answer was lost, and which does not
/// prove the document (our delivered tip has moved past what it was built on): the request is settled
/// by its own rule, so this is not a tick either. Constructed by hand: what moved the tip, the trace
/// of a granted code request (its witness and the seed).
#[tokio::test]
async fn t2d_a_code_request_of_ours_in_the_answer_is_not_a_tick() {
    use prro::services::offline_sync::offline_code_replenish as codes;
    let g = own_document_held(OPEN).await;
    let pool = g.app.db();
    let newest = server_number(pool, "sell-2").await.expect("its number");
    g.tax.last_chk_down(true);
    let asked = codes::OfflineCodeReplenishService::replenish_signed_by(
        &g.app,
        g.tax.as_ref(),
        &signing_ctx_for(CASHIER_A),
        FN,
        "12345678",
        1,
        10,
        codes::RequestedBy::Operator,
    )
    .await;
    assert!(asked.is_err(), "fixture: the answer is lost: {asked:?}");
    g.tax.last_chk_down(false);
    let granted = [0x5A_u8; 32];
    sqlx::query(
        "INSERT INTO chain_seed_transitions (fiscal_number, lnd_at_write, new_seed, source) \
         SELECT fiscal_number, next_lnd, ?, 'T112' FROM node_state WHERE fiscal_number = ?",
    )
    .bind(&granted[..])
    .bind(FN)
    .execute(pool)
    .await
    .unwrap();
    prro::db::repositories::node_state::seed_prevhash(pool, FN, &granted)
        .await
        .unwrap();
    let lost = codes::outstanding_ambiguity(pool, FN).await.unwrap();
    assert!(lost.is_some(), "fixture: not settled");
    ticks_change_nothing(&g, "the code request", |tax| {
        tax.show_as_latest(&newest);
        tax.answer_last_chk_in(1, LastChkReply::TheCodeRequest);
    })
    .await;
    prro::db::invariant_scan::assert_clean(pool).await;
}

/// Constructed by hand: the `Z_REPORT` passes only — the driven shift open re-typed. Control: an
/// answer that can be read and is not the proof (a `lastChk` lagging at an earlier newer sale; a
/// refusal that speaks about the request) still counts — the fifth tick sends the current shift to
/// manual reconciliation, once.
#[tokio::test]
async fn t3_a_readable_answer_that_is_not_the_proof_still_counts() {
    for own in [Z, OPEN] {
        for lagging in [true, false] {
            let row = format!("{own}, lagging {lagging}");
            let g = own_document_held(own).await;
            let pool = g.app.db();
            if lagging {
                let earlier = server_number(pool, "sell-1").await.expect("its number");
                g.tax.show_as_latest(&earlier);
            }
            let (was, mark) = (ledger(pool).await, audit_mark(pool).await);
            let shift = current(pool).await;
            for n in 1..=BOUND_TICKS {
                assert_eq!(ledger(pool).await, was, "{row}: before tick {n}");
                if !lagging {
                    g.tax.answer_last_chk_in(1, LastChkReply::Coded(-5));
                }
                let summary = tick_online(&g).await;
                assert_eq!(summary.superseded_held_kvt1, 1, "{row}, tick {n}");
                assert_eq!(
                    summary.superseded_shift_bound_escalated,
                    usize::from(n == BOUND_TICKS),
                    "{row}, tick {n}"
                );
                assert_eq!(
                    count(&audit_since(pool, mark).await, HELD),
                    n,
                    "{row}, tick {n}: one marker a tick"
                );
            }
            assert_eq!(row_state(pool, shift).await, RMR, "{row}");
            assert_eq!(projection(pool).await, (RMR.to_string(), Some(shift)));
            assert_eq!(doc_state(pool, "own").await, "KVT1", "{row}: untouched");
            // Past the bound the register is a person's: no tick writes anything more.
            for _ in BOUND_TICKS..TICKS {
                tick_online(&g).await;
            }
            let written = audit_since(pool, mark).await;
            assert_eq!(count(&written, HELD), BOUND_TICKS, "{row}: {written:?}");
            let critical: Vec<&str> = written
                .iter()
                .filter(|(_, severity)| severity == "CRITICAL")
                .map(|(event, _)| event.as_str())
                .collect();
            assert_eq!(critical, vec![BOUND_CAS, BOUND], "{row}: once");
            assert_eq!(audit_rows(pool, BOUND).await[0].1["held_ticks"], 5);
        }
    }
}

// ─── F2. the bound is the current shift's own ──────────────────────────────────

/// Nothing constructed by hand. The defect's ledger under a `lastChk` that can be read and does
/// not prove the old Z (it lags at the next shift's open): the open shift is not the old Z's, so
/// nothing counts and nothing moves.
#[tokio::test]
async fn t4_an_earlier_shifts_z_leaves_the_open_shift_alone() {
    let g = old_z_under_the_next_shift().await;
    let pool = g.app.db();
    let opened = server_number(pool, "next-open").await.expect("its number");
    g.tax.show_as_latest(&opened);
    ticks_change_nothing(&g, "lagging", |_| {}).await;
    assert_eq!(projection(pool).await.0, "OPENED");
    assert_eq!(node_mode(pool).await, "ONLINE");
    assert_eq!(doc_state(pool, "old-z").await, "KVT1");
    prro::db::invariant_scan::assert_clean(pool).await;
}

/// Nothing constructed by hand. The defect as the fuzzer found it: the link drops at the second
/// `lastChk` about the old Z, tick after tick; then it works and the old Z completes.
#[tokio::test]
async fn t5_the_defects_case() {
    let g = old_z_under_the_next_shift().await;
    ticks_change_nothing(&g, "flapping", |tax| tax.last_chk_down_after(Some(1))).await;
    g.tax.last_chk_down_after(None);
    the_proof_completes_it(&g, "old-z").await;
    // The open shift trades on and closes.
    issue_online(&g, CASHIER_A, "SELL", "after-sell", CASH_SALE).await;
    issue_online(&g, CASHIER_A, Z, "after-z", NO_GOODS).await;
    prro::db::invariant_scan::assert_clean(g.app.db()).await;
}

/// Constructed by hand: the shift taken off the document, off the register's projection, or off
/// both. With nothing to compare the document is not the current shift's: nothing is written.
#[tokio::test]
async fn t6_a_document_or_a_register_without_a_shift_counts_nothing() {
    for (document, register) in [(true, false), (false, true), (true, true)] {
        let g = own_document_held(OPEN).await;
        let pool = g.app.db();
        let earlier = server_number(pool, "sell-1").await.expect("its number");
        g.tax.show_as_latest(&earlier);
        if document {
            sqlx::query(
                "UPDATE fiscal_documents SET shift_id = NULL WHERE fiscal_number = ? AND lnd = 1",
            )
            .bind(FN)
            .execute(pool)
            .await
            .unwrap();
        }
        if register {
            sqlx::query("UPDATE node_state SET current_shift_id = NULL WHERE fiscal_number = ?")
                .bind(FN)
                .execute(pool)
                .await
                .unwrap();
        }
        let row = format!("document without: {document}, register without: {register}");
        ticks_change_nothing(&g, &row, |_| {}).await;
    }
}
