//! An ONLINE shift open or Z report whose answer was lost is settled by the gateway itself, under
//! exactly the rules it applies to a sale: `lastChk` shows the document → accepted with the tax
//! service's id, the shift moves on, the register works; `lastChk` shows its predecessor (for a new
//! register's first document — nothing at all) → the same stored bytes are sent again; anything
//! else → the hold stays. Driven through the real ingress core, write path, held resolver, boot
//! and «Передати ще раз» over a stub tax service that keeps what it took; made-up names. The
//! oracle is clean at the end of every scenario that returns to work.

mod admin_ui_common;
mod common;
mod drain_stop_common;
mod operator_actions_common;

use std::panic::AssertUnwindSafe;

use drain_stop_common::*;
use futures::FutureExt;
use prro::db::models::ids::ShiftId;
use prro::db::repositories::delivery_reservation::OperatorResolution;
use prro::operator_actions::{self, ActionReport, ActionRequest, Entry};
use prro::services::reconciliation::held_resolution::{
    HeldOutcome, HeldResolution, KeepReason, HELD_AUTO_RESOLVED_EVENT, HELD_RESOLVER_ACTOR,
};
use prro::services::reconciliation::RuntimeView;
use sqlx::SqlitePool;

const OPEN: &str = "SHIFT_OPEN";
const Z: &str = "Z_REPORT";

/// What became of the request whose answer never came.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fate {
    /// The tax service took the document.
    Taken,
    /// The request was lost on its way: the tax service does not hold the document.
    NotTaken,
}

/// Where the service goes down and starts again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Restart {
    Never,
    /// Inside the first send's call.
    InsideTheSend,
    /// While the hold rests, before anything settled it.
    WhileHeld,
    /// Inside the resend's call, the tax service having taken it (a document it did not hold only).
    InsideTheResend,
}

// ─── drivers ─────────────────────────────────────────────────────────────────

/// One pass of the automatic held resolver, as the service's held-probe loop runs it.
async fn resolver_pass(g: &Gateway) -> HeldResolution {
    let ctx = signing_ctx_for(CASHIER_A);
    let sign = fn_sign();
    let view = RuntimeView {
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
    resolution
}

/// One press of «Передати ще раз» through the service's runner.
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

/// The shift state an unsettled `command` leaves the register in.
fn mid_transition(command: &str) -> &'static str {
    match command {
        OPEN => "OPENING",
        Z => "CLOSING",
        other => unreachable!("{other}"),
    }
}

/// The hold as it rests: the document `SENDING`, the register stopped, the shift between its states.
async fn assert_held(g: &Gateway, command: &str, idem: &str) {
    let pool = g.app.db();
    assert_eq!(doc_state(pool, idem).await, "SENDING", "{idem} held");
    assert_eq!(node_mode(pool).await, "STOP_MODE", "{idem} held");
    let (state, shift) = projection(pool).await;
    assert_eq!(state, mid_transition(command), "{idem} held");
    let shift = shift.expect("the shift of the held document");
    assert_eq!(row_state(pool, shift).await, mid_transition(command));
}

/// Issue `command` and lose its answer (`fate`), the service going down where `restart` says:
/// the document is held, and neither the loss nor a start sent anything more.
async fn issue_and_lose(
    g: Gateway,
    command: &str,
    idem: &str,
    fate: Fate,
    restart: Restart,
) -> Gateway {
    let sends = g.tax.sends();
    let g = if restart == Restart::InsideTheSend {
        g.tax.die_in_send(0, fate == Fate::Taken);
        let died = AssertUnwindSafe(drive(&g, CASHIER_A, command, idem, NO_GOODS))
            .catch_unwind()
            .await;
        assert!(died.is_err(), "the service went down inside the call");
        g.restart().await
    } else {
        match fate {
            Fate::Taken => g.tax.lose_answer_in(0),
            Fate::NotTaken => g.tax.drop_send_in(0),
        }
        let answer = drive(&g, CASHIER_A, command, idem, NO_GOODS).await;
        assert_eq!(answer.status, 202, "in progress: {answer:?}");
        if restart == Restart::WhileHeld {
            g.restart().await
        } else {
            g
        }
    };
    assert_eq!(g.tax.sends(), sends + 1, "a start sends nothing");
    assert_held(&g, command, idem).await;
    g
}

