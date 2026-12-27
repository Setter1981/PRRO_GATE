//! A register moved to `GOING_ONLINE` inside the drain's back-off window is drained once, not left
//! refusing sales (bd `PRRO_GATE-65ft`). An interrupted drain sent the register `OFFLINE`, where it
//! sells, and its back-off window (up to half an hour) stays open; somebody then moves it to
//! `GOING_ONLINE` ("go online"), where every sale is refused `NODE_GOING_ONLINE` and which only the
//! drain leaves. The scheduled drain's next tick runs ONCE for such a register instead of being
//! skipped. A register the interrupt never sent `OFFLINE` (a classic hold) keeps its back-off.
//!
//! The real scheduled drain tick and return-online probe tick of the supervisor
//! (`runtime::supervisor::*_for_testing`) over the real ingress, write path and drain, a stub tax
//! service (`tests/drain_stop_common`); made-up names; the ledger oracle clean after every step.

mod admin_ui_common;
mod common;
mod drain_stop_common;

use drain_stop_common::*;
use prro::runtime::supervisor::{drain_tick_for_testing, probe_tick_for_testing};
use sqlx::SqlitePool;

const INTERRUPTED: &str = "OFFLINE_DRAIN_INTERRUPTED";
const SKIPPED_NOT_GOING_ONLINE: &str = "OFFLINE_DRAIN_SKIPPED_NOT_GOING_ONLINE";
const MINUTE: std::time::Duration = std::time::Duration::from_secs(60);

/// The ledger oracle: clean.
async fn clean(pool: &SqlitePool) {
    prro::db::invariant_scan::assert_clean(pool).await;
}

/// One scheduled drain pass of the supervisor (its real `drain_tick`).
async fn supervisor_drain(g: &Gateway) {
    drain_tick_for_testing(&g.app, &g.registry, &[FN.to_string()]).await;
}

/// One pass of the supervisor's return-online probe loop (its real `probe_tick`).
async fn supervisor_probe(g: &Gateway) {
    probe_tick_for_testing(&g.app, &g.registry, &[FN.to_string()]).await;
}

/// What the tax service has seen: `(sends, lastChk questions)`.
fn wire(g: &Gateway) -> (usize, usize) {
    (g.tax.sends(), g.tax.last_chks())
}

/// A person presses "go online" (the page's entrance: the button's name in the actor column).
async fn press_go_online(g: &Gateway) {
    let pool = g.app.db();
    prro::admin::go_online_by(pool, FN, "the link is back, they say", Some("a-person"))
        .await
        .expect("GO_ONLINE");
    assert_eq!(node_mode(pool).await, "GOING_ONLINE", "moved by the press");
}

/// A sale refused because the register is `GOING_ONLINE`.
async fn refused_going_online(g: &Gateway, idem: &str) {
    let refused = drive(g, CASHIER_A, "SELL", idem, CASH_SALE).await;
    assert_eq!(refused.code, "NODE_GOING_ONLINE", "{idem}: {refused:?}");
}

/// A shift opened online, the link lost, three sales made offline, the link back; the drain's first
/// tick (an explicit one: it touches no back-off) sent the session's BEGIN, whose confirmation does
/// not show yet: the BEGIN `SENT`, the register `GOING_ONLINE`, the session `DRAINING`, no window.
async fn begin_sent_not_yet_confirmed() -> Gateway {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
    go_offline(&g, 20).await;
    for i in 1..=3 {
        let idem = format!("offline-sell-{i}");
        issue(&g, CASHIER_A, "SELL", &idem, CASH_SALE).await;
    }
    link_back(&g).await;
    g.tax.last_chk_without_receipt(true);
    let summary = drain_tick(&g).await.expect("the drain's first tick");
    assert_eq!(summary.held_at_sent(), 1, "fixture: the BEGIN rests SENT");
    g.tax.last_chk_without_receipt(false);
    assert_eq!(node_mode(pool).await, "GOING_ONLINE", "fixture");
    assert!(g.app.drain_due(FN).await, "fixture: no window");
    clean(pool).await;
    g
}

/// [`begin_sent_not_yet_confirmed`], then the link goes down and the scheduled drain is
/// interrupted: `OFFLINE`, the session `OPEN`, the back-off window open.
async fn interrupted() -> Gateway {
    let g = begin_sent_not_yet_confirmed().await;
    g.tax.last_chk_down(true);
    supervisor_drain(&g).await;
    offline_after_interrupts(&g, 1).await;
    g
}

