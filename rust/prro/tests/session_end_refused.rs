//! The END of an offline session refused by the tax service before it got a number, with the cause
//! removed later (`-14`: the cashier's key registered; bd `PRRO_GATE-ljsc`): the refused document
//! rests `REJECTED` for good, the session waits `DRAINING`, the register `GOING_ONLINE`, the shift
//! as it was — shown to a person from the first refusal, with a shift or without one — and the next
//! END, a NEW document on the chain's tip, is made by a person's «Передати ще раз» at once or by the
//! drain an hour later, five in all. The same for an END the cashier's key did not sign (`ABORTED`,
//! never sent), shown under a reason of its own — but the drain makes the next one without the hour,
//! on its first tick over a key that signs.
//!
//! The states are written as in `register_not_registered.rs`; the ledger oracle is clean in every
//! one of them ([`state`] asks it), and the tax service checks the chain of everything it is sent.

mod admin_ui_common;
mod common;
mod drain_stop_common;
mod operator_actions_common;

use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;

use drain_stop_common::*;
use futures::FutureExt;
use prro::db::invariant_scan::{scan, Violation};
use prro::operator_actions::{self, ActionReport, ActionRequest, Entry};
use prro::runtime::bindings::BindingsRegistry;
use prro::runtime::supervisor::{
    convergence_tick_for_testing, drain_tick_for_testing, probe_tick_for_testing,
    HeldProbeLoopForTesting,
};
use prro::services::reconciliation::RuntimeView;
use sqlx::SqlitePool;

const MINUTE: Duration = Duration::from_secs(60);
const REASON: &str = "OFFLINE_SESSION_END_REFUSED";
const EXHAUSTED: &str = "OFFLINE_END_ATTEMPTS_EXHAUSTED";
const HOUR: i64 = 3600;

/// What the session was opened over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Over {
    /// An open shift, one offline sale in the session.
    AShift,
    /// No shift: the session is a BEGIN alone.
    NoShift,
}
const BOTH: [Over; 2] = [Over::AShift, Over::NoShift];

impl Over {
    /// The register before its END, as [`state`] writes it after the mode and the sessions.
    fn before_the_end(self) -> &'static str {
        match self {
            Over::AShift => {
                "OPENED/OPENED | 1:SHIFT_OPEN:ACK 2:OFFLINE_SESSION_BEGIN:ACK 3:SELL:ACK"
            }
            Over::NoShift => {
                "CLOSED/CLOSED | 1:SHIFT_OPEN:ACK 2:Z_REPORT:ACK 3:OFFLINE_SESSION_BEGIN:ACK"
            }
        }
    }
}

/// `mode | session` and the ENDs, each `REJECTED` but the last, which rests `last`.
fn with_ends(over: Over, mode: &str, session: &str, ends: usize, last: &str) -> String {
    let mut out = format!("{mode} | {session} | {}", over.before_the_end());
    for n in 1..=ends {
        let state = if n == ends { last } else { "REJECTED" };
        out.push_str(&format!(" {}:OFFLINE_SESSION_END:{state}", n + 3));
    }
    out
}

fn refused(over: Over, ends: usize) -> String {
    with_ends(over, "GOING_ONLINE", "DRAINING", ends, "REJECTED")
}

fn finished(over: Over, ends: usize) -> String {
    with_ends(over, "ONLINE", "CLOSED", ends, "ACK")
}

/// Everything of the session delivered, its END about to be sent by the next drain tick.
async fn the_end_is_next(over: Over) -> Gateway {
    let g = gateway(Seam::Closed).await;
    g.tax.check_the_chain();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "open", NO_GOODS).await;
    match over {
        Over::AShift => {
            go_offline(&g, 10).await;
            issue(&g, CASHIER_A, "SELL", "off-1", CASH_SALE).await;
        }
        Over::NoShift => {
            issue_online(&g, CASHIER_A, "Z_REPORT", "z-first", NO_GOODS).await;
            go_offline(&g, 10).await;
            a_begin_alone(&g).await;
        }
    }
    link_back(&g).await;
    g
}

/// The BEGIN issued, the document it was issued for refused (a shift open that names no cashier).
async fn a_begin_alone(g: &Gateway) {
    an_opening_refused_after_the_begin(g, "open-no-cashier").await;
}

/// …and refused with `code`.
async fn end_refused(over: Over, code: i32) -> Gateway {
    let g = the_end_is_next(over).await;
    let before_the_end = match over {
        Over::AShift => 2,
        Over::NoShift => 1,
    };
    g.tax.reject_send_with(before_the_end, code);
    one_drain(&g).await;
    assert_eq!(state(&g).await, refused(over, 1), "{over:?}: refused");
    g
}

async fn one_drain(g: &Gateway) {
    g.app.advance_drain_backoff_for_testing(FN, MINUTE).await;
    drain_tick_for_testing(&g.app, &g.registry, &[FN.to_string()]).await;
}

/// `n` minutes of every supervisor loop.
async fn minutes(g: &Gateway, n: usize) {
    let fns = [FN.to_string()];
    let mut held = HeldProbeLoopForTesting::default();
    for _ in 0..n {
        held.advance(MINUTE);
        let_the_window_pass(g.app.db()).await;
        probe_tick_for_testing(&g.app, &g.registry, &fns).await;
        one_drain(g).await;
        held.tick(&g.app, &g.registry, &fns).await;
        convergence_tick_for_testing(&g.app, &g.registry, &fns).await;
    }
}

