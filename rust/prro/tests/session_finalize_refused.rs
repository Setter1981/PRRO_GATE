//! An offline session whose documents are all delivered and which still cannot be closed: the drain's
//! last step is refused on every tick, the register rests `GOING_ONLINE` and sells nothing. The
//! status names it — `OFFLINE_SESSION_FINALIZE_REFUSED` — and the maintenance page says it in one
//! line, for as long as the session waits to be closed and no longer.
//!
//! The state is the one a real ledger can hold (`second_z_after_a_ruled_out_one.rs`): the shift's
//! first Z was ruled "not accepted" by a version that left no mark of it — the mark is taken off here
//! — so the shift, closed offline by its second Z and standing beside the next one, has two live
//! closing documents. Real doors: the ingress, the action runner, the supervisor's drain, the page.

mod admin_ui_common;
mod common;
mod drain_stop_common;
mod operator_actions_common;

use drain_stop_common::*;
use prro::db::invariant_scan::assert_clean;
use prro::operator_actions::{ActionRequest, Entry};
use prro::runtime::supervisor::drain_tick_for_testing;
use sqlx::SqlitePool;

const REASON: &str = "OFFLINE_SESSION_FINALIZE_REFUSED";
const EVENT: &str = "OFFLINE_DRAIN_FINALIZE_REFUSED";
const LINE: &str = "Офлайн-документи передано, але офлайн-сесію не вдається закрити";

/// Whether a person is shown it: the status and the page, which must agree.
async fn shown(g: &Gateway) -> bool {
    use admin_ui_common::{get, send, visible_text};
    let attention = prro::runtime::ingress::server::build_status(g.app.db(), FN, None)
        .await
        .expect("the status")
        .attention;
    let named = attention.iter().any(|reason| reason == REASON);
    let router = admin_router(g, runner(g));
    let (cookie, _csrf) = operator_actions_common::sign_in(&router).await;
    let request = get(&format!("/kasa/{FN}/obsluhovuvannia"), Some(&cookie));
    let r = send(&router, request).await;
    assert_eq!(r.status.as_u16(), 200);
    let page = visible_text(&r.body);
    assert_eq!(page.contains(LINE), named, "{attention:?}\n{page}");
    named
}

/// The first Z's mark, and its number with it: the second Z carries the same one, and only a dead Z
/// may share it (`ux_fd_fn_zrn`, migration 057).
async fn set_the_mark(pool: &SqlitePool, mark: Option<&str>, number: Option<i64>) {
    let changed = sqlx::query(
        "UPDATE fiscal_documents SET chain_superseded_at = ?, z_report_number = ? \
         WHERE fiscal_number = ? AND doc_type = 'Z_REPORT' AND state = ?",
    )
    .bind(mark)
    .bind(number)
    .bind(FN)
    .bind(RMR)
    .execute(pool)
    .await
    .unwrap();
    assert_eq!(changed.rows_affected(), 1);
}

/// One drain tick that is due, as the supervisor's loop runs it.
async fn drain(g: &Gateway) {
    let due = std::time::Duration::from_secs(3600);
    g.app.advance_drain_backoff_for_testing(FN, due).await;
    drain_tick_for_testing(&g.app, &g.registry, &[FN.to_string()]).await;
}

#[tokio::test]
async fn a_session_that_cannot_be_closed_is_shown_until_it_is() {
    let g = gateway(Seam::Open).await;
    let pool = g.app.db();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "open-1", NO_GOODS).await;
    issue_online(&g, CASHIER_A, "SELL", "sale-1", CASH_SALE).await;
    // The first Z never arrives, and is ruled out.
    g.tax.drop_send_in(0);
    drive(&g, CASHIER_A, "Z_REPORT", "z-1", NO_GOODS).await;
    let_the_window_pass(pool).await;
    let request = ActionRequest::ResolveOperatorPending {
        fiscal_number: FN.into(),
        reservation_id: pending_reservation_hex(pool).await,
        resolution: "not-accepted".into(),
        accepted_fiscal_number: None,
        mac_seed: None,
    };
    let ruled = runner(&g)
        .run_in_service(request.parse().unwrap(), Entry::AdminPage)
        .await;
    assert!(ruled.is_ok(), "{ruled:?}");
    // The outage: the second Z, and the next shift beside it.
    go_offline(&g, 20).await;
    issue(&g, CASHIER_A, "SELL", "sale-2", CASH_SALE).await;
    issue(&g, CASHIER_A, "Z_REPORT", "z-2", NO_GOODS).await;
    issue(&g, CASHIER_B, "SHIFT_OPEN", "open-2", NO_GOODS).await;
    issue(&g, CASHIER_B, "SELL", "sale-3", CASH_SALE).await;
    assert_clean(pool).await;
    let (mark, number): (String, Option<i64>) = sqlx::query_as(
        "SELECT chain_superseded_at, z_report_number FROM fiscal_documents \
         WHERE fiscal_number = ? AND chain_superseded_at IS NOT NULL",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap();
    set_the_mark(pool, None, None).await;
    link_back(&g).await;
    assert!(!shown(&g).await, "nothing was refused yet");

    drain(&g).await;
    drain(&g).await;
    assert_eq!(audit_rows(pool, EVENT).await.len(), 1);
    assert_eq!(node_mode(pool).await, "GOING_ONLINE");
    assert_eq!(session_states(pool).await, ["DRAINING"]);
    assert!(shown(&g).await, "refused, and the session still waits");

    // The cause is gone: the drain closes the session, and the row on record says nothing any more.
    set_the_mark(pool, Some(&mark), number).await;
    drain(&g).await;
    assert_eq!(node_mode(pool).await, "ONLINE");
    assert_eq!(session_states(pool).await, ["CLOSED"]);
    assert_eq!(audit_rows(pool, EVENT).await.len(), 1);
    assert!(!shown(&g).await, "closed");
    assert_clean(pool).await;

    // The next outage's session is not the one that was refused.
    go_offline(&g, 0).await;
    issue(&g, CASHIER_B, "SELL", "sale-4", CASH_SALE).await;
    link_back(&g).await;
    assert!(!shown(&g).await, "another session");
}