/// The register stands `OFFLINE` in the same open session after `count` interrupts, the drain's
/// back-off window open.
async fn offline_after_interrupts(g: &Gateway, count: usize) {
    let pool = g.app.db();
    assert_eq!(
        node_mode(pool).await,
        "OFFLINE",
        "after {count} interrupt(s)"
    );
    assert_eq!(session_states(pool).await, vec!["OPEN"]);
    assert_eq!(audit_rows(pool, INTERRUPTED).await.len(), count);
    assert!(!g.app.drain_due(FN).await, "the back-off window is open");
    clean(pool).await;
}

/// The next tick inside the window is skipped: nothing asked, nothing sent, the mode as it was.
async fn a_tick_is_skipped(g: &Gateway) {
    let pool = g.app.db();
    let (before, mode) = (wire(g), node_mode(pool).await);
    assert!(!g.app.drain_due(FN).await, "inside the window");
    supervisor_drain(g).await;
    assert_eq!(wire(g), before, "the tick is skipped");
    assert_eq!(node_mode(pool).await, mode);
}

/// Everything delivered: `ONLINE`, the session closed, `sales` offline sales confirmed, nothing
/// registered twice.
async fn delivered(g: &Gateway, sales: usize) {
    let pool = g.app.db();
    assert_eq!(node_mode(pool).await, "ONLINE", "delivered");
    assert_eq!(session_states(pool).await, vec!["CLOSED"]);
    for i in 1..=sales {
        let idem = format!("offline-sell-{i}");
        assert_eq!(doc_state(pool, &idem).await, "ACK", "{idem}");
    }
    g.tax.assert_nothing_registered_twice();
    clean(pool).await;
}

/// 1 and 5. The link still down at the press: sales are refused until the next scheduled drain
/// tick, which asks the tax service once, cannot, and is interrupted again — the register sells
/// offline, and the tick after it is skipped again. A second press inside the new window: the same
/// once more (every interrupt counts, not only the first).
#[tokio::test]
async fn pressed_with_the_link_down_the_register_sells_offline_again_after_one_tick() {
    let g = interrupted().await;
    for press in 1..=2 {
        eprintln!("TRACE press {press}");
        press_go_online(&g).await;
        refused_going_online(&g, &format!("refused-{press}")).await;
        assert!(!g.app.drain_due(FN).await, "pressed inside the window");

        let (sends, asked) = wire(&g);
        supervisor_drain(&g).await;
        assert_eq!(wire(&g), (sends, asked + 1), "the drain ran once: it asked");
        offline_after_interrupts(&g, 1 + press).await;
        let idem = format!("offline-sell-{}", 3 + press);
        issue(&g, CASHIER_A, "SELL", &idem, CASH_SALE).await;

        a_tick_is_skipped(&g).await;
        clean(g.app.db()).await;
    }

    // The window passes with the link back: delivered as always, the sales made meanwhile too.
    g.tax.last_chk_down(false);
    while !g.app.drain_due(FN).await {
        g.app.advance_drain_backoff_for_testing(FN, MINUTE).await;
    }
    supervisor_probe(&g).await;
    delivered(&g, 5).await;
}

/// 2. The link is back at the press: the next tick delivers, inside the window. The ticks that went
/// by between the interrupt and the press (the register `OFFLINE`) did not use the one drain up.
#[tokio::test]
async fn pressed_with_the_link_back_the_next_tick_delivers_inside_the_window() {
    let g = interrupted().await;
    a_tick_is_skipped(&g).await;
    a_tick_is_skipped(&g).await;
    g.tax.last_chk_down(false);
    press_go_online(&g).await;
    assert!(!g.app.drain_due(FN).await, "pressed inside the window");
    supervisor_drain(&g).await;
    delivered(&g, 3).await;
}

/// 3. Control — nobody presses: inside the window the register is left selling offline by both
/// loops, the link back or not; nothing is asked and no drain is entered (not even to be skipped by
/// its mode gate, which would leave its row). The window over, the probe brings the register back.
#[tokio::test]
async fn without_a_press_the_window_holds() {
    let g = interrupted().await;
    let pool = g.app.db();
    let before = wire(&g);
    for link_down in [true, false] {
        g.tax.last_chk_down(link_down);
        a_tick_is_skipped(&g).await;
        supervisor_probe(&g).await;
        offline_after_interrupts(&g, 1).await;
    }
    assert_eq!(wire(&g), before, "nothing asked while OFFLINE");
    assert!(
        audit_rows(pool, SKIPPED_NOT_GOING_ONLINE).await.is_empty(),
        "no drain entered while OFFLINE"
    );
    issue(&g, CASHIER_A, "SELL", "offline-sell-4", CASH_SALE).await;

    g.app.advance_drain_backoff_for_testing(FN, MINUTE).await;
    supervisor_probe(&g).await;
    delivered(&g, 4).await;
}