/// `node | sessions | shift row/projection | documents`, over a clean ledger.
async fn state(g: &Gateway) -> String {
    let pool = g.app.db();
    prro::db::invariant_scan::assert_clean(pool).await;
    let docs: Vec<String> = sqlx::query_scalar(
        "SELECT lnd || ':' || doc_type || ':' || state FROM fiscal_documents ORDER BY lnd",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    let shifts: Vec<String> = shift_rows(pool).await.into_iter().map(|r| r.1).collect();
    format!(
        "{} | {} | {}/{} | {}",
        node_mode(pool).await,
        session_states(pool).await.join(" "),
        shifts.join(" "),
        projection(pool).await.0,
        docs.join(" ")
    )
}

/// The status's reasons, without the three the fixture always has, and the code of the refused END.
async fn shown(g: &Gateway) -> (Vec<String>, Option<i64>) {
    let status = prro::runtime::ingress::server::build_status(g.app.db(), FN, None)
        .await
        .unwrap();
    let fixture = ["NO_SIGNING_KEY", "NO_OFFLINE_CODES", "HEADER_INCOMPLETE"];
    let reasons = status.attention.into_iter();
    (
        reasons.filter(|r| !fixture.contains(&r.as_str())).collect(),
        status.offline_session.and_then(|s| s.end_refused_code),
    )
}

/// «Передати ще раз», pressed on the page.
async fn press(g: &Gateway) -> ActionReport {
    let action = ActionRequest::RetryDelivery {
        fiscal_number: FN.into(),
    };
    let command = action.command();
    let result = runner(g)
        .run_in_service(action.parse().unwrap(), Entry::AdminPage)
        .await;
    let report = operator_actions::report(command, &result);
    eprintln!("TRACE {command}: {report:?}");
    report
}

fn assert_refused(report: &ActionReport, exit: i32, code: &str) {
    let said = report.stderr.join("\n");
    assert_eq!(report.exit_code, exit, "{report:?}");
    assert!(said.contains(code), "{code}: {report:?}");
}

/// The ENDs refused for good, with their `updated_at` (every write of the row moves it): nothing
/// writes them again.
async fn dead_ends(pool: &SqlitePool) -> Vec<(i64, String, String)> {
    sqlx::query_as(
        "SELECT lnd, hex(unsigned_xml_sha256), updated_at FROM fiscal_documents \
         WHERE doc_type = 'OFFLINE_SESSION_END' AND state = 'REJECTED' ORDER BY lnd",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

/// `(next lnd, sends, questions, audit rows, chain seed)`.
async fn spent(g: &Gateway) -> (i64, usize, usize, i64, String) {
    let (lnd, seed): (i64, String) = sqlx::query_as(
        "SELECT next_lnd, lower(hex(last_known_unsigned_xml_sha256)) FROM node_state",
    )
    .fetch_one(g.app.db())
    .await
    .unwrap();
    let audit = audit_mark(g.app.db()).await;
    (lnd, g.tax.sends(), g.tax.last_chks(), audit, seed)
}

/// The END with number `lnd`: what it was built on and its own hash.
async fn chained(g: &Gateway, lnd: i64) -> (String, String) {
    sqlx::query_as(
        "SELECT lower(hex(previous_hash)), lower(hex(unsigned_xml_sha256)) \
         FROM fiscal_documents WHERE lnd = ?",
    )
    .bind(lnd)
    .fetch_one(g.app.db())
    .await
    .unwrap()
}

/// The register works: the shift as it was sells, or a shift opens.
async fn it_works(g: &Gateway, over: Over) {
    let (command, payload) = match over {
        Over::AShift => ("SELL", CASH_SALE),
        Over::NoShift => ("SHIFT_OPEN", NO_GOODS),
    };
    issue_online(g, CASHIER_A, command, "after", payload).await;
    prro::db::invariant_scan::assert_clean(g.app.db()).await;
}

fn page_line(code: i32) -> String {
    format!("ДПС відмовила завершити офлайн-сесію (код {code})")
}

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

// ─── a person ─────────────────────────────────────────────────────────────────

/// The key is put in order and a person presses «Передати ще раз» minutes after the refusal: a new
/// END on the chain's tip, its number the next one, taken; the session closed, the register
/// `ONLINE`, the shift as it was. The refused END rests as it is. Shown until then — in the status
/// with the code, on the page with the button — and not after.
#[tokio::test]
async fn a_press_makes_a_new_end_and_the_register_works_again() {
    for over in BOTH {
        let g = end_refused(over, -14).await;
        assert_eq!(
            shown(&g).await,
            (vec![REASON.to_string()], Some(-14)),
            "{over:?}"
        );
        let on_page = page(&g).await;
        assert!(on_page.contains(&page_line(-14)), "{on_page}");
        assert!(on_page.contains("Передати ще раз…"), "{on_page}");
        let dead = dead_ends(g.app.db()).await;
        let before = spent(&g).await;

        let report = press(&g).await;
        assert_eq!(report.exit_code, 0, "{over:?}: {report:?}");
        assert!(report.stdout[0].contains("proof=new_end_answer document_state=ACK"));
        assert_eq!(state(&g).await, finished(over, 2), "{over:?}");
        assert_eq!(shown(&g).await, (vec![], None), "{over:?}");
        assert!(!page(&g).await.contains("ДПС відмовила завершити"));
        assert_eq!(dead_ends(g.app.db()).await, dead, "{over:?}: not touched");
        let after = spent(&g).await;
        assert_eq!((after.0, after.1), (before.0 + 1, before.1 + 1), "{over:?}");
        let (previous, own) = chained(&g, 5).await;
        assert_eq!((previous, own), (before.4, after.4), "{over:?}: one step");
        let ordered = audit_rows(g.app.db(), "OPERATOR_DELIVERY_RETRY").await;
        assert_eq!(ordered.len(), 1, "{ordered:?}");
        assert_eq!(ordered[0].1["refused_attempt"], 1, "{ordered:?}");

        it_works(&g, over).await;
        g.tax.assert_nothing_registered_twice();
    }
}

/// Pressed again when the END stands (taken), twice at once, or over a stopped register: refused by
/// name, nothing made and nothing sent.
#[tokio::test]
async fn a_press_with_nothing_to_make_is_refused_by_name() {
    let g = end_refused(Over::AShift, -14).await;
    let pool = g.app.db();
    for mode in ["STOP_MODE", "BLOCKED"] {
        sqlx::query("UPDATE node_state SET mode = ?")
            .bind(mode)
            .execute(pool)
            .await
            .unwrap();
        let (before, sends) = (ledger(pool).await, g.tax.sends());
        assert_refused(&press(&g).await, 64, "DELIVERY_RETRY_END_NOT_NOW");
        assert!(page(&g).await.contains(&page_line(-14)), "{mode}");
        assert!(!page(&g).await.contains("Передати ще раз…"), "{mode}");
        assert_eq!((ledger(pool).await, g.tax.sends()), (before, sends));
    }
    sqlx::query("UPDATE node_state SET mode = 'GOING_ONLINE'")
        .execute(pool)
        .await
        .unwrap();

    let (one, two) = tokio::join!(press(&g), press(&g));
    let (taken, late) = if one.exit_code == 0 {
        (one, two)
    } else {
        (two, one)
    };
    assert_eq!(taken.exit_code, 0, "{taken:?}");
    assert_refused(&late, 64, "DELIVERY_RETRY_NOT_A_DRAIN_HOLD");
    assert_refused(&press(&g).await, 64, "DELIVERY_RETRY_NOT_A_DRAIN_HOLD");
    assert_eq!(state(&g).await, finished(Over::AShift, 2));
}

/// The cause is still there: the new END is refused too, the press says so by name, and the next
/// press makes another — a person has no limit.
#[tokio::test]
async fn a_press_with_the_cause_still_there_says_so_and_may_be_repeated() {
    let g = end_refused(Over::NoShift, -14).await;
    for ends in 2..=7 {
        g.tax.reject_send_with(0, -14);
        let report = press(&g).await;
        assert_refused(&report, 65, "DELIVERY_RETRY_END_REFUSED_AGAIN");
        assert!(report.stderr.join("\n").contains("-14"), "{report:?}");
        assert_eq!(state(&g).await, refused(Over::NoShift, ends));
    }
    assert_eq!(press(&g).await.exit_code, 0);
    assert_eq!(state(&g).await, finished(Over::NoShift, 8));
}

/// The drain the press orders makes no END — the shift went to manual reconciliation meanwhile
/// (CRAFTED): the press says that none could be made, not that the tax service refused again: it was
/// sent nothing.
#[tokio::test]
async fn a_press_that_could_make_no_end_does_not_speak_of_a_new_refusal() {
    let g = end_refused(Over::AShift, -14).await;
    let pool = g.app.db();
    for sql in [
        "UPDATE shifts SET state = ?",
        "UPDATE node_state SET shift_state = ?",
    ] {
        sqlx::query(sql).bind(RMR).execute(pool).await.unwrap();
    }
    let (before, sends) = (ledger(pool).await, g.tax.sends());
    let report = press(&g).await;
    assert_refused(&report, 65, "DELIVERY_RETRY_NOT_PERMITTED");
    assert_refused(
        &report,
        65,
        "no new END of the offline session could be made",
    );
    assert_eq!((ledger(pool).await, g.tax.sends()), (before, sends));
}

/// The new END is made and signed, but its send cannot be recorded, so nothing leaves: the press
/// names the document and where it rests, and does not say that the tax service gave no answer.
#[tokio::test]
async fn a_new_end_that_never_went_out_is_not_told_as_unanswered() {
    const NOT_SENT: &str = "CREATE TRIGGER test_the_end_is_not_sent \
         BEFORE UPDATE ON fiscal_documents \
         WHEN NEW.doc_type = 'OFFLINE_SESSION_END' AND NEW.state = 'SENDING' \
         BEGIN SELECT RAISE(ABORT, 'test: the send is not recorded'); END";
    let g = end_refused(Over::AShift, -14).await;
    let sends = g.tax.sends();
    sqlx::query(NOT_SENT).execute(g.app.db()).await.unwrap();
    let report = press(&g).await;
    assert_refused(&report, 65, "DELIVERY_RETRY_NOT_PERMITTED");
    assert_refused(&report, 65, "local number 5, rests SIGNED");
    assert_eq!(g.tax.sends(), sends, "nothing left");
}

/// The new END's answer is lost: it is held like any END — the register stopped until the tax
/// service says what became of it, no other END made, a press told to wait — and the resolver
/// settles it: the session closed over that very document.
#[tokio::test]
async fn a_new_end_whose_answer_was_lost_is_held_and_no_other_is_made() {
    for taken in [true, false] {
        let g = end_refused(Over::AShift, -14).await;
        if taken {
            g.tax.lose_answer_in(0);
        } else {
            g.tax.drop_send_in(0);
        }
        assert_refused(&press(&g).await, 75, "DELIVERY_RETRY_NO_ANSWER");
        let held = with_ends(Over::AShift, "STOP_MODE", "DRAINING", 2, "SENDING");
        assert_eq!(state(&g).await, held, "taken: {taken}");
        assert_eq!(shown(&g).await.0, ["WAITS_TAX_SERVICE"], "it stands");
        g.tax.last_chk_down(true);
        end_refused_ago(g.app.db(), 2 * HOUR).await;
        for _ in 0..3 {
            one_drain(&g).await;
        }
        assert_eq!(state(&g).await, held, "taken: {taken}");
        g.tax.last_chk_down(false);

        minutes(&g, 3).await;
        assert_eq!(state(&g).await, finished(Over::AShift, 2), "taken: {taken}");
        g.tax.assert_nothing_registered_twice();
    }
}

/// The confirmation page of the button says what the press will do here: a NEW END of the session —
/// not the page of a held document, which there is none of. It changes nothing by itself.
#[tokio::test]
async fn the_confirmation_of_the_button_speaks_of_a_new_end() {
    use admin_ui_common::{post, send, visible_text};
    for over in BOTH {
        let g = end_refused(over, -14).await;
        let router = admin_router(&g, runner(&g));
        let (cookie, csrf) = operator_actions_common::sign_in(&router).await;
        let action = format!("/kasa/{FN}/obsluhovuvannia/retry-delivery");
        let asked = post(&action, Some(&cookie), &[("csrf", csrf.as_str())]);
        let confirm = send(&router, asked).await;
        assert_eq!(confirm.status.as_u16(), 200, "{}", confirm.body);
        let text = visible_text(&confirm.body);
        let new_end = "Каса надішле нове завершення сесії";
        assert!(text.contains(new_end), "{over:?}: {text}");
        let held = "Служба спершу запитає в податковій її останній документ";
        assert!(!text.contains(held), "{over:?}: {text}");
        assert_eq!(state(&g).await, refused(over, 1), "{over:?}");
    }
}

// ─── the drain by itself ──────────────────────────────────────────────────────

/// An END refused with any code before it had a number (here `-5`): the shift is left alone and
/// nobody is called by a stop — the status and the page show it. And no spin: half an hour of every
/// loop makes no document, asks and sends nothing and writes no row.
#[tokio::test]
async fn a_refused_end_leaves_the_shift_alone_and_the_drain_does_not_spin() {
    for over in BOTH {
        let g = end_refused(over, -5).await;
        assert!(audit_rows(g.app.db(), HALTED).await.is_empty(), "{over:?}");
        let rows = audit_rows(g.app.db(), REASON).await;
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].1["wire_status_code"], -5, "{rows:?}");
        assert_eq!(rows[0].1["attempt"], 1, "{rows:?}");
        assert_eq!(shown(&g).await, (vec![REASON.to_string()], Some(-5)));

        let before = (spent(&g).await, dead_ends(g.app.db()).await);
        minutes(&g, 30).await;
        assert_eq!(state(&g).await, refused(over, 1), "{over:?}");
        let after = (spent(&g).await, dead_ends(g.app.db()).await);
        assert_eq!(after, before, "{over:?}");
    }
}

/// Nobody presses anything: the drain makes the next END an hour after the refusal — by the refused
/// row's own time, which a restart does not move — and not a minute before.
#[tokio::test]
async fn the_drain_makes_the_next_end_an_hour_later_and_not_before() {
    for over in BOTH {
        let g = end_refused(over, -14).await;
        end_refused_ago(g.app.db(), HOUR - 60).await;
        let dead = dead_ends(g.app.db()).await;
        let sends = g.tax.sends();
        one_drain(&g).await;
        let g = g.restart().await;
        one_drain(&g).await;
        assert_eq!(state(&g).await, refused(over, 1), "{over:?}: too early");
        assert_eq!(dead_ends(g.app.db()).await, dead, "{over:?}: the restart");
        assert_eq!(g.tax.sends(), sends, "{over:?}");
        assert_eq!(shown(&g).await.0, [REASON], "{over:?}: after the restart");

        end_refused_ago(g.app.db(), HOUR).await;
        one_drain(&g).await;
        assert_eq!(state(&g).await, finished(over, 2), "{over:?}");
        it_works(&g, over).await;
    }
}

/// The cause stays: five ENDs in all, an hour apart, then one row that says so and nothing more —
/// and the person's press still closes the session once the cause is gone.
#[tokio::test]
async fn the_drain_makes_five_ends_and_leaves_the_rest_to_a_person() {
    let over = Over::AShift;
    let g = end_refused(over, -14).await;
    let pool = g.app.db();
    for ends in 2..=5 {
        end_refused_ago(g.app.db(), HOUR).await;
        g.tax.reject_send_with(0, -14);
        one_drain(&g).await;
        assert_eq!(state(&g).await, refused(over, ends));
        assert!(audit_rows(pool, EXHAUSTED).await.is_empty(), "{ends}");
        one_drain(&g).await;
        assert_eq!(state(&g).await, refused(over, ends), "the hour begins anew");
    }
    let attempts: Vec<i64> = audit_rows(pool, REASON)
        .await
        .iter()
        .map(|(_, row)| row["attempt"].as_i64().unwrap())
        .collect();
    assert_eq!(attempts, [1, 2, 3, 4, 5]);

    let sends = g.tax.sends();
    for _ in 0..3 {
        end_refused_ago(g.app.db(), 25 * HOUR).await;
        minutes(&g, 2).await;
    }
    assert_eq!(state(&g).await, refused(over, 5));
    assert_eq!(audit_rows(pool, EXHAUSTED).await.len(), 1, "said once");
    assert_eq!(g.tax.sends(), sends);
    assert_eq!(shown(&g).await.0, [REASON]);

    assert_eq!(press(&g).await.exit_code, 0);
    assert_eq!(state(&g).await, finished(over, 6));
    it_works(&g, over).await;
}

/// The process dies in the middle of the second attempt — signing it, inside its send with the
/// request lost, inside its send with the document taken: started again, the gateway meets the SAME
/// attempt and finishes it. No third END.
#[tokio::test]
async fn a_death_inside_an_attempt_meets_the_same_attempt_again() {
    const NOT_SIGNED: &str = "CREATE TRIGGER test_the_end_is_not_signed \
         BEFORE UPDATE ON fiscal_documents \
         WHEN NEW.doc_type = 'OFFLINE_SESSION_END' AND NEW.state = 'SIGNED' \
         BEGIN SELECT RAISE(ABORT, 'test: the process dies here'); END";
    for died_in in ["signing", "send", "answer"] {
        let g = end_refused(Over::AShift, -14).await;
        end_refused_ago(g.app.db(), HOUR).await;
        if died_in == "signing" {
            let pool = g.app.db();
            sqlx::query(NOT_SIGNED).execute(pool).await.unwrap();
            one_drain(&g).await;
            sqlx::query("DROP TRIGGER test_the_end_is_not_signed")
                .execute(pool)
                .await
                .unwrap();
        } else {
            g.tax.die_in_send(0, died_in == "answer");
            let died = AssertUnwindSafe(one_drain(&g)).catch_unwind().await;
            assert!(died.is_err(), "{died_in}: it went down inside the call");
        }
        let ends: Vec<String> = sqlx::query_scalar(
            "SELECT state FROM fiscal_documents WHERE doc_type = 'OFFLINE_SESSION_END' \
             ORDER BY lnd",
        )
        .fetch_all(g.app.db())
        .await
        .unwrap();
        assert_eq!(ends.len(), 2, "{died_in}: {ends:?}");
        assert_eq!(ends[0], "REJECTED", "{died_in}");

        let g = g.restart().await;
        minutes(&g, 5).await;
        assert_eq!(state(&g).await, finished(Over::AShift, 2), "{died_in}");
        g.tax.assert_nothing_registered_twice();
        it_works(&g, Over::AShift).await;
    }
}

/// A later outage of the same shift: its session has its own END and its own attempts — counted
/// from one, and the first session's refused END is nothing to it.
#[tokio::test]
async fn a_later_sessions_end_is_not_confused_with_the_firsts_attempts() {
    let g = end_refused(Over::AShift, -14).await;
    assert_eq!(press(&g).await.exit_code, 0);
    prro::admin::go_offline(g.app.db(), FN, "the link is lost again")
        .await
        .unwrap();
    issue(&g, CASHIER_A, "SELL", "off-2", CASH_SALE).await;
    link_back(&g).await;
    g.tax.reject_send_with(2, -14);
    one_drain(&g).await;
    let closed = finished(Over::AShift, 2);
    let (_, documents) = closed.split_once("ONLINE | CLOSED | ").unwrap();
    let again = format!("{documents} 6:OFFLINE_SESSION_BEGIN:ACK 7:SELL:ACK");
    assert_eq!(
        state(&g).await,
        format!("GOING_ONLINE | CLOSED DRAINING | {again} 8:OFFLINE_SESSION_END:REJECTED")
    );
    let rows = audit_rows(g.app.db(), REASON).await;
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!(rows[1].1["attempt"], 1, "{rows:?}");
    assert_ne!(rows[0].0, rows[1].0, "each its own session's");

    end_refused_ago(g.app.db(), HOUR).await;
    one_drain(&g).await;
    let ended = "8:OFFLINE_SESSION_END:REJECTED 9:OFFLINE_SESSION_END:ACK";
    assert_eq!(
        state(&g).await,
        format!("ONLINE | CLOSED CLOSED | {again} {ended}")
    );
}

// ─── the END the cashier's key did not sign ───────────────────────────────────

const NOT_SIGNED: &str = "OFFLINE_SESSION_END_NOT_SIGNED";
const NOT_SIGNED_LINE: &str = "Ключ касира не підписав завершення офлайн-сесії";

fn unsigned(over: Over, ends: usize) -> String {
    refused(over, ends).replace("REJECTED", "ABORTED")
}

/// The session's END about to be sent, the cashier's key not signing any more; the healthy keys are
/// given back with it.
async fn the_key_fails(mut g: Gateway) -> (Gateway, Arc<BindingsRegistry>) {
    let healthy = g.registry.clone();
    g.registry = broken_key::registry(&g).await;
    (g, healthy)
}

/// …and one drain has met it: the END minted, not signed.
async fn end_not_signed(over: Over) -> (Gateway, Arc<BindingsRegistry>) {
    let (g, healthy) = the_key_fails(the_end_is_next(over).await).await;
    one_drain(&g).await;
    assert_eq!(state(&g).await, unsigned(over, 1), "{over:?}: not signed");
    (g, healthy)
}

/// The END the key does not sign is over at once: the document `ABORTED`, its request closed, one
/// row that says why, nothing sent, nothing else moved — the session, the shift, the mode ([`state`]),
/// the chain's seed — and it is shown as what it is, not as a refusal of the tax service. The key
/// works a moment later: the very next drain tick, with no clock moved, makes the next END, which it
/// signs, and closes the session.
#[tokio::test]
async fn an_end_the_key_does_not_sign_is_over_and_the_next_tick_over_a_working_key_makes_another() {
    for (over, backlog) in [(Over::AShift, 2), (Over::NoShift, 1)] {
        let (mut g, healthy) = the_key_fails(the_end_is_next(over).await).await;
        let pool = g.app.db().clone();
        let before = spent(&g).await;
        one_drain(&g).await;
        assert_eq!(state(&g).await, unsigned(over, 1), "{over:?}");
        let after = spent(&g).await;
        assert_eq!(after.0, before.0 + 1, "{over:?}: the number is spent");
        assert_eq!(after.1, before.1 + backlog, "{over:?}: no END was sent");
        assert_eq!(after.4, before.4, "{over:?}: the seed");
        assert!(audit_rows(&pool, HALTED).await.is_empty(), "{over:?}");
        assert!(audit_rows(&pool, REASON).await.is_empty(), "{over:?}");
        let (document, request): (String, String) = sqlx::query_as(
            "SELECT lower(hex(d.document_id)), i.status FROM fiscal_documents d \
             JOIN ingress_inbox i ON i.request_id = d.request_id \
             WHERE d.doc_type = 'OFFLINE_SESSION_END'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(request, "REJECTED", "{over:?}: the END's request is closed");
        let session: String =
            sqlx::query_scalar("SELECT lower(hex(offline_session_id)) FROM offline_sessions")
                .fetch_one(&pool)
                .await
                .unwrap();
        let rows = audit_rows(&pool, NOT_SIGNED).await;
        assert_eq!(rows.len(), 1, "{rows:?}");
        let (entity, said) = &rows[0];
        assert_eq!(entity, &session);
        assert_eq!(said["offline_session_id"], session.as_str(), "{said}");
        assert_eq!(said["document_id"], document.as_str(), "{said}");
        assert_eq!(
            (said["attempt"].as_i64(), said["lnd"].as_i64()),
            (Some(1), Some(4)),
            "{said}"
        );
        let error = said["error"].as_str().unwrap_or_default();
        assert!(!error.is_empty(), "the signer's own words: {said}");
        assert_eq!(shown(&g).await, (vec![NOT_SIGNED.to_string()], None));
        let on_page = page(&g).await;
        assert!(on_page.contains(NOT_SIGNED_LINE), "{on_page}");
        assert!(on_page.contains("Передати ще раз…"), "{on_page}");
        assert!(!on_page.contains("ДПС відмовила"), "{on_page}");

        assert!(!on_page.contains("раз на годину"), "{on_page}");

        g.registry = healthy;
        one_drain(&g).await;
        let closed = finished(over, 2).replace("REJECTED", "ABORTED");
        assert_eq!(state(&g).await, closed, "{over:?}");
        assert_eq!(shown(&g).await, (vec![], None), "{over:?}");
        assert!(!page(&g).await.contains(NOT_SIGNED_LINE), "{over:?}");
        it_works(&g, over).await;
        g.tax.assert_nothing_registered_twice();
    }
}

/// The key goes on failing — half an hour of every loop, and a day after the END died: no other END,
/// no number spent, nothing asked or sent, no row, the reason shown as it was. It works again: the next
/// tick closes the session over END 2.
#[tokio::test]
async fn while_the_key_keeps_failing_no_end_is_made_and_no_row_is_written() {
    for over in BOTH {
        let (mut g, healthy) = end_not_signed(over).await;
        let pool = g.app.db().clone();
        let before = spent(&g).await;
        minutes(&g, 30).await;
        end_refused_ago(&pool, 25 * HOUR).await;
        one_drain(&g).await;
        assert_eq!(state(&g).await, unsigned(over, 1), "{over:?}");
        assert_eq!(spent(&g).await, before, "{over:?}: nothing was spent");
        assert_eq!(audit_rows(&pool, NOT_SIGNED).await.len(), 1, "{over:?}");
        assert_eq!(shown(&g).await, (vec![NOT_SIGNED.to_string()], None));

        g.registry = healthy;
        one_drain(&g).await;
        let closed = finished(over, 2).replace("REJECTED", "ABORTED");
        assert_eq!(state(&g).await, closed, "{over:?}");
        it_works(&g, over).await;
    }
}

/// A key that signs shortens nothing for an END the TAX SERVICE refused, also after one nobody signed:
/// it waits its hour.
#[tokio::test]
async fn a_refused_end_waits_its_hour_over_a_key_that_signs() {
    for over in BOTH {
        let (mut g, healthy) = end_not_signed(over).await;
        g.registry = healthy;
        g.tax.reject_send_with(0, -14);
        one_drain(&g).await;
        let waits = unsigned(over, 1) + " 5:OFFLINE_SESSION_END:REJECTED";
        assert_eq!(state(&g).await, waits, "{over:?}: the second is refused");

        let before = spent(&g).await;
        minutes(&g, 30).await;
        end_refused_ago(g.app.db(), HOUR - 60).await;
        one_drain(&g).await;
        assert_eq!(state(&g).await, waits, "{over:?}: too early");
        assert_eq!(spent(&g).await, before, "{over:?}: nothing meanwhile");

        end_refused_ago(g.app.db(), HOUR).await;
        one_drain(&g).await;
        let closed = with_ends(over, "ONLINE", "CLOSED", 1, "ABORTED")
            + " 5:OFFLINE_SESSION_END:REJECTED 6:OFFLINE_SESSION_END:ACK";
        assert_eq!(state(&g).await, closed, "{over:?}");
        it_works(&g, over).await;
    }
}

/// The key signs whatever it is asked but the END: five ENDs in all, one a tick, then one row that says
/// so and nothing more — also once the key signs the END — and a person's press closes the session.
#[tokio::test]
async fn five_ends_the_key_does_not_sign_are_all_the_drain_makes() {
    let over = Over::AShift;
    let mut g = the_end_is_next(over).await;
    let healthy = g.registry.clone();
    g.registry = broken_key::registry_failing_the_end(&g).await;
    let pool = g.app.db().clone();
    let pool = &pool;
    one_drain(&g).await;
    assert_eq!(state(&g).await, unsigned(over, 1));
    let sends = g.tax.sends();
    for ends in 2..=5 {
        assert!(audit_rows(pool, EXHAUSTED).await.is_empty(), "{ends}");
        one_drain(&g).await;
        assert_eq!(state(&g).await, unsigned(over, ends));
    }
    let attempts: Vec<i64> = audit_rows(pool, NOT_SIGNED)
        .await
        .iter()
        .map(|(_, row)| row["attempt"].as_i64().unwrap())
        .collect();
    assert_eq!(attempts, [1, 2, 3, 4, 5]);
    for keys in [g.registry.clone(), healthy] {
        g.registry = keys;
        end_refused_ago(pool, 25 * HOUR).await;
        minutes(&g, 3).await;
    }
    assert_eq!(state(&g).await, unsigned(over, 5));
    assert_eq!(audit_rows(pool, EXHAUSTED).await.len(), 1, "said once");
    assert_eq!(g.tax.sends(), sends, "no END was sent");
    assert_eq!(shown(&g).await.0, [NOT_SIGNED]);

    assert_eq!(press(&g).await.exit_code, 0);
    let closed = finished(over, 6).replace("REJECTED", "ABORTED");
    assert_eq!(state(&g).await, closed);
}

/// A person presses while the key does not sign: said by name, as often as it is pressed, the new END
/// over like the first — and, the key in order, the press makes the END the tax service takes.
#[tokio::test]
async fn a_press_over_a_key_that_does_not_sign_says_so_and_works_once_it_does() {
    for over in BOTH {
        let (mut g, healthy) = end_not_signed(over).await;
        let sends = g.tax.sends();
        for ends in 2..=7 {
            let report = press(&g).await;
            assert_refused(&report, 75, "SESSION_END_NOT_SIGNED");
            let said = report.stderr.join("\n");
            assert!(said.contains("press again once it works"), "{said}");
            assert!(!said.contains("ensure_end"), "{said}");
            assert_eq!(state(&g).await, unsigned(over, ends), "{over:?}");
        }
        assert_eq!(g.tax.sends(), sends, "{over:?}: nothing left");
        let ordered = audit_rows(g.app.db(), "OPERATOR_DELIVERY_RETRY").await;
        assert_eq!(ordered.len(), 6, "{ordered:?}");
        for (_, row) in &ordered {
            assert!(row["wire_status_code"].is_null(), "no code: {row}");
        }

        g.registry = healthy;
        assert_eq!(press(&g).await.exit_code, 0, "{over:?}");
        let closed = finished(over, 8).replace("REJECTED", "ABORTED");
        assert_eq!(state(&g).await, closed, "{over:?}");
        it_works(&g, over).await;
    }
}

/// The reason named is the LAST END's: refused by the tax service, then not signed, then refused
/// again; none once an END stands.
#[tokio::test]
async fn the_reason_shown_is_the_last_ends() {
    let (mut g, healthy) = the_key_fails(end_refused(Over::AShift, -14).await).await;
    assert_eq!(shown(&g).await, (vec![REASON.to_string()], Some(-14)));

    assert_refused(&press(&g).await, 75, "SESSION_END_NOT_SIGNED");
    assert_eq!(shown(&g).await, (vec![NOT_SIGNED.to_string()], None));
    assert!(page(&g).await.contains(NOT_SIGNED_LINE));

    g.registry = healthy;
    g.tax.reject_send_with(0, -14);
    assert_refused(&press(&g).await, 65, "DELIVERY_RETRY_END_REFUSED_AGAIN");
    assert_eq!(shown(&g).await, (vec![REASON.to_string()], Some(-14)));
    assert!(page(&g).await.contains(&page_line(-14)));

    assert_eq!(press(&g).await.exit_code, 0);
    assert_eq!(shown(&g).await, (vec![], None));
    let ends = "4:OFFLINE_SESSION_END:REJECTED 5:OFFLINE_SESSION_END:ABORTED \
                6:OFFLINE_SESSION_END:REJECTED 7:OFFLINE_SESSION_END:ACK";
    let stands = state(&g).await;
    assert!(stands.ends_with(ends), "{stands}");
}

/// The process died signing the END: a start does nothing to it (`PREPARED` stands), and the drain's
/// next tick goes on with the SAME attempt — over a key that does not sign it is over too, it does not
/// rest `PREPARED` for good.
#[tokio::test]
async fn an_end_left_unsigned_by_a_dead_process_is_over_once_the_key_fails_it() {
    const DIES: &str = "CREATE TRIGGER test_the_process_dies \
         BEFORE UPDATE ON fiscal_documents \
         WHEN NEW.doc_type = 'OFFLINE_SESSION_END' AND NEW.state = 'SIGNED' \
         BEGIN SELECT RAISE(ABORT, 'test: the process dies here'); END";
    let over = Over::AShift;
    let g = the_end_is_next(over).await;
    sqlx::query(DIES).execute(g.app.db()).await.unwrap();
    one_drain(&g).await;
    sqlx::query("DROP TRIGGER test_the_process_dies")
        .execute(g.app.db())
        .await
        .unwrap();
    let g = g.restart().await;
    // Not [`state`]: until the drain's next tick the oracle rightly calls a `PREPARED` one stuck.
    let left: Vec<String> = sqlx::query_scalar(
        "SELECT state FROM fiscal_documents WHERE doc_type = 'OFFLINE_SESSION_END'",
    )
    .fetch_all(g.app.db())
    .await
    .unwrap();
    assert_eq!(left, ["PREPARED"], "the start leaves it");
    assert_eq!(node_mode(g.app.db()).await, "GOING_ONLINE");
    assert!(shown(&g).await.0.is_empty(), "it stands");

    let (mut g, healthy) = the_key_fails(g).await;
    one_drain(&g).await;
    assert_eq!(state(&g).await, unsigned(over, 1));
    let rows = audit_rows(g.app.db(), NOT_SIGNED).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].1["attempt"], 1, "{rows:?}");
    g.registry = healthy;
    assert_eq!(press(&g).await.exit_code, 0);
    let closed = finished(over, 2).replace("REJECTED", "ABORTED");
    assert_eq!(state(&g).await, closed);
}

