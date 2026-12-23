//! The gateway's own requests — the automatic Z of a shift, the BEGIN of an offline session —
//! have one deterministic key each, and nobody sends them again under another. The rule: a new
//! attempt (`<key>#2`, `#3`, …, at most five) is made only when the previous one can no longer
//! produce a document. Before it, a request closed or left open without a live document stood in
//! the way for ever: a shift never got its automatic Z, a session never sold anything.
//!
//! Real doors only: the ingress and the write path, the automatic Z's tick, the drain's and the
//! held resolver's ticks, a stub tax service that checks the `<MAC>` chain by the bytes it holds
//! (`tests/drain_stop_common`); a state set by hand is marked CRAFTED. Made-up names.

mod admin_ui_common;
mod common;
mod drain_stop_common;

use chrono::{DateTime, Duration, Timelike, Utc};
use drain_stop_common::*;
use prro::runtime::ingress::seam::WritePathEntry;
use prro::services::reconciliation::{inbox_reaper, RuntimeView};
use prro::services::time_budget::FixedClock;
use prro::services::write_path::AutoZOutcome;
use sqlx::SqlitePool;
use std::future::Future;
use std::sync::Arc;

const PENDING: &str = "OFFLINE_SESSION_BEGIN_PENDING";
const OLA: &str = "OFFLINE_LOCAL_ACK";
const LEFT_OPEN_CLOSED: &str = "INTERNAL_REQUEST_LEFT_OPEN_CLOSED";
const Z_EXHAUSTED: &str = "AUTO_Z_ATTEMPTS_EXHAUSTED";
const BEGIN_EXHAUSTED: &str = "OFFLINE_BEGIN_ATTEMPTS_EXHAUSTED";
const Z: &str = "autoz-%";
const BEGIN: &str = "b10-begin-%";

/// The ledger oracle: clean.
async fn clean(pool: &SqlitePool) {
    prro::db::invariant_scan::assert_clean(pool).await;
}

type Request = (String, String, Option<String>);

/// `(which attempt, the request row's status, its document's state)` of every request of the
/// gateway's own under `like`, oldest first. The attempt as the key names it: `` for the first,
/// `#2` for the second.
async fn requests(pool: &SqlitePool, like: &str) -> Vec<Request> {
    let rows: Vec<Request> = sqlx::query_as(
        "SELECT i.idempotency_key, i.status, fd.state FROM ingress_inbox i \
         LEFT JOIN fiscal_documents fd ON fd.request_id = i.request_id \
         WHERE i.fiscal_number = ? AND i.idempotency_key LIKE ? ORDER BY i.rowid",
    )
    .bind(FN)
    .bind(like)
    .fetch_all(pool)
    .await
    .unwrap();
    let first = rows.first().map_or(0, |(key, _, _)| key.len());
    rows.into_iter()
        .map(|(key, status, state)| (key[first..].to_string(), status, state))
        .collect()
}

/// The attempts and what became of their documents: `("#2", "ACK")`, a request without a document
/// `("", "-")`.
async fn attempts(pool: &SqlitePool, like: &str) -> Vec<(String, String)> {
    let rows = requests(pool, like).await;
    eprintln!("TRACE requests {like}: {rows:?}");
    rows.into_iter()
        .map(|(attempt, _, state)| (attempt, state.unwrap_or("-".into())))
        .collect()
}

fn are(expected: &[(&str, &str)]) -> Vec<(String, String)> {
    expected
        .iter()
        .map(|(attempt, state)| (attempt.to_string(), state.to_string()))
        .collect()
}

/// The states of the register's documents of one type, in ledger order.
async fn documents(pool: &SqlitePool, doc_type: &str) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT state FROM fiscal_documents WHERE fiscal_number = ? AND doc_type = ? ORDER BY lnd",
    )
    .bind(FN)
    .bind(doc_type)
    .fetch_all(pool)
    .await
    .unwrap()
}

/// The Z numbers of the register's Z reports, in ledger order.
async fn z_numbers(pool: &SqlitePool) -> Vec<Option<i64>> {
    sqlx::query_scalar(
        "SELECT z_report_number FROM fiscal_documents \
         WHERE fiscal_number = ? AND doc_type = 'Z_REPORT' ORDER BY lnd",
    )
    .bind(FN)
    .fetch_all(pool)
    .await
    .unwrap()
}

