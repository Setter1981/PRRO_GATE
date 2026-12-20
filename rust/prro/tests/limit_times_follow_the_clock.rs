//! PRRO_GATE-91b part 1 — the times the offline limits are computed FROM come from the same
//! clock as the `now` they are judged AT.
//!
//! A limit is `now − stamp`: the 36 h session limit `now − offline_sessions.opened_at`, the 168 h
//! month the sessions' `[opened_at, closed_at / aborted_at)` and the gaps between them. `now` was
//! always the injected clock (`TimeBudgetGate::clock`); these stamps were the wall clock — the
//! same thing in production (`SystemClock`), two different things wherever a clock is injected.
//! Each test injects a fixed clock far from the wall clock and reads the stamp back: it is RED
//! the moment its site reads `Utc::now()` again.
//!
//! The sites: the session's `opened_at` (the operator's go-offline, the automatic entry, the
//! session service), `closed_at` (the drain's finalize, the session service), `aborted_at` (the
//! session service; the shift release's is pinned by the fuzzer's
//! `slice3_the_release_aborts_the_session_at_the_gate_clocks_now`), the END's `business_ts` (the
//! drain), and the BEGIN's fallback `business_ts` (`inline.rs` unit test).

mod admin_ui_common;
mod common;
mod console_stand;

use std::sync::Arc;

use console_stand::*;
use prro::db::models::enums::{OfflineSessionState, Protocol};
use prro::db::models::ids::DriverId;
use prro::operator_actions::{ActionOutcome, ActionRunner, OperatorAction};
use prro::runtime::ingress::dto::CanonicalCommand;
use prro::runtime::ingress::handler::{handle_command, IngressBody};
use prro::runtime::ingress::inline_binding::production_write_path_with_clock;
use prro::runtime::ingress::seam::WritePathEntry;
use prro::services::offline_session::OfflineSessionService;
use prro::services::offline_sync::{auto_entry, backlog_drain, return_online_probe};
use prro::services::reconciliation::runtime::RuntimeView;
use prro::services::time_budget::{Clock, EnforcementToggles, FixedClock};
use prro::transports::dps::dto::CheckSignBlob;
use serde_json::{json, Value};

/// The go-offline instant — months before the wall clock, so a stamp taken from the wall clock
/// can never equal it.
const AT_OFFLINE: &str = "2026-06-09T12:00:00Z";
/// The drain instant.
const AT_DRAIN: &str = "2026-06-09T12:10:00Z";

/// `t` as the gateway writes it (`DateTime<Utc>::to_rfc3339`).
fn written(t: &str) -> String {
    FixedClock::from_rfc3339(t).now_utc().to_rfc3339()
}

fn command(command_type: &str, idem: &str, payload: Value) -> CanonicalCommand {
    serde_json::from_value(json!({
        "schema_version": "1.0",
        "fiscal_number": FN,
        "command_type": command_type,
        "idempotency_key": idem,
        "cashier_id": OPENER,
        "department": null,
        "return_check_number": null,
        "payload": payload,
    }))
    .expect("the command parses")
}

async fn answer(s: &Stand, wp: &dyn WritePathEntry, cmd: &CanonicalCommand) -> String {
    let r = handle_command(
        cmd,
        FN,
        DriverId::new(DRIVER).unwrap(),
        Protocol::Rest,
        s.app.db(),
        s.app.db_secure(),
        wp,
    )
    .await;
    match r.body {
        IngressBody::Success(resp) => resp.document_state,
        other => panic!("{}: expected a success, got {other:?}", cmd.idempotency_key),
    }
}

/// The register's shift opened through the write path judged by the clock at `at`, and offline
/// codes for a session.
async fn opened_with_codes(s: &Stand, at: &str) -> Arc<dyn WritePathEntry> {
    let wp = production_write_path_with_clock(
        s.app.clone(),
        s.registry.clone(),
        Arc::new(FixedClock::from_rfc3339(at)),
    );
    let no_goods = json!({"direction": "SALE", "totals": {"sale_kopecks": 0, "return_kopecks": 0}});
    assert_eq!(
        answer(s, wp.as_ref(), &command("SHIFT_OPEN", "open", no_goods)).await,
        "ACK"
    );
    let codes: Vec<String> = (0..10).map(|i| format!("cOde-{i:02}_x")).collect();
    prro::admin::seed_dps_offline_codes(s.db(), FN, &codes)
        .await
        .expect("seed offline codes");
    wp
}