/// The resolver settles the hold: a document the tax service took is accepted from `lastChk` with
/// nothing sent; one it did not get goes once more, the same bytes, and is accepted from the
/// answer. Returns the tax service's id.
async fn settle(g: Gateway, idem: &str, fate: Fate, restart: Restart) -> (Gateway, String) {
    let mut g = g;
    let sends = g.tax.sends();
    if fate == Fate::NotTaken {
        let_the_window_pass(g.app.db()).await;
    }
    let mut proof = match fate {
        Fate::Taken => "last_chk",
        Fate::NotTaken => "resend_answer",
    };
    if restart == Restart::InsideTheResend {
        assert_eq!(fate, Fate::NotTaken, "only such a document is sent again");
        g.tax.die_in_send(0, true);
        let died = AssertUnwindSafe(resolver_pass(&g)).catch_unwind().await;
        assert!(died.is_err(), "the service went down inside the resend");
        g = g.restart().await;
        proof = "last_chk";
    }
    let r = resolver_pass(&g).await;
    // The id the stub gives an online document is the number of the send it took.
    let (id, sent) = match fate {
        Fate::Taken => (format!("DPS-SFN-{}", sends - 1), 0),
        Fate::NotTaken => (format!("DPS-SFN-{sends}"), 1),
    };
    assert_eq!(
        r.outcome,
        HeldOutcome::Accepted {
            server_fiscal_no: id.clone(),
            document_state: "ACK".into(),
        }
    );
    assert_eq!(g.tax.sends(), sends + sent, "{fate:?}: sends");
    if sent == 1 {
        let all = g.tax.envelopes.lock().unwrap();
        let (first, again) = (&all[sends - 1], &all[sends]);
        assert_eq!(first.check_sign, again.check_sign, "the same bytes");
        assert_eq!(first.wire_hash(), again.wire_hash(), "the same envelope");
    }
    let pool = g.app.db();
    assert_eq!(doc_state(pool, idem).await, "ACK");
    assert_eq!(server_number(pool, idem).await.as_deref(), Some(&*id));
    assert_eq!(node_mode(pool).await, "ONLINE");
    // The gateway decided, not a person: its actor, routine severity, where the id came from.
    let auto = rows(pool, HELD_AUTO_RESOLVED_EVENT).await;
    assert_eq!(auto.len(), 1, "{auto:?}");
    assert_eq!(auto[0].0, "WARNING");
    assert_eq!(auto[0].1.as_deref(), Some(HELD_RESOLVER_ACTOR));
    assert_eq!(auto[0].2["proof"], proof, "{auto:?}");
    assert_eq!(auto[0].2["tax_service_id"], id.as_str());
    let completed = rows(pool, "OPERATOR_COMPLETION").await;
    assert_eq!(completed.len(), 1, "{completed:?}");
    assert_eq!(completed[0].1.as_deref(), Some(HELD_RESOLVER_ACTOR));
    (g, id)
}

/// The cashier's repeated request answers the document as issued, and sends nothing.
async fn the_replay_answers_it_as_issued(g: &Gateway, command: &str, idem: &str) {
    let sends = g.tax.sends();
    issue_online(g, CASHIER_A, command, idem, NO_GOODS).await;
    assert_eq!(g.tax.sends(), sends, "a repeated request sends nothing");
}

async fn all_clean(g: &Gateway) {
    g.tax.assert_nothing_registered_twice();
    prro::db::invariant_scan::assert_clean(g.app.db()).await;
}

/// The accepted shift open works as one answered at once: the shift is `OPENED`, the replay says
/// issued, a sale goes through, the shift closes by its Z.
async fn the_shift_works(g: &Gateway, idem: &str) {
    let pool = g.app.db();
    let (state, shift) = projection(pool).await;
    assert_eq!(state, "OPENED");
    let shift = shift.expect("the opened shift");
    assert_eq!(row_state(pool, shift).await, "OPENED");
    the_replay_answers_it_as_issued(g, OPEN, idem).await;
    issue_online(g, CASHIER_A, "SELL", "after-sell", CASH_SALE).await;
    all_clean(g).await;
    issue_online(g, CASHIER_A, Z, "after-z", NO_GOODS).await;
    assert_eq!(row_state(pool, shift).await, "CLOSED");
    all_clean(g).await;
}

/// One shift opened, sold in and closed online: the register has a history.
async fn a_day(g: &Gateway) {
    issue_online(g, CASHIER_A, OPEN, "day-open", NO_GOODS).await;
    issue_online(g, CASHIER_A, "SELL", "day-sell", CASH_SALE).await;
    issue_online(g, CASHIER_A, Z, "day-z", NO_GOODS).await;
}

/// A shift opened online with one sale: its Z comes next.
async fn a_shift_to_close(g: &Gateway) -> ShiftId {
    issue_online(g, CASHIER_A, OPEN, "open", NO_GOODS).await;
    issue_online(g, CASHIER_A, "SELL", "sell", CASH_SALE).await;
    current(g.app.db()).await
}

// ─── 1–2. a new register's first document ──────────────────────────────────────

/// A new register: the tax service has nothing of it and says so; its first document is an online
/// shift open whose answer is lost.
async fn first_open(fate: Fate, restart: Restart) {
    eprintln!("TRACE first open: {fate:?}, {restart:?}");
    let g = gateway(Seam::Closed).await;
    g.tax.say_no_document();
    let g = issue_and_lose(g, OPEN, "first-open", fate, restart).await;
    let previous: Option<Vec<u8>> = sqlx::query_scalar(
        "SELECT previous_hash FROM fiscal_documents WHERE fiscal_number = ? AND lnd = 1",
    )
    .bind(FN)
    .fetch_one(g.app.db())
    .await
    .unwrap();
    assert_eq!(previous, None, "fixture: nothing before it");
    let (g, _) = settle(g, "first-open", fate, restart).await;
    the_shift_works(&g, "first-open").await;
}