/// CRAFTED: `set` applied to the documents of type `doc_type`.
async fn set_documents(pool: &SqlitePool, doc_type: &str, set: &str) {
    sqlx::query(&format!(
        "UPDATE fiscal_documents SET {set} WHERE doc_type = ?"
    ))
    .bind(doc_type)
    .execute(pool)
    .await
    .unwrap();
}

/// One tick of the automatic Z at `now`, as the supervisor runs it for a register.
async fn z_tick(g: &Gateway, now: DateTime<Utc>) -> AutoZOutcome {
    let pool = g.app.db();
    let mark = audit_mark(pool).await;
    let ctx = signing_ctx_for(CASHIER_A);
    let sign = fn_sign();
    let view = RuntimeView {
        dps: &*g.tax,
        signing_ctx: &ctx,
        fn_sign: &sign,
    };
    let outcome = g
        .app
        .auto_z_close_over_limit_for_fn(FN, &FixedClock::new(now), &view)
        .await
        .expect("a tick");
    eprintln!(
        "TRACE auto-Z tick: {outcome:?}, now {}, wrote {:?}",
        node_mode(pool).await,
        audit_since(pool, mark).await
    );
    outcome
}

/// What closes the shift: the 24-hour limit, or the register's schedule.
#[derive(Clone, Copy, Debug)]
enum Trigger {
    Limit,
    Schedule,
}

impl Trigger {
    /// The instant the tick is due (the schedule being set for it).
    async fn due(self, g: &Gateway) -> DateTime<Utc> {
        match self {
            Trigger::Limit => Utc::now() + Duration::hours(24),
            Trigger::Schedule => {
                let kyiv =
                    (Utc::now() + Duration::hours(2)).with_timezone(&chrono_tz::Europe::Kyiv);
                let at = format!("{:02}:{:02}", kyiv.hour(), kyiv.minute());
                prro::admin_w4_z0::set_scheduled_z_by(
                    g.app.db(),
                    FN,
                    prro::admin_w4_z0::ScheduledZChange::At(at),
                    None,
                )
                .await
                .expect("the schedule is set");
                Utc::now() + Duration::hours(2)
            }
        }
    }
    fn escalated(self, code: &str) -> AutoZOutcome {
        let code = code.to_string();
        match self {
            Trigger::Limit => AutoZOutcome::Escalated { code },
            Trigger::Schedule => AutoZOutcome::ScheduledEscalated { code },
        }
    }
    fn issued(self) -> AutoZOutcome {
        match self {
            Trigger::Limit => AutoZOutcome::Issued,
            Trigger::Schedule => AutoZOutcome::ScheduledIssued,
        }
    }
}

/// A shift opened online with a sale.
async fn trading_online() -> Gateway {
    let g = gateway(Seam::Closed).await;
    g.tax.check_the_chain();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
    issue_online(&g, CASHIER_A, "SELL", "online-sell", CASH_SALE).await;
    g
}

/// The same, the link lost, an offline sale, the link back: the register is `GOING_ONLINE`,
/// nothing delivered yet.
async fn going_online() -> Gateway {
    let g = trading_online().await;
    go_offline(&g, 10).await;
    issue(&g, CASHIER_A, "SELL", "offline-sell-1", CASH_SALE).await;
    link_back(&g).await;
    g
}

/// The same, stopped: the answer of the session's END lost, so the END is held (`STOP_MODE`).
/// Every receipt of the shift is settled, so the shift is quiet for a Z.
async fn stopped_over_the_end() -> Gateway {
    let g = going_online().await;
    g.tax.lose_answer_in(2); // the BEGIN, the sale, the END ← its answer lost
    stop(&g).await;
    assert_eq!(doc_state(g.app.db(), "offline-sell-1").await, "ACK");
    g
}

/// One pass of the held resolver.
async fn settle_the_hold(g: &Gateway) {
    let ctx = signing_ctx_for(CASHIER_A);
    let sign = fn_sign();
    let view = RuntimeView {
        dps: &*g.tax,
        signing_ctx: &ctx,
        fn_sign: &sign,
    };
    let r = g
        .app
        .resolve_held_for_fn(FN, &view)
        .await
        .expect("a resolver pass");
    eprintln!("TRACE resolver: {r:?}");
}

/// The register is back: the drain finished, `ONLINE`, no offline session.
async fn back_online(g: &Gateway) {
    assert!(tick(g).await.2, "delivered");
    assert_eq!(node_mode(g.app.db()).await, "ONLINE");
    assert_eq!(session_states(g.app.db()).await, vec!["CLOSED"]);
    clean(g.app.db()).await;
}