async fn session_times(s: &Stand) -> Vec<(String, String, Option<String>, Option<String>)> {
    sqlx::query_as(
        "SELECT state, opened_at, closed_at, aborted_at FROM offline_sessions \
         WHERE fiscal_number = ? ORDER BY opened_at",
    )
    .bind(FN)
    .fetch_all(s.db())
    .await
    .unwrap()
}

/// The operator's go-offline stamps the session's `opened_at` from the operator actions' clock;
/// the drain stamps the END's `business_ts` and the session's `closed_at` from its own.
#[tokio::test]
async fn the_operators_go_offline_and_the_drain_stamp_the_session_from_their_clocks() {
    let s = stand_with(false).await;
    let wp = opened_with_codes(&s, AT_OFFLINE).await;

    let runner = ActionRunner::command_line(s.app.clone())
        .with_clock(Arc::new(FixedClock::from_rfc3339(AT_OFFLINE)));
    let action = OperatorAction::GoOffline {
        fiscal_number: FN.into(),
        reason: "the link is lost".into(),
    };
    match runner.execute(&action, None).await {
        Ok(ActionOutcome::WentOffline(_)) => {}
        other => panic!("expected the register offline, got {other:?}"),
    }
    let sessions = session_times(&s).await;
    assert_eq!(sessions.len(), 1, "{sessions:?}");
    assert_eq!(
        sessions[0].1,
        written(AT_OFFLINE),
        "opened_at is the operator actions' clock's now"
    );

    let sale = json!({
        "direction": "SALE",
        "goods": [{"name": "Товар", "quantity_milli": 1000, "price_kopecks": 5000,
                   "tax_group_1": 2, "tax_group_2": 0, "article_code": 42}],
        "payments": [{"type": "CASH", "amount_kopecks": 5000}],
        "totals": {"sale_kopecks": 5000, "return_kopecks": 0},
    });
    assert_eq!(
        answer(&s, wp.as_ref(), &command("SELL", "sale-offline", sale)).await,
        "OFFLINE_LOCAL_ACK"
    );

    // The link is back: the probe, then drain passes until ONLINE, every one judged by the
    // drain's clock.
    let b = s.registry.get(FN).expect("binding");
    let fn_sign = CheckSignBlob(vec![0xAB, 0xCD]);
    return_online_probe::run_tick_for_fn(s.db(), b.dps.as_ref(), FN, &fn_sign)
        .await
        .expect("probe tick");
    let view = RuntimeView {
        dps: b.dps.as_ref(),
        signing_ctx: &b.sign_ctx,
        fn_sign: &fn_sign,
    };
    let drain_clock = FixedClock::from_rfc3339(AT_DRAIN);
    let guard = common::drain_test_guard();
    let mut mode = String::new();
    for pass in 0..3 {
        backlog_drain::drain_with_clock(&guard, s.db(), &view, FN, &drain_clock)
            .await
            .unwrap_or_else(|e| panic!("drain pass {pass}: {e:?}"));
        mode = sqlx::query_scalar("SELECT mode FROM node_state WHERE fiscal_number = ?")
            .bind(FN)
            .fetch_one(s.db())
            .await
            .unwrap();
        if mode == "ONLINE" {
            break;
        }
    }
    assert_eq!(
        mode, "ONLINE",
        "fixture: the drain brought the register back"
    );

    let end_ts: String = sqlx::query_scalar(
        "SELECT business_ts FROM fiscal_documents \
         WHERE fiscal_number = ? AND doc_type = 'OFFLINE_SESSION_END'",
    )
    .bind(FN)
    .fetch_one(s.db())
    .await
    .expect("the session's END");
    assert_eq!(
        end_ts,
        written(AT_DRAIN),
        "the END's time is the drain's clock's now"
    );

    let sessions = session_times(&s).await;
    assert_eq!(sessions[0].0, "CLOSED", "{sessions:?}");
    assert_eq!(
        sessions[0].2.as_deref(),
        Some(written(AT_DRAIN).as_str()),
        "closed_at is the drain's clock's now"
    );

    // The BEGIN carries the session's opened_at (unchanged rule) — the operator's clock.
    let begin_ts: String = sqlx::query_scalar(
        "SELECT business_ts FROM fiscal_documents \
         WHERE fiscal_number = ? AND doc_type = 'OFFLINE_SESSION_BEGIN'",
    )
    .bind(FN)
    .fetch_one(s.db())
    .await
    .expect("the session's BEGIN");
    assert_eq!(begin_ts, written(AT_OFFLINE));
}