/// Case 1. The tax service took the open: accepted from `lastChk`, nothing sent.
#[tokio::test]
async fn a_new_registers_first_open_the_tax_service_took_is_accepted() {
    first_open(Fate::Taken, Restart::Never).await;
}

/// Case 2. The tax service did not get it and holds nothing: sent again, accepted.
#[tokio::test]
async fn a_new_registers_first_open_the_tax_service_did_not_get_is_sent_again() {
    first_open(Fate::NotTaken, Restart::Never).await;
}

// ─── 3. a register with a history ──────────────────────────────────────────────

/// The second day's shift open: the predecessor is the first day's Z.
async fn next_open(fate: Fate, restart: Restart) {
    eprintln!("TRACE next open: {fate:?}, {restart:?}");
    let g = gateway(Seam::Closed).await;
    a_day(&g).await;
    let g = issue_and_lose(g, OPEN, "next-open", fate, restart).await;
    let (g, _) = settle(g, "next-open", fate, restart).await;
    the_shift_works(&g, "next-open").await;
}

/// Case 3a. The next day's open, taken.
#[tokio::test]
async fn a_shift_open_the_tax_service_took_is_accepted() {
    next_open(Fate::Taken, Restart::Never).await;
}

/// Case 3b. The next day's open, not taken: `lastChk` shows the Z before it.
#[tokio::test]
async fn a_shift_open_the_tax_service_did_not_get_is_sent_again() {
    next_open(Fate::NotTaken, Restart::Never).await;
}

// ─── 4. the Z ──────────────────────────────────────────────────────────────────

/// The Z of a shift with one sale: settled, the shift is `CLOSED` with its drawer counted, the
/// replay says issued, the Z prints with the tax service's number, the next shift opens.
async fn the_z(fate: Fate, restart: Restart) {
    use prro::services::print_view::Selector;
    use prro::services::printable::{self, PrintSource};
    eprintln!("TRACE Z: {fate:?}, {restart:?}");
    let g = gateway(Seam::Closed).await;
    // What a printed form must carry.
    sqlx::query(
        "UPDATE fiscal_number_config SET org_name = 'ТОВ «Приклад»', point_name = 'Магазин', \
         org_address = 'м. Приклад, вул. Прикладна, 1' WHERE fiscal_number = ?",
    )
    .bind(FN)
    .execute(g.app.db())
    .await
    .unwrap();
    let shift = a_shift_to_close(&g).await;
    let g = issue_and_lose(g, Z, "z", fate, restart).await;
    let (g, id) = settle(g, "z", fate, restart).await;
    let pool = g.app.db();

    assert_eq!(projection(pool).await.0, "CLOSED");
    let (state, drawer): (String, i64) =
        sqlx::query_as("SELECT state, cash_balance_kop FROM shifts WHERE shift_id = ?")
            .bind(shift.as_bytes().to_vec())
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(
        (state.as_str(), drawer),
        ("CLOSED", 1500),
        "the counted drawer"
    );
    the_replay_answers_it_as_issued(&g, Z, "z").await;

    let (document, z_number): (Vec<u8>, Option<i64>) = sqlx::query_as(
        "SELECT document_id, z_report_number FROM fiscal_documents \
         WHERE fiscal_number = ? AND doc_type = 'Z_REPORT'",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .expect("one Z");
    assert_eq!(z_number, Some(1));
    let printed = printable::build(
        pool,
        g.app.db_secure(),
        FN,
        &PrintSource::Stored(Selector::Id(document.try_into().expect("16 bytes"))),
        None,
        chrono::Utc::now(),
    )
    .await
    .expect("the Z prints");
    assert_eq!(printed.kind, "Z_REPORT");
    assert_eq!(printed.fiscal_id.as_deref(), Some(&*id));
    assert!(!printed.issued_offline);
    assert!(
        printed.lines.iter().any(|l| l.contains(&id)),
        "the tax service's number is on the paper: {:#?}",
        printed.lines
    );
    all_clean(&g).await;

    issue_online(&g, CASHIER_B, OPEN, "next-open", NO_GOODS).await;
    issue_online(&g, CASHIER_B, "SELL", "next-sell", CASH_SALE).await;
    issue_online(&g, CASHIER_B, Z, "next-z", NO_GOODS).await;
    all_clean(&g).await;
}

/// Case 4a. The tax service took the Z.
#[tokio::test]
async fn a_z_the_tax_service_took_is_accepted_and_the_shift_closes() {
    the_z(Fate::Taken, Restart::Never).await;
}

/// Case 4b. The tax service did not get the Z.
#[tokio::test]
async fn a_z_the_tax_service_did_not_get_is_sent_again_and_the_shift_closes() {
    the_z(Fate::NotTaken, Restart::Never).await;
}

// ─── 5. a send that never left ─────────────────────────────────────────────────

/// The link is refused before the request is written: held (never aborted, never re-issued
/// offline); while the tax service cannot be asked nothing happens; once the link is back the
/// document goes without waiting out the window, and that first attempt is not one of the three:
/// two more lost sends leave one attempt.
async fn never_left(command: &str, idem: &str, first: bool) {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    if first {
        g.tax.say_no_document();
    } else if command == OPEN {
        a_day(&g).await;
    } else {
        a_shift_to_close(&g).await;
    }
    let relay = accept_and_close_relay().await;
    g.tax.cut_link(0, Some(relay));
    g.tax.last_chk_down(true);
    let sends = g.tax.sends();
    let answer = drive(&g, CASHIER_A, command, idem, NO_GOODS).await;
    assert_eq!(answer.status, 202, "{answer:?}");
    assert_held(&g, command, idem).await;
    let evidence: (String, String) = sqlx::query_as(
        "SELECT submission_certainty, evidence_text FROM delivery_reservation \
         WHERE fiscal_number = ? AND apply_state = 'PENDING_APPLY'",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(
        (evidence.0.as_str(), evidence.1.as_str()),
        ("SUBMITTED_UNKNOWN", "LocalHandshakeFailure"),
        "fixture: the send never left"
    );
    let r = resolver_pass(&g).await;
    assert!(
        matches!(
            r.outcome,
            HeldOutcome::Kept(KeepReason::Indeterminate { .. })
        ),
        "{r:?}"
    );
    assert_held(&g, command, idem).await;

    g.tax.cut_link(0, None);
    g.tax.last_chk_down(false);
    for lost in 1..=2 {
        g.tax.drop_send_in(0);
        let r = resolver_pass(&g).await;
        assert!(
            matches!(
                r.outcome,
                HeldOutcome::Kept(KeepReason::ResendUnanswered { .. })
            ),
            "lost send {lost}: {r:?}"
        );
        let_the_window_pass(pool).await;
    }
    let r = resolver_pass(&g).await;
    assert!(
        matches!(&r.outcome, HeldOutcome::Accepted { document_state, .. } if document_state == "ACK"),
        "the attempt that never left is not counted: {r:?}"
    );
    assert_eq!(wire_attempts(pool, idem).await, 4);
    assert_eq!(g.tax.sends(), sends + 3, "three sends reached the wire");
    match command {
        OPEN => the_shift_works(&g, idem).await,
        _ => {
            assert_eq!(projection(pool).await.0, "CLOSED");
            the_replay_answers_it_as_issued(&g, command, idem).await;
            all_clean(&g).await;
        }
    }
}

/// Case 5a. A shift open that never left — the register's first document, and one with a history.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_shift_open_that_never_left_is_sent_once_the_link_is_back() {
    never_left(OPEN, "never-left-first-open", true).await;
    never_left(OPEN, "never-left-open", false).await;
}

/// Case 5b. A Z that never left.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_z_that_never_left_is_sent_once_the_link_is_back() {
    never_left(Z, "never-left-z", false).await;
}