/// `asking` advanced one step at a time and dropped — the process dying in the middle of it — the
/// moment the requests under `like` look as `at` says.
async fn dies_when<T: std::fmt::Debug>(
    pool: &SqlitePool,
    asking: impl Future<Output = T>,
    like: &str,
    at: &[(&str, &str, Option<&str>)],
) {
    let at: Vec<Request> = at
        .iter()
        .map(|(attempt, status, state)| {
            (
                attempt.to_string(),
                status.to_string(),
                state.map(Into::into),
            )
        })
        .collect();
    let mut asking = Box::pin(asking);
    while requests(pool, like).await != at {
        let step =
            std::future::poll_fn(|cx| std::task::Poll::Ready(asking.as_mut().poll(cx))).await;
        assert!(step.is_pending(), "fixture: died too late, {step:?}");
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
}

/// The process dies in the middle of an offline sale, over the session's BEGIN as `at` says.
async fn dies_over_the_begin(g: &mut Gateway, idem: &str, at: &[(&str, &str, Option<&str>)]) {
    let service = g.wp.clone();
    g.wp = Arc::new(in_this_task::WritePath {
        app: g.app.clone(),
        registry: g.registry.clone(),
    });
    {
        let g = &*g;
        let sale = drive(g, CASHIER_A, "SELL", idem, CASH_SALE);
        dies_when(g.app.db(), sale, BEGIN, at).await;
    }
    g.wp = service;
}

// ─── the automatic Z ─────────────────────────────────────────────────────────────

/// The ticks land while the register is `GOING_ONLINE` / `STOP_MODE`, more of them than there are
/// attempts: each says why, none makes a request. The first tick after the register is `ONLINE`
/// again issues the Z — one, for either trigger.
#[tokio::test]
async fn an_automatic_z_first_due_while_the_register_is_not_serving() {
    for trigger in [Trigger::Limit, Trigger::Schedule] {
        for (stopped, code) in [(false, "NODE_GOING_ONLINE"), (true, "NODE_STOP_MODE")] {
            eprintln!("TRACE ─── {trigger:?}, {code}");
            let g = if stopped {
                stopped_over_the_end().await
            } else {
                going_online().await
            };
            let pool = g.app.db();
            let due = trigger.due(&g).await;
            for minute in 0..7 {
                let refused = z_tick(&g, due + Duration::minutes(minute)).await;
                assert_eq!(refused, trigger.escalated(code));
            }
            assert_eq!(attempts(pool, Z).await, are(&[]), "no attempt spent");

            if stopped {
                settle_the_hold(&g).await;
            }
            back_online(&g).await;
            let later = due + Duration::minutes(8);
            assert_eq!(z_tick(&g, later).await, trigger.issued());
            assert_eq!(z_tick(&g, later).await, AutoZOutcome::NotDue);
            assert_eq!(attempts(pool, Z).await, are(&[("", "ACK")]));
            assert_eq!(documents(pool, "Z_REPORT").await, vec!["ACK"]);
            assert_eq!(projection(pool).await.0, "CLOSED");
            let said = audit_rows(pool, "AUTO_Z_SCHEDULED_DUE").await.len();
            assert_eq!(said, usize::from(matches!(trigger, Trigger::Schedule)));
            clean(pool).await;
        }
    }
}

/// The tax service refuses the automatic Z definitely: its document is `REJECTED` with no number,
/// the shift open again, and the next tick makes attempt 2 — which carries the refused one's Z
/// number, so the numbering has no gap.
#[tokio::test]
async fn an_automatic_z_the_tax_service_refused_is_made_again() {
    for trigger in [Trigger::Limit, Trigger::Schedule] {
        let g = trading_online().await;
        let pool = g.app.db();
        let due = trigger.due(&g).await;
        g.tax.reject_send_with(0, -5);
        assert_eq!(
            z_tick(&g, due).await,
            trigger.escalated("FISCAL_REJECTED"),
            "refused"
        );
        assert_eq!(attempts(pool, Z).await, are(&[("", "REJECTED")]));
        assert_eq!(projection(pool).await.0, "OPENED", "the shift open again");
        clean(pool).await;

        assert_eq!(z_tick(&g, due).await, trigger.issued());
        assert_eq!(
            attempts(pool, Z).await,
            are(&[("", "REJECTED"), ("#2", "ACK")])
        );
        let numbers = z_numbers(pool).await;
        assert!(
            numbers[0].is_some() && numbers[0] == numbers[1],
            "{numbers:?}"
        );
        assert_eq!(projection(pool).await.0, "CLOSED");
        assert_eq!(z_tick(&g, due).await, AutoZOutcome::NotDue);
        let said = audit_rows(pool, "AUTO_Z_SCHEDULED_DUE").await.len();
        assert_eq!(said, usize::from(matches!(trigger, Trigger::Schedule)));
        g.tax.assert_nothing_registered_twice();
        clean(pool).await;
    }
}

/// The bound: five attempts refused, and the gateway makes no more by itself — one CRITICAL row
/// for the shift, however many ticks follow. The cashier's own Z closes the shift.
#[tokio::test]
async fn the_automatic_z_gives_up_after_five_attempts_and_says_so_once() {
    let g = trading_online().await;
    let pool = g.app.db();
    let due = Trigger::Limit.due(&g).await;
    let sends = g.tax.sends();
    for _ in 0..5 {
        g.tax.reject_send_with(0, -5);
        let refused = z_tick(&g, due).await;
        assert_eq!(refused, Trigger::Limit.escalated("FISCAL_REJECTED"));
        assert!(audit_rows(pool, Z_EXHAUSTED).await.is_empty());
    }
    for _ in 0..3 {
        let given_up = z_tick(&g, due).await;
        assert_eq!(given_up, Trigger::Limit.escalated(Z_EXHAUSTED));
    }
    assert_eq!(g.tax.sends(), sends + 5, "five Zs sent");
    assert_eq!(
        attempts(pool, Z).await,
        are(&[
            ("", "REJECTED"),
            ("#2", "REJECTED"),
            ("#3", "REJECTED"),
            ("#4", "REJECTED"),
            ("#5", "REJECTED")
        ])
    );
    let said = audit_rows(pool, Z_EXHAUSTED).await;
    assert_eq!(said.len(), 1, "{said:?}");
    assert_eq!(said[0].0, hex(current(pool).await), "of this shift");
    assert_eq!(said[0].1["attempts"], 5);
    clean(pool).await;
    issue_online(&g, CASHIER_A, "Z_REPORT", "by-hand", NO_GOODS).await;
    assert_eq!(projection(pool).await.0, "CLOSED");
    clean(pool).await;
}

/// The register is offline with no code for the session's BEGIN: the automatic Z cannot be made
/// yet, and waiting costs it no attempt and leaves no request behind. The codes come: the next tick
/// issues the BEGIN and the Z.
#[tokio::test]
async fn an_automatic_z_waiting_for_the_offline_codes_spends_no_attempt() {
    let g = trading_online().await;
    let pool = g.app.db();
    go_offline(&g, 0).await;
    let due = Trigger::Limit.due(&g).await;
    for _ in 0..7 {
        assert_eq!(z_tick(&g, due).await, Trigger::Limit.escalated(PENDING));
        assert_eq!(attempts(pool, Z).await, are(&[]));
    }
    let codes: Vec<String> = (0..5).map(|i| format!("LATE-{i}")).collect();
    prro::admin::seed_dps_offline_codes(pool, FN, &codes)
        .await
        .expect("codes");
    assert_eq!(z_tick(&g, due).await, AutoZOutcome::Issued);
    assert_eq!(attempts(pool, Z).await, are(&[("", OLA)]));
    assert_eq!(attempts(pool, BEGIN).await, are(&[("", OLA)]));
    link_back(&g).await;
    back_online(&g).await;
    assert_eq!(documents(pool, "Z_REPORT").await, vec!["ACK"]);
}

/// The process dies between the automatic Z's request row and its document. The row left open is
/// nobody's: the next tick closes it and makes attempt 2, and the inbox reaper finds nothing of
/// the gateway's own to call a person for.
#[tokio::test]
async fn an_automatic_z_whose_process_died_before_the_document() {
    let g = trading_online().await;
    let due = Trigger::Limit.due(&g).await;
    dies_when(g.app.db(), z_tick(&g, due), Z, &[("", "NEW", None)]).await;
    let g = g.restart().await;
    let pool = g.app.db();
    assert_eq!(z_tick(&g, due).await, AutoZOutcome::Issued);
    assert_eq!(attempts(pool, Z).await, are(&[("", "-"), ("#2", "ACK")]));
    assert_eq!(requests(pool, Z).await[0].1, "REJECTED", "closed");
    assert_eq!(audit_rows(pool, LEFT_OPEN_CLOSED).await.len(), 1);
    the_reaper_calls_nobody_for(pool, Z).await;
    clean(pool).await;
}

/// The answer of attempt 2 is lost, and the service goes down over it. Attempt 2 is the one that
/// stands: the start, the ticks after it and the held resolver all go on with it — no attempt 3,
/// one Z accepted.
#[tokio::test]
async fn a_crash_in_the_middle_of_the_second_automatic_z_resolves_the_second() {
    use futures::FutureExt;
    let g = trading_online().await;
    let due = Trigger::Limit.due(&g).await;
    g.tax.reject_send_with(0, -5);
    z_tick(&g, due).await;
    g.tax.die_in_send(0, true);
    let died = std::panic::AssertUnwindSafe(z_tick(&g, due))
        .catch_unwind()
        .await;
    assert!(died.is_err(), "the service went down inside the Z's call");
    let g = g.restart().await;
    let pool = g.app.db();
    let sends = g.tax.sends();
    let held = attempts(pool, Z).await;
    assert_eq!(held.len(), 2, "{held:?}");
    assert_eq!(z_tick(&g, due).await, AutoZOutcome::NotDue, "held");
    settle_the_hold(&g).await;
    assert_eq!(z_tick(&g, due).await, AutoZOutcome::NotDue, "settled");
    assert_eq!(
        attempts(pool, Z).await,
        are(&[("", "REJECTED"), ("#2", "ACK")])
    );
    assert_eq!(g.tax.sends(), sends, "nothing sent again");
    assert_eq!(projection(pool).await.0, "CLOSED");
    clean(pool).await;
}

/// The table's rows for a Z whose document exists. CRAFTED: the shift of an issued Z set open
/// again and its document put in the state, as nothing in the gateway leaves them — the shift's
/// own state is the first protection, this rule the one behind it. A document that may still be
/// the real one: no new attempt, no new Z. One that never can be: attempt 2.
#[tokio::test]
async fn an_automatic_z_whose_document_may_still_be_the_real_one_gets_no_second() {
    let live = [
        "state = 'SENDING'",
        "state = 'KVT1'",
        "state = 'ERROR_RETRYABLE'",
        "state = 'ACK'",
        "state = 'REQUIRES_MANUAL_RECONCILIATION'",
        "state = 'REJECTED'", // with the tax service's number, which it keeps
    ];
    let dead = [
        "state = 'ABORTED'",
        "state = 'REJECTED', server_fiscal_no = NULL",
        "state = 'REQUIRES_MANUAL_RECONCILIATION', chain_superseded_at = '2026-01-01 00:00:00'",
    ];
    let every = live
        .iter()
        .map(|set| (set, false))
        .chain(dead.iter().map(|set| (set, true)));
    for (set, dead) in every {
        eprintln!("TRACE ─── the Z's document: {set}");
        let g = trading_online().await;
        let pool = g.app.db();
        let due = Trigger::Limit.due(&g).await;
        assert_eq!(z_tick(&g, due).await, AutoZOutcome::Issued);
        set_documents(pool, "Z_REPORT", set).await;
        for sql in [
            "UPDATE shifts SET state = 'OPENED', closed_at = NULL",
            "UPDATE node_state SET shift_state = 'OPENED'",
        ] {
            sqlx::query(sql).execute(pool).await.unwrap();
        }
        let sends = g.tax.sends();
        let outcome = z_tick(&g, due).await;
        let made = attempts(pool, Z).await;
        if dead {
            assert_eq!(made.len(), 2, "{set}: {made:?}, {outcome:?}");
            assert_eq!(made[1].0, "#2");
        } else {
            assert_eq!(made.len(), 1, "{set}: {made:?}, {outcome:?}");
            assert_eq!(g.tax.sends(), sends, "{set}: nothing sent");
        }
    }
}

// ─── the BEGIN of an offline session ─────────────────────────────────────────────

/// A shift open online, the link lost, codes in the pool, nothing sold offline yet.
async fn offline_with_nothing_sold() -> Gateway {
    let g = trading_online().await;
    go_offline(&g, 20).await;
    g
}

/// The sale refused: the session's BEGIN could not be issued.
async fn refused(g: &Gateway, idem: &str) {
    let answer = drive(g, CASHIER_A, "SELL", idem, CASH_SALE).await;
    assert_eq!((answer.status, answer.code.as_str()), (503, PENDING));
}

/// The inbox reaper, as a start runs it: no CRITICAL row for a request of the gateway's own.
async fn the_reaper_calls_nobody_for(pool: &SqlitePool, like: &str) {
    inbox_reaper::sweep(pool, None).await.expect("the reaper");
    let ours: Vec<String> = sqlx::query_scalar(
        "SELECT a.event_type FROM audit_log a \
         JOIN ingress_inbox i ON a.entity_id = lower(hex(i.request_id)) \
         WHERE i.idempotency_key LIKE ? AND a.severity = 'CRITICAL'",
    )
    .bind(like)
    .fetch_all(pool)
    .await
    .unwrap();
    assert!(ours.is_empty(), "{ours:?}");
}

/// The session sells offline and ends as any session does: a sale more, the link back, everything
/// delivered — the live BEGIN first, the END last — the register `ONLINE` and working, the ledger
/// clean, `begins` the BEGIN's attempts in the end.
async fn sells_and_delivers(g: &Gateway, begins: &[(&str, &str)]) {
    let pool = g.app.db();
    let live = documents(pool, "OFFLINE_SESSION_BEGIN").await;
    let live = live.iter().filter(|state| *state == OLA).count();
    assert_eq!(live, 1, "one live BEGIN");
    issue(g, CASHIER_A, "SELL", "one-more", CASH_SALE).await;
    the_reaper_calls_nobody_for(pool, BEGIN).await;
    clean(pool).await;
    link_back(g).await;
    back_online(g).await;
    assert_eq!(attempts(pool, BEGIN).await, are(begins));
    assert_eq!(documents(pool, "OFFLINE_SESSION_END").await, vec!["ACK"]);
    issue_online(g, CASHIER_A, "SELL", "online-after", CASH_SALE).await;
    issue_online(g, CASHIER_A, "Z_REPORT", "online-z", NO_GOODS).await;
    g.tax.assert_nothing_registered_twice();
    clean(pool).await;
}

/// One signature fails: the BEGIN rests `ABORTED` (the document exists before it is signed), the
/// sale is refused — and the next one is sold, under the BEGIN's attempt 2.
#[tokio::test]
async fn a_begin_whose_signature_failed_once_is_made_again() {
    let mut g = offline_with_nothing_sold().await;
    let working = g.wp.clone();
    g.wp = broken_key::write_path(&g).await;
    refused(&g, "sell-1").await;
    g.wp = working;
    let pool = g.app.db();
    assert_eq!(attempts(pool, BEGIN).await, are(&[("", "ABORTED")]));
    issue(&g, CASHIER_A, "SELL", "sell-2", CASH_SALE).await;
    assert_eq!(
        attempts(pool, BEGIN).await,
        are(&[("", "ABORTED"), ("#2", OLA)])
    );
    assert!(audit_rows(pool, LEFT_OPEN_CLOSED).await.is_empty());
    sells_and_delivers(&g, &[("", "ABORTED"), ("#2", "ACK")]).await;
}

/// The process dies between the BEGIN's request row and its document. The next sale closes the
/// row left open and is sold under attempt 2 — whether the inbox reaper came first or not.
#[tokio::test]
async fn a_begin_whose_process_died_before_the_document_is_made_again() {
    for reaper_first in [false, true] {
        let mut g = offline_with_nothing_sold().await;
        dies_over_the_begin(&mut g, "sell-1", &[("", "NEW", None)]).await;
        let g = g.restart().await;
        let pool = g.app.db();
        if reaper_first {
            inbox_reaper::sweep(pool, None).await.expect("the reaper");
        }
        issue(&g, CASHIER_A, "SELL", "sell-2", CASH_SALE).await;
        assert_eq!(
            attempts(pool, BEGIN).await,
            are(&[("", "-"), ("#2", OLA)])
        );
        assert_eq!(requests(pool, BEGIN).await[0].1, "REJECTED", "closed");
        let closed = audit_rows(pool, LEFT_OPEN_CLOSED).await;
        assert_eq!(closed.len(), usize::from(!reaper_first), "{closed:?}");
        if !reaper_first {
            assert_eq!(closed[0].1["prior_status"], "NEW");
            sells_and_delivers(&g, &[("", "-"), ("#2", "ACK")]).await;
        }
    }
}

/// Attempt 1 ends `ABORTED`, and the process dies in the middle of attempt 2 — before its document
/// (its row left open: attempt 3), or over it (the start resumes attempt 2, and it stands).
#[tokio::test]
async fn a_crash_in_the_middle_of_the_second_begin() {
    for over_the_document in [false, true] {
        eprintln!("TRACE ─── over the document: {over_the_document}");
        let mut g = offline_with_nothing_sold().await;
        let working = g.wp.clone();
        g.wp = broken_key::write_path(&g).await;
        refused(&g, "sell-1").await;
        g.wp = working;
        let second = if over_the_document {
            ("#2", "PROCESSING", Some("PREPARED"))
        } else {
            ("#2", "NEW", None)
        };
        let at = [("", "REJECTED", Some("ABORTED")), second];
        dies_over_the_begin(&mut g, "sell-2", &at).await;
        let g = g.restart().await;
        issue(&g, CASHIER_A, "SELL", "sell-3", CASH_SALE).await;
        let ends: &[(&str, &str)] = if over_the_document {
            &[("", "ABORTED"), ("#2", "ACK")]
        } else {
            &[("", "ABORTED"), ("#2", "-"), ("#3", "ACK")]
        };
        sells_and_delivers(&g, ends).await;
    }
}

/// The BEGIN's own document is still in the middle of being made (the process dead over it, no
/// start yet): the sale is refused, and no second BEGIN is made.
#[tokio::test]
async fn a_begin_in_flight_gets_no_second() {
    let mut g = offline_with_nothing_sold().await;
    dies_over_the_begin(
        &mut g,
        "sell-1",
        &[("", "PROCESSING", Some("PREPARED"))],
    )
    .await;
    refused(&g, "sell-2").await;
    assert_eq!(
        attempts(g.app.db(), BEGIN).await,
        are(&[("", "PREPARED")])
    );
}

/// The table's rows for a BEGIN whose document exists. CRAFTED: an issued BEGIN with nothing
/// behind it, its document put in the state. One that may still be the real one: the sale refused,
/// no second BEGIN. One that never can be: attempt 2, the sale sold.
#[tokio::test]
async fn a_begin_whose_document_may_still_be_the_real_one_gets_no_second() {
    let live = [
        "state = 'SIGNED'",
        "state = 'SENDING'",
        "state = 'ERROR_RETRYABLE'",
        "state = 'REQUIRES_MANUAL_RECONCILIATION'",
        "state = 'REJECTED', server_fiscal_no = 'A-NUMBER'",
    ];
    let dead = [
        "state = 'ABORTED'",
        "state = 'CANCELLED'",
        "state = 'REJECTED'",
        "state = 'REQUIRES_MANUAL_RECONCILIATION', chain_superseded_at = '2026-01-01 00:00:00'",
    ];
    let every = live
        .iter()
        .map(|set| (set, false))
        .chain(dead.iter().map(|set| (set, true)));
    for (set, dead) in every {
        eprintln!("TRACE ─── the BEGIN's document: {set}");
        let g = offline_with_nothing_sold().await;
        let pool = g.app.db();
        issue(&g, CASHIER_A, "SELL", "sell-1", CASH_SALE).await;
        set_documents(pool, "OFFLINE_SESSION_BEGIN", set).await;
        if dead {
            issue(&g, CASHIER_A, "SELL", "sell-2", CASH_SALE).await;
            let made = attempts(pool, BEGIN).await;
            assert_eq!(made.len(), 2, "{set}: {made:?}");
            assert_eq!(made[1], ("#2".to_string(), OLA.to_string()));
        } else {
            refused(&g, "sell-2").await;
            assert_eq!(attempts(pool, BEGIN).await.len(), 1, "{set}");
        }
    }
}

/// The bound: five BEGINs whose signature failed, and the gateway makes no more in this session —
/// one CRITICAL row, and every sale is refused as before, a working key or not. The link back, the
/// session is closed as one without documents is, and the register works.
#[tokio::test]
async fn the_begin_gives_up_after_five_attempts_and_says_so_once() {
    let mut g = offline_with_nothing_sold().await;
    let working = g.wp.clone();
    g.wp = broken_key::write_path(&g).await;
    for sale in 1..=5 {
        refused(&g, &format!("sell-{sale}")).await;
        assert!(audit_rows(g.app.db(), BEGIN_EXHAUSTED).await.is_empty());
    }
    refused(&g, "sell-6").await;
    g.wp = working;
    refused(&g, "sell-7").await;
    let pool = g.app.db();
    assert_eq!(
        documents(pool, "OFFLINE_SESSION_BEGIN").await,
        vec!["ABORTED"; 5]
    );
    let said = audit_rows(pool, BEGIN_EXHAUSTED).await;
    assert_eq!(said.len(), 1, "{said:?}");
    assert_eq!(said[0].1["attempts"], 5);
    clean(pool).await;
    link_back(&g).await;
    back_online(&g).await;
    assert!(documents(pool, "OFFLINE_SESSION_END").await.is_empty());
    issue_online(&g, CASHIER_A, "SELL", "online-after", CASH_SALE).await;
    clean(pool).await;
}

/// The write path as the service's binding runs it, in the caller's own task: dropped with it.
mod in_this_task {
    use super::*;
    use prro::app::App;
    use prro::db::repositories::ingress_inbox::InboxRow;
    use prro::runtime::bindings::BindingsRegistry;
    use prro::runtime::ingress::seam::{FiscalError, FiscalOutcome};
    use prro::services::time_budget::{SystemClock, TimeBudgetGate};

    pub struct WritePath {
        pub app: App,
        pub registry: Arc<BindingsRegistry>,
    }

    #[async_trait::async_trait]
    impl WritePathEntry for WritePath {
        async fn fiscalize(&self, row: &InboxRow) -> Result<FiscalOutcome, FiscalError> {
            let app = &self.app;
            let binding = self.registry.get(FN).expect("the register's binding");
            let sign_ctx = binding
                .signer_for(row.signed_by_cashier_id.as_deref())
                .expect("the cashier's key");
            let gate = app.acquire_fn_gate(FN).await;
            let toggles = app.config().offline.enforcement_toggles();
            prro::services::write_path::inline::run(
                app.db(),
                app.db_secure(),
                binding.dps.as_ref(),
                sign_ctx,
                &fn_sign(),
                &gate,
                row,
                TimeBudgetGate::new(&SystemClock, toggles).with_register_keys(binding),
            )
            .await
        }
    }
}

/// The register's write path with a key that signs nothing.
mod broken_key {
    use super::*;
    use prro::crypto::errors::{CryptoError, SignKind};
    use prro::crypto::provider::{
        CertDer, CryptoProvider, DstuVerifyResult, SignCmsRequest, SignedCmsBytes,
    };
    use prro::crypto::session::SigningSession;
    use prro::runtime::bindings::{BindingsRegistry, KeyLoadFailure, OperatorKeyLoader};
    use prro::runtime::ingress::inline_binding::InlineWritePath;
    use prro::services::write_path::stage_sign::SigningContext;
    use prro::transports::dps::channel::DpsChannel;

    struct NoSignature;
    #[async_trait::async_trait]
    impl CryptoProvider for NoSignature {
        async fn sign_cms_detached(
            &self,
            _: SignCmsRequest<'_>,
        ) -> Result<SignedCmsBytes, CryptoError> {
            Err(CryptoError::CmsSign {
                reason: SignKind::BackendError,
            })
        }
        async fn verify_dstu(
            &self,
            _: &[u8],
            _: &[u8],
            _: &[u8],
        ) -> Result<DstuVerifyResult, CryptoError> {
            unreachable!("not exercised")
        }
        async fn unwrap_envelope(
            &self,
            _: &[u8],
            _: &[u8],
            _: &SigningSession,
        ) -> Result<Vec<u8>, CryptoError> {
            unreachable!("not exercised")
        }
        async fn fetch_cert_by_ski(
            &self,
            _: &[String],
            _: &[u8; 32],
            _: std::time::Duration,
        ) -> Result<CertDer, CryptoError> {
            unreachable!("not exercised")
        }
    }

    struct Loader;
    #[async_trait::async_trait]
    impl OperatorKeyLoader for Loader {
        async fn load(
            &self,
            operator_id: &str,
            _: &std::path::Path,
            _: &[u8],
        ) -> Result<SigningContext, KeyLoadFailure> {
            let mut ctx = signing_ctx_for(operator_id);
            ctx.provider = Arc::new(NoSignature);
            Ok(ctx)
        }
    }

    pub async fn write_path(g: &Gateway) -> Arc<dyn WritePathEntry> {
        let dps: Arc<dyn DpsChannel> = g.tax.clone();
        let registry = BindingsRegistry::build_from_db(g.app.db_secure(), g.app.db(), dps, &Loader)
            .await
            .expect("build_from_db");
        Arc::new(InlineWritePath::new(g.app.clone(), Arc::new(registry)))
    }
}