/// An offline session with no document: the drain closes it locally — `closed_at` from the
/// drain's clock too.
#[tokio::test]
async fn the_drain_closes_an_empty_session_at_its_clocks_now() {
    let s = stand_with(false).await;
    let _wp = opened_with_codes(&s, AT_OFFLINE).await;
    let runner = ActionRunner::command_line(s.app.clone())
        .with_clock(Arc::new(FixedClock::from_rfc3339(AT_OFFLINE)));
    let action = OperatorAction::GoOffline {
        fiscal_number: FN.into(),
        reason: "the link is lost".into(),
    };
    runner.execute(&action, None).await.expect("GO_OFFLINE");
    let b = s.registry.get(FN).expect("binding");
    let fn_sign = CheckSignBlob(vec![0xAB, 0xCD]);
    return_online_probe::run_tick_for_fn(s.db(), b.dps.as_ref(), FN, &fn_sign)
        .await
        .expect("probe tick");
    let view = RuntimeView {
        dps: b.dps.as_ref(),
        signing_ctx: &b.sign_ctx,
        fn_sign: &fn_sign,
    };
    backlog_drain::drain_with_clock(
        &common::drain_test_guard(),
        s.db(),
        &view,
        FN,
        &FixedClock::from_rfc3339(AT_DRAIN),
    )
    .await
    .expect("drain");
    let sessions = session_times(&s).await;
    assert_eq!(sessions.len(), 1, "{sessions:?}");
    assert_eq!(sessions[0].0, "CLOSED", "{sessions:?}");
    assert_eq!(sessions[0].2.as_deref(), Some(written(AT_DRAIN).as_str()));
}

/// The automatic entry into offline stamps `opened_at` from the clock it is handed (the write
/// path's gate clock).
#[tokio::test]
async fn the_automatic_entry_stamps_opened_at_from_its_clock() {
    let s = stand_with(false).await;
    let _wp = opened_with_codes(&s, AT_OFFLINE).await;
    let outcome = auto_entry::enter(
        s.db(),
        &FixedClock::from_rfc3339(AT_OFFLINE),
        EnforcementToggles::default(),
        FN,
        auto_entry::Trigger::SendNeverLeft,
    )
    .await
    .expect("the entry decides");
    assert!(
        matches!(outcome, auto_entry::Outcome::Entered { .. }),
        "fixture: the register went offline, got {outcome:?}"
    );
    let sessions = session_times(&s).await;
    assert_eq!(sessions.len(), 1, "{sessions:?}");
    assert_eq!(sessions[0].1, written(AT_OFFLINE));
}

/// The session service stamps `opened_at`, `closed_at` and `aborted_at` from its clock.
#[tokio::test]
async fn the_session_service_stamps_open_close_and_abort_from_its_clock() {
    let s = stand_with(false).await;
    let pool = Arc::new(s.db().clone());
    let at = |t: &str| {
        OfflineSessionService::new(pool.clone()).with_clock(Arc::new(FixedClock::from_rfc3339(t)))
    };

    let first = at("2026-06-01T08:00:00Z")
        .open_session(FN)
        .await
        .expect("open");
    at("2026-06-01T09:00:00Z")
        .start_drain(first)
        .await
        .expect("drain");
    at("2026-06-01T10:00:00Z")
        .close_session(first)
        .await
        .expect("close");
    let second = at("2026-06-02T08:00:00Z")
        .open_session(FN)
        .await
        .expect("open again");
    at("2026-06-02T11:30:00Z")
        .abort_session(second, OfflineSessionState::Open, "the operator ended it")
        .await
        .expect("abort");

    assert_eq!(
        session_times(&s).await,
        vec![
            (
                "CLOSED".to_string(),
                written("2026-06-01T08:00:00Z"),
                Some(written("2026-06-01T10:00:00Z")),
                None,
            ),
            (
                "ABORTED".to_string(),
                written("2026-06-02T08:00:00Z"),
                None,
                Some(written("2026-06-02T11:30:00Z")),
            ),
        ]
    );
}