// ─── 6. what stays a person's ──────────────────────────────────────────────────

/// A held document of each kind over a register with a history, the tax service without it.
async fn held_with_history(command: &str) -> Gateway {
    let g = gateway(Seam::Closed).await;
    a_day(&g).await;
    if command == Z {
        a_shift_to_close(&g).await;
    }
    let g = issue_and_lose(g, command, "held", Fate::NotTaken, Restart::Never).await;
    let_the_window_pass(g.app.db()).await;
    g
}

/// Case 6. `lastChk` shows a document that is neither the held one nor the one before it, or
/// cannot be read: nothing is sent, nothing is accepted, the hold stays for a person; the probe's
/// WARNING row names what the tax service showed, and «Передати ще раз» sends nothing either.
#[tokio::test]
async fn a_foreign_tip_or_an_unreadable_answer_keeps_the_hold_for_a_person() {
    for command in [OPEN, Z] {
        for readable in [true, false] {
            let g = held_with_history(command).await;
            let pool = g.app.db();
            let foreign = g.tax.show_a_foreign_check();
            g.tax.last_chk_without_receipt(!readable);
            let (sends, before) = (g.tax.sends(), ledger(pool).await);
            let r = resolver_pass(&g).await;
            let actual_id = foreign.to_string();
            let reason = match readable {
                true => KeepReason::Foreign { actual_id },
                false => KeepReason::Unreadable { actual_id },
            };
            assert_eq!(r.outcome, HeldOutcome::Kept(reason), "{command}");
            let report = press(&g).await;
            // An answer that cannot be read is no answer for a person either: "later" (G2).
            let exit = if readable { 65 } else { 75 };
            assert_eq!(report.exit_code, exit, "{report:?}");
            assert_eq!(g.tax.sends(), sends, "{command}: nothing sent");
            assert_eq!(ledger(pool).await, before, "{command}: nothing changed");
            assert_held(&g, command, "held").await;
            let probe = rows(pool, "HELD_TRANSIENT_PROBE").await;
            let last = probe.last().expect("the probe's record");
            assert_eq!(last.0, "WARNING");
            assert_eq!(last.2["verdict"], "PeerHoldsOther", "{last:?}");
            assert_eq!(last.2["detail"], foreign, "{last:?}");
        }
    }
}