/// 4. Control — a classic hold: the tax service answers, the document's confirmation does not show
/// yet. The register was never sent `OFFLINE` by an interrupt: `GOING_ONLINE` with the window open,
/// it is paced by the back-off — no drain before the window ends.
#[tokio::test]
async fn a_classic_hold_is_still_paced_by_the_back_off() {
    let g = begin_sent_not_yet_confirmed().await;
    let pool = g.app.db();
    g.tax.last_chk_without_receipt(true);
    supervisor_drain(&g).await;
    assert_eq!(node_mode(pool).await, "GOING_ONLINE", "held as before");
    assert!(audit_rows(pool, INTERRUPTED).await.is_empty(), "fixture");

    g.tax.last_chk_without_receipt(false);
    a_tick_is_skipped(&g).await;
    a_tick_is_skipped(&g).await;
    clean(pool).await;

    g.app.advance_drain_backoff_for_testing(FN, MINUTE).await;
    supervisor_drain(&g).await;
    delivered(&g, 3).await;
}

/// 6. The entrance does not matter: `prro::admin::go_online` (the command line's form) over a pool of
/// its own on the same database file, nothing of this App called. The tick reads the register's row.
#[tokio::test]
async fn pressed_over_another_pool_the_next_tick_drains_too() {
    let g = interrupted().await;
    let other = prro::db::open_pool_no_migrate(&g.cfg.database.db_path)
        .await
        .expect("the other pool");
    prro::admin::go_online(&other, FN, "from the command line")
        .await
        .expect("GO_ONLINE");
    other.close().await;
    assert!(!g.app.drain_due(FN).await, "pressed inside the window");

    let (sends, asked) = wire(&g);
    supervisor_drain(&g).await;
    assert_eq!(wire(&g), (sends, asked + 1), "the drain ran once: it asked");
    offline_after_interrupts(&g, 2).await;
    issue(&g, CASHIER_A, "SELL", "offline-sell-4", CASH_SALE).await;
    clean(g.app.db()).await;
}

/// 6a. A person's press also moves a register that is only on its way offline (`GOING_OFFLINE`, put by
/// hand: nothing in production sets it), and its row says from where.
#[tokio::test]
async fn pressed_on_the_way_offline_the_register_goes_online() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
    go_offline(&g, 10).await;
    issue(&g, CASHIER_A, "SELL", "offline-sell-1", CASH_SALE).await;
    sqlx::query("UPDATE node_state SET mode = 'GOING_OFFLINE' WHERE fiscal_number = ?")
        .bind(FN)
        .execute(pool)
        .await
        .unwrap();
    press_go_online(&g).await;
    let rows = audit_rows(pool, "ADMIN_GO_ONLINE").await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].1["mode_before"], "GOING_OFFLINE", "{rows:?}");
}

/// 7. One drain per interrupt. After the press the tax service answers, but without the
/// confirmation yet: the one drain ends in a classic hold (no interrupt), and from then on the
/// register is paced by the back-off — no second drain inside the window.
#[tokio::test]
async fn a_drain_that_ends_in_a_classic_hold_is_not_repeated_inside_the_window() {
    let g = interrupted().await;
    let pool = g.app.db();
    g.tax.last_chk_down(false);
    g.tax.last_chk_without_receipt(true);
    press_go_online(&g).await;
    let (sends, asked) = wire(&g);
    supervisor_drain(&g).await;
    assert_eq!(wire(&g), (sends, asked + 1), "the drain ran once: it asked");
    assert_eq!(node_mode(pool).await, "GOING_ONLINE", "a classic hold");
    assert_eq!(audit_rows(pool, INTERRUPTED).await.len(), 1);

    a_tick_is_skipped(&g).await;
    a_tick_is_skipped(&g).await;
    clean(pool).await;
}

/// 8. The interrupt is over once a drain has run in its own time: the window passes, the probe
/// brings the register back and its drain ends in a classic hold — the NEW window is kept, not
/// passed over on the strength of the old interrupt.
#[tokio::test]
async fn an_ordinary_drain_after_the_window_ends_the_interrupt() {
    let g = interrupted().await;
    let pool = g.app.db();
    g.tax.last_chk_down(false);
    g.tax.last_chk_without_receipt(true);
    g.app.advance_drain_backoff_for_testing(FN, MINUTE).await;
    supervisor_probe(&g).await;
    assert_eq!(node_mode(pool).await, "GOING_ONLINE", "a classic hold");
    assert_eq!(audit_rows(pool, INTERRUPTED).await.len(), 1);

    a_tick_is_skipped(&g).await;
    clean(pool).await;
}
