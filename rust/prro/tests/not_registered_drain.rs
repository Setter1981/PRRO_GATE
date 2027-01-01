//! A document of the drain answered `-13` "this register is not registered" (bd `PRRO_GATE-6ax5`):
//! the answer is about the register, not about the document. The document waits as after a lost
//! answer, the drain is interrupted — `OFFLINE`, the same session `OPEN`, no stop, no manual
//! reconciliation — and once the tax service says "registered" the held resolver settles it by
//! `lastChk`. `-14` (a key matter) and every other code are as before: `tests/register_not_registered.rs`.

mod admin_ui_common;
mod common;
mod drain_stop_common;
mod not_registered_common;

use drain_stop_common::*;
use not_registered_common::*;
use prro::db::invariant_scan::{scan, Violation};
use prro::operator_actions::ActionRequest;
use prro::runtime::supervisor::{drain_tick_for_testing, probe_tick_for_testing};
use sqlx::SqlitePool;

/// `(doc_type, offline number)` of every document whose delivery's end is not known.
async fn held(pool: &SqlitePool) -> Vec<(String, String)> {
    sqlx::query_as(
        "SELECT doc_type, COALESCE(offline_dps_code, '') FROM fiscal_documents \
         WHERE state = 'SENDING'",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

/// The stored signed bytes of the document with this offline number.
async fn signed_bytes(pool: &SqlitePool, number: &str) -> Vec<u8> {
    sqlx::query_scalar(
        "SELECT df.content FROM document_files df \
         JOIN fiscal_documents fd ON fd.document_id = df.document_id \
         WHERE fd.offline_dps_code = ? AND df.kind = 'SIGNED_XML'",
    )
    .bind(number)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// A shift opened online, two offline sales, and the drain's send number `at` (0 — the session's
/// BEGIN, 1 and 2 — the sales, 3 — the END) answered `-13`, from the probe that brings the register
/// back.
async fn answered_13(at: usize) -> Stand {
    let s = register().await;
    go_offline(&s.g, 20).await;
    issue(&s.g, CASHIER_A, "SELL", "off-1", CASH_SALE).await;
    issue(&s.g, CASHIER_A, "SELL", "off-2", CASH_SALE).await;
    s.g.tax.reject_send_with(at, -13);
    s.answers(Info::Code(-13));
    let fns = [FN.to_string()];
    probe_tick_for_testing(&s.g.app, &s.g.registry, &fns).await;
    drain_tick_for_testing(&s.g.app, &s.g.registry, &fns).await;
    s.clean().await;
    s
}

async fn shift_states(s: &Stand) -> (String, Vec<String>) {
    let rows = shift_rows(s.pool()).await;
    let states = rows.into_iter().map(|(_, state)| state).collect();
    (projection(s.pool()).await.0, states)
}

/// End to end: the first document of the drain, or a sale in the middle of it, answered `-13`. The
/// register sells on in the SAME session and takes its Z over the held document. After "registered":
/// the tax service's latest check is the document's predecessor — the same bytes go once more; or it
/// is the document itself — accepted with nothing sent. The rest is delivered, the session closes.
#[tokio::test]
async fn a_document_answered_13_waits_and_is_settled_after_registered() {
    for (at, taken) in [(0, false), (0, true), (2, false), (2, true)] {
        let case = format!("send {at}, the tax service holds it: {taken}");
        let mut s = answered_13(at).await;
        let pool = s.pool().clone();
        let waiting = held(&pool).await;
        assert_eq!(waiting.len(), 1, "{case}: {waiting:?}");
        let (doc_type, number) = waiting[0].clone();
        let expected = if at == 0 {
            "OFFLINE_SESSION_BEGIN"
        } else {
            "SELL"
        };
        assert_eq!(doc_type, expected, "{case}");
        assert_eq!(s.mode().await, "OFFLINE", "{case}");
        assert_eq!(session_states(&pool).await, ["OPEN"], "{case}");
        let opened = "OPENED".to_string();
        let untouched = (opened.clone(), vec![opened]);
        assert_eq!(shift_states(&s).await, untouched, "{case}");
        for never in ["HELD_NEEDS_A_PERSON", HALTED] {
            assert!(audit_rows(&pool, never).await.is_empty(), "{case}: {never}");
        }
        let interrupted = audit_rows(&pool, "OFFLINE_DRAIN_INTERRUPTED").await;
        assert_eq!(interrupted.len(), 1, "{case}: {interrupted:?}");

        // The wish of a check was filed; the loop's next look asks out of turn.
        assert_eq!(s.sell("off-3").await, told(200, "OFFLINE_LOCAL_ACK"));
        s.asks_after(30).await;
        assert!(s.shows_the_reason().await, "{case}");
        assert_eq!(s.sell("off-4").await, told(200, "OFFLINE_LOCAL_ACK"));
        issue(&s.g, CASHIER_A, "Z_REPORT", "z", NO_GOODS).await;
        s.clean().await;
        let over = audit_rows(&pool, "Z_OVER_UNCONFIRMED_DOCUMENT").await;
        // The BEGIN is no receipt: the Z does not count it.
        assert_eq!(over.len(), usize::from(at != 0), "{case}: {over:?}");
        if let Some((_, row)) = over.first() {
            assert!(row.to_string().contains("HELD_OFFLINE"), "{row}");
        }
        assert_eq!(session_states(&pool).await, ["OPEN"], "the same session");

        // Under the suspicion nothing is sent, the document rests.
        let sends = s.g.tax.sends();
        s.minutes(4).await;
        assert_eq!(s.g.tax.sends(), sends, "{case}");
        assert_eq!(held(&pool).await, waiting, "{case}");
        assert_eq!(s.mode().await, "OFFLINE", "{case}");

        let bytes = signed_bytes(&pool, &number).await;
        if taken {
            s.g.tax.hold(&number, &bytes);
        }
        s.confirmed().await;
        s.minutes(6).await;
        s.works_online_again().await;
        let sent = s.g.tax.sent_with(&number);
        assert_eq!(sent.len(), if taken { 1 } else { 2 }, "{case}");
        assert!(sent.iter().all(|e| e.check_sign == bytes), "{case}");
        for idem in ["off-1", "off-2", "off-3", "off-4", "z"] {
            assert_eq!(doc_state(&pool, idem).await, "ACK", "{case}: {idem}");
        }
        assert_eq!(shift_states(&s).await.1, ["CLOSED"], "{case}");
        assert_eq!(s.sell("late").await, told(422, "NO_OPEN_SHIFT"));
        issue_online(&s.g, CASHIER_A, "SHIFT_OPEN", "open-2", NO_GOODS).await;
        s.clean().await;
    }
}

/// A `-13` that the registration check does not repeat (the fault has passed in between): no
/// suspicion, and the document is settled by the ordinary way.
#[tokio::test]
async fn a_13_that_has_passed_needs_nothing() {
    let mut s = answered_13(2).await;
    s.answers(Info::Holds);
    s.asks_after(30).await;
    assert!(!s.shows_the_reason().await);
    s.minutes(4).await;
    s.works_online_again().await;
}

/// The resend itself is answered `-13` (the fault came back): still no word about the document. It
/// waits again, the register goes on selling offline, and the next "registered" settles it.
#[tokio::test]
async fn a_resend_answered_13_waits_again() {
    let mut s = answered_13(2).await;
    let pool = s.pool().clone();
    s.asks_after(30).await;
    s.confirmed().await;
    s.g.tax.reject_send_with(0, -13);
    let sends = s.g.tax.sends();
    s.answers(Info::Code(-13));
    s.minutes(1).await;
    assert_eq!(s.g.tax.sends(), sends + 1, "the resend");
    assert_eq!(held(&pool).await.len(), 1);
    assert!(audit_rows(&pool, "HELD_NEEDS_A_PERSON").await.is_empty());
    s.asks_after(30).await;
    assert!(s.shows_the_reason().await);
    s.minutes(2).await;
    assert_eq!(s.g.tax.sends(), sends + 1);
    assert_eq!(shift_states(&s).await.1, ["OPENED"]);

    s.confirmed().await;
    s.minutes(5).await;
    s.works_online_again().await;
}

/// What the resend's code decides, everything else the same: after `-13` the document still waits for
/// the tax service — under the suspicion the register sells offline over it, and after "registered" it
/// is sent again by itself; after `-14` (a key matter, an answer about the document) it is a person's:
/// the register stays stopped and sells nothing.
#[tokio::test]
async fn a_resend_answered_13_is_no_verdict_for_a_person_and_14_is() {
    for (code, mode, sale, verdict) in [
        (-13, "OFFLINE", 200, "Unanswered"),
        (-14, "STOP_MODE", 503, "Refused"),
    ] {
        let mut s = answered_13(2).await;
        let pool = s.pool().clone();
        let number = held(&pool).await[0].1.clone();
        s.asks_after(30).await;
        s.confirmed().await;
        s.g.tax.reject_send_with(0, code);
        let sends = s.g.tax.sends();
        s.minutes(1).await;
        assert_eq!(s.g.tax.sends(), sends + 1, "{code}: the resend");
        assert_eq!(held(&pool).await.len(), 1, "{code}");

        s.suspected().await;
        s.minutes(1).await;
        assert_eq!(s.mode().await, mode, "{code}: under the suspicion");
        let told = s.sell("off-3").await;
        assert_eq!(told.0, sale, "{code}: {told:?}");
        assert_eq!(s.g.tax.sends(), sends + 1, "{code}: nothing is sent");
        let results = audit_rows(&pool, "HELD_RESEND_RESULT").await;
        assert_eq!(results.len(), 1, "{code}: {results:?}");
        assert_eq!(results[0].1["verdict"], verdict, "{code}");
        assert_eq!(results[0].1["code"], code);
        s.clean().await;

        if code == -13 {
            s.confirmed().await;
            s.minutes(5).await;
            assert_eq!(s.g.tax.sent_with(&number).len(), 3, "sent again by itself");
            assert_eq!(doc_state(&pool, "off-3").await, "ACK");
            s.works_online_again().await;
        }
    }
}

/// A person's «Передати ще раз» on such a document: refused by name while the suspicion stands,
/// carried out after it.
#[tokio::test]
async fn a_person_may_send_it_again_after_registered() {
    let mut s = answered_13(2).await;
    s.asks_after(30).await;
    let send_again = || ActionRequest::RetryDelivery {
        fiscal_number: FN.into(),
    };
    let refused = s.press(send_again()).await;
    assert_eq!(refused.exit_code, 75, "{refused:?}");
    assert!(words(&refused).contains(REASON), "{refused:?}");
    s.confirmed().await;
    let_the_window_pass(s.pool()).await;
    let done = s.press(send_again()).await;
    assert_eq!(done.exit_code, 0, "{done:?}");
    assert_eq!(doc_state(s.pool(), "off-2").await, "SENT");
    s.minutes(3).await;
    s.works_online_again().await;
}

/// The session's END answered `-13` is held too, never `REJECTED` and never a person's: after
/// "registered" the same END closes the session, resent or found taken.
#[tokio::test]
async fn an_end_answered_13_closes_the_session_after_registered() {
    for taken in [false, true] {
        let mut s = answered_13(3).await;
        let pool = s.pool().clone();
        let waiting = held(&pool).await;
        assert_eq!(waiting.len(), 1, "{waiting:?}");
        assert_eq!(waiting[0].0, "OFFLINE_SESSION_END");
        assert_eq!(shift_states(&s).await.1, ["OPENED"]);
        s.asks_after(30).await;
        assert!(s.shows_the_reason().await);
        let sends = s.g.tax.sends();
        s.minutes(3).await;
        assert_eq!(s.g.tax.sends(), sends, "under the suspicion");
        assert_eq!(held(&pool).await, waiting);
        assert!(audit_rows(&pool, "HELD_NEEDS_A_PERSON").await.is_empty());

        // The END goes with no offline number of its own: it is told by its bytes.
        let bytes: Vec<u8> = sqlx::query_scalar(
            "SELECT df.content FROM document_files df \
             JOIN fiscal_documents fd ON fd.document_id = df.document_id \
             WHERE fd.doc_type = 'OFFLINE_SESSION_END' AND df.kind = 'SIGNED_XML'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let sent = |s: &Stand| {
            let envelopes = s.g.tax.envelopes.lock().unwrap();
            envelopes.iter().filter(|e| e.check_sign == bytes).count()
        };
        assert_eq!(sent(&s), 1);
        if taken {
            s.g.tax.hold("DPS-SFN-END", &bytes);
        }
        s.confirmed().await;
        s.minutes(4).await;
        s.works_online_again().await;
        let ends = "SELECT COUNT(*) FROM fiscal_documents WHERE doc_type = 'OFFLINE_SESSION_END'";
        assert_eq!(s.count(ends).await, 1, "no other END");
        assert_eq!(sent(&s), if taken { 1 } else { 2 });
    }
}

/// A person's «Передати ще раз» on the session's END answered `-13`: the END is issued online, and
/// for no other online document this class is sent again — the held END is, whatever its class. The
/// same bytes go once more and the session closes.
#[tokio::test]
async fn a_person_may_send_an_end_answered_13_again_after_registered() {
    let mut s = answered_13(3).await;
    let pool = s.pool().clone();
    s.asks_after(30).await;
    s.confirmed().await;
    let waiting = held(&pool).await;
    assert_eq!(waiting.len(), 1, "fixture: {waiting:?}");
    assert_eq!(waiting[0].0, "OFFLINE_SESSION_END", "fixture");
    let class: Option<String> = sqlx::query_scalar(
        "SELECT routing_class FROM delivery_reservation \
         WHERE fiscal_number = ? AND apply_state = 'PENDING_APPLY'",
    )
    .bind(FN)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(class.as_deref(), Some("FnConfigError"), "fixture");
    let_the_window_pass(&pool).await;
    let first = s.g.tax.envelopes.lock().unwrap().last().unwrap().clone();
    let sends = s.g.tax.sends();

    let done = s
        .press(ActionRequest::RetryDelivery {
            fiscal_number: FN.into(),
        })
        .await;
    assert_eq!(done.exit_code, 0, "the held END goes: {done:?}");
    assert!(words(&done).contains("sent=wire_attempt_2"), "{done:?}");
    assert_eq!(s.g.tax.sends(), sends + 1, "sent once");
    let again = s.g.tax.envelopes.lock().unwrap().last().unwrap().clone();
    assert_eq!(again.check_sign, first.check_sign, "the same bytes");

    s.minutes(3).await;
    s.works_online_again().await;
    let ends = "SELECT COUNT(*) FROM fiscal_documents WHERE doc_type = 'OFFLINE_SESSION_END'";
    assert_eq!(s.count(ends).await, 1, "no other END");
}

// ─── the ledger's oracle ──────────────────────────────────────────────────────

async fn stuck(pool: &SqlitePool) -> bool {
    let found = scan(pool).await.unwrap();
    found
        .iter()
        .any(|v| matches!(v, Violation::StuckSending { .. }))
}

/// The oracle's clause is exact, both ways: the held document answered `-13` is clean under
/// `OFFLINE`, and stuck under every mode it was stuck in before; one refused with another code is
/// stuck under `OFFLINE`, everything else of it put as for `-13`.
#[tokio::test]
async fn the_oracle_takes_only_13_and_only_offline() {
    let s = answered_13(2).await;
    let pool = s.pool();
    assert!(!stuck(pool).await);
    for (mode, is_stuck) in [
        ("ONLINE", true),
        ("GOING_ONLINE", true),
        ("GOING_OFFLINE", true),
        ("CRYPTO_DEGRADED", true),
        ("STOP_MODE", false),
        ("BLOCKED", false),
        ("OFFLINE", false),
    ] {
        s.put_in_mode(mode).await;
        assert_eq!(stuck(pool).await, is_stuck, "{mode}");
    }

    // Not a document issued offline.
    let number: i64 = sqlx::query_scalar(
        "SELECT offline_fiscal_no FROM fiscal_documents WHERE state = 'SENDING'",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    s.sql("UPDATE fiscal_documents SET offline_fiscal_no = NULL WHERE state = 'SENDING'")
        .await;
    assert!(stuck(pool).await, "an online document answered -13");
    s.sql(&format!(
        "UPDATE fiscal_documents SET offline_fiscal_no = {number} WHERE state = 'SENDING'"
    ))
    .await;
    assert!(!stuck(pool).await);
    // Its session not open.
    s.sql("UPDATE offline_sessions SET state = 'DRAINING'")
        .await;
    assert!(stuck(pool).await, "its session not OPEN");
    s.sql("UPDATE offline_sessions SET state = 'OPEN'").await;
    assert!(!stuck(pool).await);

    for code in [-14, -5] {
        let s = register().await;
        go_offline(&s.g, 20).await;
        issue(&s.g, CASHIER_A, "SELL", "off-1", CASH_SALE).await;
        issue(&s.g, CASHIER_A, "SELL", "off-2", CASH_SALE).await;
        link_back(&s.g).await;
        s.g.tax.reject_send_with(2, code);
        stop(&s.g).await;
        let pool = s.pool();
        assert!(!stuck(pool).await, "{code}: stopped, as before");
        s.put_in_mode("OFFLINE").await;
        s.sql("UPDATE offline_sessions SET state = 'OPEN'").await;
        s.sql("UPDATE shifts SET state = 'OPENED'").await;
        s.sql("UPDATE node_state SET shift_state = 'OPENED'").await;
        assert!(stuck(pool).await, "{code}: no register sells over it");
    }
}