/// `lastChk` is behind — the register's first document of all, or "no document" in either of its
/// shapes: an online opening or Z that is held waits, nothing is sent, nobody is called, and
/// «Передати ще раз» is refused "the answer is behind" (G4, G7).
#[tokio::test]
async fn an_answer_behind_leaves_the_hold_waiting_and_calls_nobody() {
    use prro::services::reconciliation::held_resolution::HELD_NEEDS_A_PERSON_EVENT;
    for command in [OPEN, Z] {
        for behind in ["older", "not-found", "empty"] {
            let g = held_with_history(command).await;
            let pool = g.app.db();
            match behind {
                "older" => g.tax.show_as_latest("DPS-SFN-0"),
                empty => g.tax.show_no_document(empty == "not-found"),
            }
            let (sends, before) = (g.tax.sends(), ledger(pool).await);
            let r = resolver_pass(&g).await;
            assert!(
                matches!(
                    r.outcome,
                    HeldOutcome::Kept(KeepReason::AnswerBehind { .. } | KeepReason::NoChecks)
                ),
                "{command} {behind}: {r:?}"
            );
            assert!(r.last_chk_not_asked, "{command} {behind}");
            assert!(
                rows(pool, HELD_NEEDS_A_PERSON_EVENT).await.is_empty(),
                "{command} {behind}: nobody is called"
            );
            let report = press(&g).await;
            assert_eq!(report.exit_code, 75, "{command} {behind}: {report:?}");
            assert!(
                report
                    .stderr
                    .join("\n")
                    .contains("DELIVERY_RETRY_ANSWER_BEHIND"),
                "{command} {behind}: {report:?}"
            );
            assert_eq!(g.tax.sends(), sends, "{command} {behind}: nothing sent");
            assert_eq!(
                ledger(pool).await,
                before,
                "{command} {behind}: nothing changed"
            );
            assert_held(&g, command, "held").await;
        }
    }
}

// ─── 7. the attempts spent ─────────────────────────────────────────────────────

/// Case 7. Three wire attempts lost: the resolver only asks from then on; «Передати ще раз» sends
/// the same bytes a fourth time, accepted, the shift moves on.
#[tokio::test]
async fn past_three_attempts_only_the_operator_sends() {
    for command in [OPEN, Z] {
        let g = held_with_history(command).await;
        let pool = g.app.db();
        for _ in 0..2 {
            g.tax.drop_send_in(0);
            let r = resolver_pass(&g).await;
            assert!(
                matches!(
                    r.outcome,
                    HeldOutcome::Kept(KeepReason::ResendUnanswered { .. })
                ),
                "{r:?}"
            );
            let_the_window_pass(pool).await;
        }
        let sends = g.tax.sends();
        let r = resolver_pass(&g).await;
        assert_eq!(
            r.outcome,
            HeldOutcome::Kept(KeepReason::ResendAttemptsSpent { used: 3 }),
            "{command}"
        );
        assert_eq!(
            g.tax.sends(),
            sends,
            "{command}: the resolver sends no more"
        );

        let report = press(&g).await;
        assert_eq!(report.exit_code, 0, "{report:?}");
        assert!(
            report.stdout[0].contains(" sent=wire_attempt_4 ")
                && report.stdout[0].contains(" document_state=ACK"),
            "{report:?}"
        );
        assert_eq!(g.tax.sends(), sends + 1, "{command}: one send");
        let completed = rows(pool, "OPERATOR_COMPLETION").await;
        assert_eq!(completed[0].0, "CRITICAL", "a person's ruling");
        assert_eq!(node_mode(pool).await, "ONLINE");
        let state = match command {
            OPEN => "OPENED",
            _ => "CLOSED",
        };
        assert_eq!(projection(pool).await.0, state);
        the_replay_answers_it_as_issued(&g, command, "held").await;
        all_clean(&g).await;
    }
}

// ─── 8. a restart in the middle ────────────────────────────────────────────────

/// Case 8 (1). A new register's first open, taken.
#[tokio::test]
async fn a_restart_does_not_change_the_end_of_a_first_open_taken() {
    first_open(Fate::Taken, Restart::InsideTheSend).await;
    first_open(Fate::Taken, Restart::WhileHeld).await;
}

/// Case 8 (2). A new register's first open, not taken.
#[tokio::test]
async fn a_restart_does_not_change_the_end_of_a_first_open_not_taken() {
    first_open(Fate::NotTaken, Restart::InsideTheSend).await;
    first_open(Fate::NotTaken, Restart::WhileHeld).await;
    first_open(Fate::NotTaken, Restart::InsideTheResend).await;
}

/// Case 8 (3). An open on a register with a history.
#[tokio::test]
async fn a_restart_does_not_change_the_end_of_a_shift_open() {
    next_open(Fate::Taken, Restart::InsideTheSend).await;
    next_open(Fate::Taken, Restart::WhileHeld).await;
    next_open(Fate::NotTaken, Restart::InsideTheSend).await;
    next_open(Fate::NotTaken, Restart::WhileHeld).await;
    next_open(Fate::NotTaken, Restart::InsideTheResend).await;
}