/// An END left `PREPARED` for longer than the inbox reaper's threshold (several ticks could not write
/// its signature) — the reaper, as the supervisor runs it in the live service and at a start, passes
/// its request by: the document is on its way, and the request stays the drain's to close. So the tick
/// whose key does not sign ends in order, the END `ABORTED` with its one row — never an error on every
/// tick over an END that rests `PREPARED`.
#[tokio::test]
async fn an_old_unsigned_end_the_reaper_passed_by_is_over_once_the_key_fails_it() {
    use prro::services::reconciliation::inbox_reaper::{
        sweep, sweep_at_start, ReaperSummary, REAPER_STALE_THRESHOLD,
    };
    const NOT_WRITTEN: &str = "CREATE TRIGGER test_the_signature_is_not_written \
         BEFORE UPDATE ON fiscal_documents \
         WHEN NEW.doc_type = 'OFFLINE_SESSION_END' AND NEW.state = 'SIGNED' \
         BEGIN SELECT RAISE(ABORT, 'test: the signature is not written'); END";
    const END_AND_REQUEST: &str = "SELECT d.state, i.status FROM fiscal_documents d \
         JOIN ingress_inbox i ON i.request_id = d.request_id \
         WHERE d.doc_type = 'OFFLINE_SESSION_END'";
    let over = Over::AShift;
    let g = the_end_is_next(over).await;
    sqlx::query(NOT_WRITTEN).execute(g.app.db()).await.unwrap();
    for _ in 0..3 {
        one_drain(&g).await;
    }
    sqlx::query("DROP TRIGGER test_the_signature_is_not_written")
        .execute(g.app.db())
        .await
        .unwrap();
    let older = REAPER_STALE_THRESHOLD.as_secs() + 60;
    let aged = sqlx::query(
        "UPDATE ingress_inbox SET received_at = datetime('now', ?) \
         WHERE operation_type = 'OFFLINE_SESSION_END'",
    )
    .bind(format!("-{older} seconds"))
    .execute(g.app.db())
    .await
    .unwrap();
    assert_eq!(aged.rows_affected(), 1, "one END");

    let passed_by = ReaperSummary {
        scanned: 1,
        in_flight_skipped: 1,
        ..ReaperSummary::default()
    };
    let live = sweep(g.app.db(), Some(REAPER_STALE_THRESHOLD)).await;
    assert_eq!(live.unwrap(), passed_by, "the live service's reaper");
    let g = g.restart().await;
    let at_start = sweep_at_start(g.app.db()).await;
    assert_eq!(at_start.unwrap(), passed_by, "the start's reaper");
    let left: Vec<(String, String)> = sqlx::query_as(END_AND_REQUEST)
        .fetch_all(g.app.db())
        .await
        .unwrap();
    assert_eq!(left, [("PREPARED".into(), "PROCESSING".into())]);

    let (g, _) = the_key_fails(g).await;
    let broken = broken_key::signing(CASHIER_A);
    let sign = fn_sign();
    let view = RuntimeView {
        dps: &*g.tax,
        signing_ctx: &broken,
        fn_sign: &sign,
    };
    let ran = g.app.drain_offline_backlog_with(FN, &view).await;
    assert!(ran.is_ok(), "the tick ends in order: {ran:?}");
    one_drain(&g).await;
    assert_eq!(state(&g).await, unsigned(over, 1));
    let over_now: Vec<(String, String)> = sqlx::query_as(END_AND_REQUEST)
        .fetch_all(g.app.db())
        .await
        .unwrap();
    assert_eq!(over_now, [("ABORTED".into(), "REJECTED".into())]);
    let rows = audit_rows(g.app.db(), NOT_SIGNED).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].1["attempt"], 1, "{rows:?}");
}

// ─── the oracle ───────────────────────────────────────────────────────────────

/// Two ENDs of one session that both stand are a breach; two dead ones, or a dead one and a
/// standing one, are not (every state above is clean). CRAFTED: the refused one is made `SENT`.
#[tokio::test]
async fn the_oracle_flags_two_standing_ends_of_one_session() {
    let g = end_refused(Over::AShift, -14).await;
    assert_eq!(press(&g).await.exit_code, 0);
    let pool = g.app.db();
    let first_key: String = sqlx::query_scalar(
        "SELECT i.idempotency_key FROM ingress_inbox i JOIN fiscal_documents d \
         ON d.request_id = i.request_id WHERE d.lnd = 4",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE fiscal_documents SET state = 'SENT', server_fiscal_no = 'DPS-TWICE' WHERE lnd = 4",
    )
    .execute(pool)
    .await
    .unwrap();
    let doubled = Violation::SeveralStandingSessionEnds {
        fiscal_number: FN.into(),
        first_key,
        count: 2,
    };
    let found = scan(pool).await.unwrap();
    assert!(found.contains(&doubled), "{found:?}");
}
