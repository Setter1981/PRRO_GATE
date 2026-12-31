//! Which request of a cash program still leaves an offline session holding its BEGIN alone: the
//! BEGIN issued, the document it was issued for refused behind it.
//!
//! A shift opening that names no cashier did, until a missing cashier was filled in (operator's
//! decision 2026-12-29, bd `PRRO_GATE-52qe`): now it is issued. A Z that names another ordinary
//! cashier still does: whose Z may close the shift is judged after the BEGIN is made. The shift is
//! OPEN then; over a closed register no request is known to do it.

mod admin_ui_common;
mod common;
mod drain_stop_common;

use drain_stop_common::*;
use prro::db::invariant_scan::assert_clean;
use prro::db::models::enums::Protocol;
use prro::db::models::ids::DriverId;
use prro::runtime::ingress::handler::handle_command;
use sqlx::SqlitePool;

/// `(type, state, cashier)` of every document of the register's offline session, oldest first.
async fn of_the_session(pool: &SqlitePool) -> Vec<(String, String, Option<String>)> {
    sqlx::query_as(
        "SELECT doc_type, state, signed_by_cashier_id FROM fiscal_documents \
         WHERE offline_session_id IS NOT NULL ORDER BY lnd",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

fn issued(doc_type: &str, cashier: Option<&str>) -> (String, String, Option<String>) {
    (
        doc_type.into(),
        "OFFLINE_LOCAL_ACK".into(),
        cashier.map(str::to_string),
    )
}

async fn documents(pool: &SqlitePool) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM fiscal_documents")
        .fetch_one(pool)
        .await
        .unwrap()
}

/// The first request of the offline session is a Z by a cashier who did not open the shift and is
/// no senior: refused by name, and the session is left with one BEGIN and nothing else. Asked again
/// under a new key: refused the same, still one BEGIN.
#[tokio::test]
async fn a_z_by_another_ordinary_cashier_leaves_the_begin_alone() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "open", NO_GOODS).await;
    go_offline(&g, 10).await;
    assert_eq!(of_the_session(pool).await, [], "fixture: no BEGIN yet");
    let before = documents(pool).await;

    for idem in ["z-by-another", "z-by-another-again"] {
        let answer = drive(&g, CASHIER_B, "Z_REPORT", idem, NO_GOODS).await;
        assert_eq!(
            (answer.status, answer.code.as_str()),
            (422, "SHIFT_CLOSE_BY_OTHER_CASHIER"),
            "{idem}: {answer:?}"
        );
        assert_eq!(
            of_the_session(pool).await,
            [issued("OFFLINE_SESSION_BEGIN", None)],
            "{idem}: the BEGIN alone"
        );
        assert_eq!(documents(pool).await, before + 1, "{idem}: and no other");
        assert_eq!(projection(pool).await.0, "OPENED", "{idem}: the shift");
    }
    assert_clean(pool).await;
}

/// Its twin: a shift opening that names nobody, on a register with a primary cashier, is his and is
/// issued behind the BEGIN: no BEGIN is left alone.
#[tokio::test]
async fn an_opening_without_a_cashier_is_issued_behind_the_begin() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    go_offline(&g, 10).await;
    let body = format!(
        r#"{{"schema_version":"1.0","fiscal_number":"{FN}","command_type":"SHIFT_OPEN","idempotency_key":"nobody","payload":{NO_GOODS}}}"#
    );
    let answer = handle_command(
        &serde_json::from_str(&body).unwrap(),
        FN,
        DriverId::new("drv-test").unwrap(),
        Protocol::Rest,
        pool,
        g.app.db_secure(),
        &*g.wp,
    )
    .await;
    assert_eq!(answer.http_status, 200, "issued");
    assert_eq!(
        of_the_session(pool).await,
        [
            issued("OFFLINE_SESSION_BEGIN", None),
            issued("SHIFT_OPEN", Some(CASHIER_A)),
        ]
    );
    assert_eq!(projection(pool).await.0, OLPD);
    assert_clean(pool).await;
}