/// Case 8 (4). A Z.
#[tokio::test]
async fn a_restart_does_not_change_the_end_of_a_z() {
    the_z(Fate::Taken, Restart::InsideTheSend).await;
    the_z(Fate::Taken, Restart::WhileHeld).await;
    the_z(Fate::NotTaken, Restart::InsideTheSend).await;
    the_z(Fate::NotTaken, Restart::WhileHeld).await;
    the_z(Fate::NotTaken, Restart::InsideTheResend).await;
}

// ─── 9. a person's "not accepted" ──────────────────────────────────────────────

/// The operator's `NotAccepted` on the resting hold.
async fn rule_not_accepted(g: &Gateway) {
    let rid: Vec<u8> = sqlx::query_scalar(
        "SELECT reservation_id FROM delivery_reservation \
         WHERE fiscal_number = ? AND apply_state = 'PENDING_APPLY'",
    )
    .bind(FN)
    .fetch_one(g.app.db())
    .await
    .unwrap();
    prro::admin::resolve_operator_pending(
        g.app.db(),
        FN,
        rid.try_into().unwrap(),
        OperatorResolution::NotAccepted,
    )
    .await
    .expect("the ruling");
}

/// The repeated request of a document ruled "not accepted" is refused, and sends nothing.
async fn the_replay_answers_it_as_refused(g: &Gateway, command: &str, idem: &str) {
    let sends = g.tax.sends();
    let replay = drive(g, CASHIER_A, command, idem, NO_GOODS).await;
    assert_ne!(replay.status, 200, "{replay:?}");
    assert_ne!(replay.status, 202, "{replay:?}");
    assert_eq!(g.tax.sends(), sends, "a repeated request sends nothing");
}

/// Case 9a. A shift open ruled "not accepted": the shift never opened, a new open goes through.
#[tokio::test]
async fn a_shift_open_ruled_not_accepted_rolls_back_as_before() {
    let g = held_with_history(OPEN).await;
    let pool = g.app.db();
    let shift = current(pool).await;
    rule_not_accepted(&g).await;
    assert_eq!(doc_state(pool, "held").await, RMR);
    assert_eq!(row_state(pool, shift).await, "CLOSED");
    assert_eq!(projection(pool).await.0, "CLOSED");
    assert_eq!(node_mode(pool).await, "ONLINE");
    the_replay_answers_it_as_refused(&g, OPEN, "held").await;
    issue_online(&g, CASHIER_A, OPEN, "again-open", NO_GOODS).await;
    issue_online(&g, CASHIER_A, "SELL", "again-sell", CASH_SALE).await;
}

/// Case 9b. A Z ruled "not accepted": the shift is open again, sells, and closes by a new Z.
#[tokio::test]
async fn a_z_ruled_not_accepted_reopens_the_shift_as_before() {
    let g = held_with_history(Z).await;
    let pool = g.app.db();
    let shift = current(pool).await;
    rule_not_accepted(&g).await;
    assert_eq!(doc_state(pool, "held").await, RMR);
    assert_eq!(
        projection(pool).await,
        ("OPENED".to_string(), Some(shift)),
        "the shift is open again"
    );
    assert_eq!(node_mode(pool).await, "ONLINE");
    the_replay_answers_it_as_refused(&g, Z, "held").await;
    issue_online(&g, CASHIER_A, "SELL", "again-sell", CASH_SALE).await;
}

// ─── the resend refused over the shift's state ─────────────────────────────────

/// The tax service took the document, its `lastChk` lags once (still the predecessor), and the
/// copy is refused over the shift's state it already moved (`-2` "the shift is open" / `-15` "no
/// open shift"): not an acceptance and not a "not accepted" — `lastChk` is asked once more, shows
/// the document, and it is accepted with that id. Registered once.
#[tokio::test]
async fn a_resend_refused_over_the_shifts_state_is_accepted_once_last_chk_shows_it() {
    for (command, code) in [(OPEN, -2), (OPEN, -15), (Z, -15), (Z, -2)] {
        let g = gateway(Seam::Closed).await;
        a_day(&g).await;
        if command == Z {
            a_shift_to_close(&g).await;
        }
        let g = issue_and_lose(g, command, "held", Fate::Taken, Restart::Never).await;
        let pool = g.app.db();
        let_the_window_pass(pool).await;
        g.tax.lag_once();
        g.tax.reject_send_with(0, code);
        let sends = g.tax.sends();
        let r = resolver_pass(&g).await;
        assert_eq!(
            r.outcome,
            HeldOutcome::Accepted {
                server_fiscal_no: format!("DPS-SFN-{}", sends - 1),
                document_state: "ACK".into(),
            },
            "{command} {code}"
        );
        assert_eq!(g.tax.sends(), sends + 1, "one resend");
        let auto = rows(pool, HELD_AUTO_RESOLVED_EVENT).await;
        assert_eq!(auto[0].2["proof"], "resend_shift_state_refusal", "{auto:?}");
        the_replay_answers_it_as_issued(&g, command, "held").await;
        all_clean(&g).await;
    }
}

/// The same through «Передати ще раз»: refused `-2` / `-15`, `lastChk` is asked once more — it shows
/// the document (accepted, the shift moves), or still the one before it (refused again, the shift
/// does not move).
#[tokio::test]
async fn the_operators_resend_refused_over_the_shifts_state_asks_again() {
    for (command, code, taken) in [
        (OPEN, -2, true),
        (Z, -15, true),
        (OPEN, -2, false),
        (Z, -15, false),
    ] {
        let g = gateway(Seam::Closed).await;
        a_day(&g).await;
        if command == Z {
            a_shift_to_close(&g).await;
        }
        let fate = if taken { Fate::Taken } else { Fate::NotTaken };
        let g = issue_and_lose(g, command, "held", fate, Restart::Never).await;
        let pool = g.app.db();
        let_the_window_pass(pool).await;
        if taken {
            g.tax.lag_once();
        }
        g.tax.reject_send_with(0, code);
        let (sends, asked, before) = (g.tax.sends(), g.tax.last_chks(), ledger(pool).await);
        let report = press(&g).await;
        assert_eq!(g.tax.sends(), sends + 1, "{command} {code}: one resend");
        if taken {
            assert_eq!(report.exit_code, 0, "{command} {code}: {report:?}");
            assert_eq!(node_mode(pool).await, "ONLINE");
            let accepted = rows(
                pool,
                prro::services::reconciliation::delivery_retry::RETRY_ACCEPTED_EVENT,
            )
            .await;
            assert_eq!(
                accepted[0].2["proof"], "resend_shift_state_refusal",
                "{accepted:?}"
            );
            the_replay_answers_it_as_issued(&g, command, "held").await;
            all_clean(&g).await;
        } else {
            assert_ne!(report.exit_code, 0, "{command} {code}: {report:?}");
            assert_eq!(
                g.tax.last_chks(),
                asked + 2,
                "{command} {code}: asked before the resend and once after"
            );
            assert_eq!(ledger(pool).await, before, "{command}: nothing changed");
            assert_held(&g, command, "held").await;
        }
    }
}

/// The same refusal, and `lastChk` still shows the predecessor: the hold stays, the refusal
/// recorded for a person; the shift does not move.
#[tokio::test]
async fn a_resend_refused_over_the_shifts_state_and_not_shown_keeps_the_hold() {
    for (command, code) in [(OPEN, -2), (Z, -15)] {
        let g = held_with_history(command).await;
        let pool = g.app.db();
        g.tax.reject_send_with(0, code);
        let (asked, before) = (g.tax.last_chks(), ledger(pool).await);
        let r = resolver_pass(&g).await;
        assert!(
            matches!(
                r.outcome,
                HeldOutcome::Kept(KeepReason::ResendRefused { code: Some(c), .. }) if c == code
            ),
            "{command} {code}: {r:?}"
        );
        assert_eq!(
            g.tax.last_chks(),
            asked + 2,
            "asked before the resend and once after"
        );
        assert_eq!(ledger(pool).await, before, "{command}: nothing changed");
        assert_held(&g, command, "held").await;
        let result = rows(pool, "HELD_RESEND_RESULT").await;
        assert_eq!(result.len(), 1, "{result:?}");
        assert_eq!(result[0].0, "WARNING");
        assert_eq!(result[0].2["verdict"], "Refused", "{result:?}");
    }
}

/// Only a refusal over the shift's state, and only of a document that moves the shift, earns the
/// second question: a shift open / Z refused for another reason (`-5`), and a sale refused `-2` /
/// `-15`, is a definite refusal at once, whatever `lastChk` would show if asked again (here: the
/// document itself, a lag being over). The hold stays with the refusal recorded; the next pass asks
/// first, as always, and accepts the document from that answer.
#[tokio::test]
async fn any_other_refusal_of_a_resend_is_definite_without_a_second_question() {
    const SELL: &str = "SELL";
    for (command, code) in [(OPEN, -5), (Z, -5), (SELL, -2), (SELL, -15)] {
        let g = gateway(Seam::Closed).await;
        a_day(&g).await;
        let g = if command == SELL {
            issue_online(&g, CASHIER_A, OPEN, "open", NO_GOODS).await;
            g.tax.lose_answer_in(0);
            let answer = drive(&g, CASHIER_A, SELL, "held", CASH_SALE).await;
            assert_eq!(answer.status, 202, "in progress: {answer:?}");
            g
        } else {
            if command == Z {
                a_shift_to_close(&g).await;
            }
            issue_and_lose(g, command, "held", Fate::Taken, Restart::Never).await
        };
        let pool = g.app.db();
        assert_eq!(doc_state(pool, "held").await, "SENDING", "fixture");
        let_the_window_pass(pool).await;
        g.tax.lag_once();
        g.tax.reject_send_with(0, code);
        let (sends, asked, before) = (g.tax.sends(), g.tax.last_chks(), ledger(pool).await);
        let r = resolver_pass(&g).await;
        assert!(
            matches!(
                r.outcome,
                HeldOutcome::Kept(KeepReason::ResendRefused { code: Some(c), .. }) if c == code
            ),
            "{command} {code}: a definite refusal keeps the hold: {r:?}"
        );
        assert_eq!(g.tax.sends(), sends + 1, "{command} {code}: one resend");
        assert_eq!(
            g.tax.last_chks(),
            asked + 1,
            "{command} {code}: asked before the resend only"
        );
        assert_eq!(ledger(pool).await, before, "{command} {code}: unchanged");

        let r = resolver_pass(&g).await;
        assert_eq!(
            r.outcome,
            HeldOutcome::Accepted {
                server_fiscal_no: format!("DPS-SFN-{}", sends - 1),
                document_state: "ACK".into(),
            },
            "{command} {code}"
        );
        assert_eq!(g.tax.sends(), sends + 1, "{command} {code}: no more sends");
        let auto = rows(pool, HELD_AUTO_RESOLVED_EVENT).await;
        assert_eq!(auto[0].2["proof"], "last_chk", "{auto:?}");
        all_clean(&g).await;
    }
}

// ─── the automatic Z, and the convergence after an acceptance ──────────────────

/// The automatic Z of a shift: due, issued, its answer lost. While it is held, the next ticks
/// issue nothing; the resolver settles it; the ticks after that issue nothing either — one Z.
#[tokio::test]
async fn the_automatic_z_issues_no_second_z_over_a_held_one() {
    use prro::services::time_budget::FixedClock;
    use prro::services::write_path::AutoZOutcome;
    let g = gateway(Seam::Closed).await;
    let shift = a_shift_to_close(&g).await;
    let pool = g.app.db();
    let ctx = signing_ctx_for(CASHIER_A);
    let sign = fn_sign();
    let view = RuntimeView {
        dps: &*g.tax,
        signing_ctx: &ctx,
        fn_sign: &sign,
    };
    // Past the shift's 24 hours.
    let clock = FixedClock::new(chrono::Utc::now() + chrono::Duration::hours(24));
    g.tax.lose_answer_in(0);
    let first = g
        .app
        .auto_z_close_over_limit_for_fn(FN, &clock, &view)
        .await
        .expect("tick");
    eprintln!("TRACE the automatic Z: {first:?}");
    assert_eq!(row_state(pool, shift).await, "CLOSING");
    assert_eq!(node_mode(pool).await, "STOP_MODE");
    let sends = g.tax.sends();
    let tick = || async {
        g.app
            .auto_z_close_over_limit_for_fn(FN, &clock, &view)
            .await
            .expect("tick")
    };
    assert_eq!(tick().await, AutoZOutcome::NotDue, "held");
    let r = resolver_pass(&g).await;
    assert!(matches!(r.outcome, HeldOutcome::Accepted { .. }), "{r:?}");
    assert_eq!(row_state(pool, shift).await, "CLOSED");
    assert_eq!(tick().await, AutoZOutcome::NotDue, "settled");
    assert_eq!(g.tax.sends(), sends, "no second Z");
    let zs: Vec<String> = sqlx::query_scalar(
        "SELECT state FROM fiscal_documents WHERE fiscal_number = ? AND doc_type = 'Z_REPORT'",
    )
    .bind(FN)
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(zs, vec!["ACK".to_string()]);
    all_clean(&g).await;
}

/// The link drops right after the acceptance: the document rests `SENT`, the shift has moved, the
/// register works — and the next documents overtake it. The convergence ticks complete it; it never
/// goes to manual reconciliation as a superseded shift document.
#[tokio::test]
async fn an_acceptance_not_confirmed_at_once_is_completed_by_the_convergence() {
    for command in [OPEN, Z] {
        let g = gateway(Seam::Closed).await;
        a_day(&g).await;
        if command == Z {
            a_shift_to_close(&g).await;
        }
        let g = issue_and_lose(g, command, "held", Fate::Taken, Restart::Never).await;
        let pool = g.app.db();
        g.tax.last_chk_down_after(Some(1));
        let r = resolver_pass(&g).await;
        assert!(
            matches!(&r.outcome, HeldOutcome::Accepted { document_state, .. } if document_state == "SENT"),
            "{command}: {r:?}"
        );
        g.tax.last_chk_down_after(None);
        // The register trades on before any convergence tick.
        if command == Z {
            issue_online(&g, CASHIER_A, OPEN, "overtaking-open", NO_GOODS).await;
        }
        issue_online(&g, CASHIER_A, "SELL", "overtaking-sell", CASH_SALE).await;
        let ctx = signing_ctx_for(CASHIER_A);
        let sign = fn_sign();
        let view = RuntimeView {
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
        assert_eq!(doc_state(pool, "held").await, "ACK", "{command}");
        assert_eq!(projection(pool).await.0, "OPENED", "{command}");
        the_replay_answers_it_as_issued(&g, command, "held").await;
        all_clean(&g).await;
    }
}
