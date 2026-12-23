//! The return-online probe knows its own session at the tax service (the fuzzer's link lane,
//! FINDING-1). While the tax service holds an offline session of the register — from the
//! session's BEGIN until its END — it reports the register as NOT online (live experiment E19,
//! `docs/dps_protocol/LIVE_SERVER_BEHAVIOUR.md`). An interrupted drain leaves exactly that: the
//! register `OFFLINE`, the session `OPEN`, its BEGIN taken. So `online:false` is the way back
//! when the session held there is the register's OWN live one (its BEGIN `SENT` / `KVT1` / `KVT2`
//! / `ACK`), and stays the failure it was for any other.
//!
//! The ledger is built by the real ingress and write path (`tests/drain_stop_common`); only the
//! BEGIN's state is put by hand. The end-to-end scenario is in `tests/drain_interrupted.rs`
//! (`a4_…`). Made-up names; nothing reaches a tax server.

mod admin_ui_common;
mod common;
mod drain_stop_common;

use async_trait::async_trait;
use drain_stop_common::*;
use prro::services::offline_sync::return_online_probe::{
    run_tick_for_fn, FailureReason, TickOutcome,
};
use prro::transports::dps::channel::DpsChannel;
use prro::transports::dps::dto::{
    CheckAck, CheckEnvelope, CheckSignBlob, OfflineCodesResponse, RroInfo, StatusSnapshot,
};
use prro::transports::dps::error::DpsError;
use sqlx::SqlitePool;

const SUCCESS: &str = "RETURN_ONLINE_PROBE_SUCCESS";
const FAILED: &str = "RETURN_ONLINE_PROBE_FAILED";
/// The success row's field: the session the tax service holds (`null` when it answered online).
const OWN_SESSION: &str = "own_session_held_by_tax_service";

/// A tax service asked `statusRro` only: `online` as given, or (`None`) no answer. With `moves`
/// it moves the register's mode while it is being asked (a concurrent writer).
struct Status {
    online: Option<bool>,
    moves: Option<(SqlitePool, &'static str)>,
}

fn status(online: Option<bool>) -> Status {
    Status {
        online,
        moves: None,
    }
}

#[async_trait]
impl DpsChannel for Status {
    async fn status_rro(&self, _: &CheckSignBlob) -> Result<StatusSnapshot, DpsError> {
        if let Some((pool, mode)) = &self.moves {
            set_mode(pool, mode).await;
        }
        match self.online {
            Some(online) => Ok(StatusSnapshot {
                open_shift: true,
                online,
                last_signer: "stub".into(),
            }),
            None => Err(DpsError::Transport("stub: no link".into())),
        }
    }
    async fn send_chk(&self, _: CheckEnvelope) -> Result<CheckAck, DpsError> {
        unreachable!("the probe sends nothing");
    }
    async fn send_chk_observed(
        &self,
        _: CheckEnvelope,
    ) -> (
        Result<CheckAck, DpsError>,
        prro::transports::dps::raw_reply::RawSendObservation,
    ) {
        unreachable!("the probe sends nothing");
    }
    async fn last_chk(&self, _: &CheckSignBlob) -> Result<CheckAck, DpsError> {
        unreachable!("the probe asks statusRro only");
    }
    async fn ping(&self, _: CheckEnvelope) -> Result<CheckAck, DpsError> {
        unreachable!("the probe asks statusRro only");
    }
    async fn info_rro(&self, _: &CheckSignBlob) -> Result<RroInfo, DpsError> {
        unreachable!("the probe asks statusRro only");
    }
    async fn ask_offline_codes(&self, _: CheckEnvelope) -> Result<OfflineCodesResponse, DpsError> {
        unreachable!("the probe asks statusRro only");
    }
}

async fn set_mode(pool: &SqlitePool, mode: &str) {
    sqlx::query("UPDATE node_state SET mode = ? WHERE fiscal_number = ?")
        .bind(mode)
        .bind(FN)
        .execute(pool)
        .await
        .unwrap();
}

/// The BEGIN of the register's newest session put into `state`.
async fn set_begin(pool: &SqlitePool, state: &str) {
    let moved = sqlx::query(
        "UPDATE fiscal_documents SET state = ? \
         WHERE fiscal_number = ? AND doc_type = 'OFFLINE_SESSION_BEGIN'",
    )
    .bind(state)
    .bind(FN)
    .execute(pool)
    .await
    .unwrap()
    .rows_affected();
    assert_eq!(moved, 1, "fixture: one BEGIN");
}

/// The register's newest offline session, lower hex.
async fn session_hex(pool: &SqlitePool) -> String {
    sqlx::query_scalar(
        "SELECT lower(hex(offline_session_id)) FROM offline_sessions \
         WHERE fiscal_number = ? ORDER BY rowid DESC LIMIT 1",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// A shift opened online, the link lost, two offline sales: `OFFLINE`, the session `OPEN`, its
/// BEGIN and the sales `OFFLINE_LOCAL_ACK`, no delivery reservation.
async fn selling_offline() -> Gateway {
    let g = gateway(Seam::Closed).await;
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
    go_offline(&g, 10).await;
    for idem in ["offline-sell-1", "offline-sell-2"] {
        issue(&g, CASHIER_A, "SELL", idem, CASH_SALE).await;
    }
    let pool = g.app.db();
    assert_eq!(node_mode(pool).await, "OFFLINE", "fixture");
    assert_eq!(session_states(pool).await, vec!["OPEN"], "fixture");
    g
}

async fn probe(pool: &SqlitePool, tax: &Status) -> TickOutcome {
    run_tick_for_fn(pool, tax, FN, &fn_sign())
        .await
        .expect("the probe")
}

/// The probe leaves the register `OFFLINE` with today's `dps_reports_offline` failure row.
async fn reports_offline(pool: &SqlitePool, case: &str) {
    let (failed, succeeded) = (
        audit_rows(pool, FAILED).await.len(),
        audit_rows(pool, SUCCESS).await.len(),
    );
    let outcome = probe(pool, &status(Some(false))).await;
    assert_eq!(
        outcome,
        TickOutcome::Failed {
            fiscal_number: FN.into(),
            reason: FailureReason::DpsReportsOffline
        },
        "{case}"
    );
    assert_eq!(node_mode(pool).await, "OFFLINE", "{case}: mode unchanged");
    let rows = audit_rows(pool, FAILED).await;
    assert_eq!(rows.len(), failed + 1, "{case}: one failure row");
    let row = &rows.last().unwrap().1;
    assert_eq!(row["reason"], "dps_reports_offline", "{case}");
    assert_eq!(row["dps_snapshot"]["online"], false, "{case}");
    assert_eq!(audit_rows(pool, SUCCESS).await.len(), succeeded, "{case}");
}

/// The probe takes the register to `GOING_ONLINE`; returns the success row.
async fn succeeds(pool: &SqlitePool, tax: &Status, case: &str) -> serde_json::Value {
    let (failed, succeeded) = (
        audit_rows(pool, FAILED).await.len(),
        audit_rows(pool, SUCCESS).await.len(),
    );
    let outcome = probe(pool, tax).await;
    assert_eq!(
        outcome,
        TickOutcome::Success {
            fiscal_number: FN.into()
        },
        "{case}"
    );
    assert_eq!(node_mode(pool).await, "GOING_ONLINE", "{case}");
    assert_eq!(audit_rows(pool, FAILED).await.len(), failed, "{case}");
    let rows = audit_rows(pool, SUCCESS).await;
    assert_eq!(rows.len(), succeeded + 1, "{case}: one success row");
    rows.last().unwrap().1.clone()
}

/// 1. The state an interrupted drain leaves (`OFFLINE`, the session `OPEN`, its BEGIN `ACK`, the
///    later documents `OFFLINE_LOCAL_ACK`, no reservation), and the tax service answers "not
///    online": it holds this register's own session. The probe succeeds: `GOING_ONLINE`, the
///    success row with the answer as given and the session's id; only the mode moved.
#[tokio::test]
async fn an_own_session_the_tax_service_holds_is_the_way_back() {
    let g = selling_offline().await;
    let pool = g.app.db();
    set_begin(pool, "ACK").await;
    assert_eq!(doc_state(pool, "offline-sell-1").await, "OFFLINE_LOCAL_ACK");
    let before = ledger(pool).await;
    let mark = audit_mark(pool).await;

    let row = succeeds(pool, &status(Some(false)), "BEGIN ACK").await;
    assert_eq!(row["dps_online"], false, "as answered: {row}");
    assert_eq!(row[OWN_SESSION], session_hex(pool).await, "{row}");
    assert_eq!(row["observed_mode_pre"], "OFFLINE");
    assert_eq!(row["observed_mode_post"], "GOING_ONLINE");
    let rows = audit_since(pool, mark).await;
    assert_eq!(
        rows,
        vec![
            ("RETURN_ONLINE_PROBE_ATTEMPT".into(), "INFO".into()),
            (SUCCESS.into(), "INFO".into())
        ],
        "nothing else written"
    );
    set_mode(pool, "OFFLINE").await;
    assert_eq!(ledger(pool).await, before, "only the mode moved");
}

/// 2. `online:false` over every state of the session's BEGIN: the four that mean the tax service
///    took it succeed; every other — not delivered, dead, on its way, held for a person — is
///    today's failure.
#[tokio::test]
async fn online_false_over_every_state_of_the_begin() {
    let g = selling_offline().await;
    let pool = g.app.db();
    for state in ["SENT", "KVT1", "KVT2", "ACK"] {
        set_begin(pool, state).await;
        let row = succeeds(pool, &status(Some(false)), state).await;
        assert_eq!(row["dps_online"], false, "{state}");
        assert_eq!(row[OWN_SESSION], session_hex(pool).await, "{state}");
        set_mode(pool, "OFFLINE").await;
    }
    for state in [
        "OFFLINE_LOCAL_ACK",
        "ABORTED",
        "REJECTED",
        "CANCELLED",
        "PREPARED",
        "SIGNED",
        "ENCRYPTED",
        "SENDING",
        "ERROR_RETRYABLE",
        "REQUIRES_MANUAL_RECONCILIATION",
    ] {
        set_begin(pool, state).await;
        reports_offline(pool, state).await;
    }
}

/// 2 (no BEGIN / no live session). A session with no document yet; a session with no BEGIN after
/// an earlier session whose BEGIN the tax service took (that one is not this session's); a taken
/// BEGIN whose session is closed: today's failure.
#[tokio::test]
async fn online_false_without_a_begin_or_a_live_session_stays_a_failure() {
    // No BEGIN: the register offline, nothing issued.
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
    go_offline(&g, 10).await;
    assert_eq!(session_states(pool).await, vec!["OPEN"], "fixture");
    reports_offline(pool, "no BEGIN").await;

    // No live session, the BEGIN taken.
    let g = selling_offline().await;
    let pool = g.app.db();
    set_begin(pool, "ACK").await;
    sqlx::query("UPDATE offline_sessions SET state = 'CLOSED' WHERE fiscal_number = ?")
        .bind(FN)
        .execute(pool)
        .await
        .unwrap();
    reports_offline(pool, "no live session").await;

    // The next session, without a BEGIN: the earlier session's BEGIN is not its own.
    sqlx::query(
        "INSERT INTO offline_sessions (offline_session_id, fiscal_number, state, opened_at) \
         VALUES (randomblob(16), ?, 'OPEN', '2026-12-22T00:00:00Z')",
    )
    .bind(FN)
    .execute(pool)
    .await
    .unwrap();
    reports_offline(pool, "an earlier session's BEGIN").await;
}

/// 3. `online:true` succeeds as before, whatever the BEGIN; the success row names no session.
#[tokio::test]
async fn online_true_succeeds_whatever_the_begin() {
    let g = selling_offline().await;
    let pool = g.app.db();
    for state in ["OFFLINE_LOCAL_ACK", "SENT", "ACK", "REJECTED", "ABORTED"] {
        set_begin(pool, state).await;
        let row = succeeds(pool, &status(Some(true)), state).await;
        assert_eq!(row["dps_online"], true, "{state}");
        assert!(row[OWN_SESSION].is_null(), "{state}: {row}");
        set_mode(pool, "OFFLINE").await;
    }
}

/// 4. `statusRro` not answered: today's failure, although the tax service holds the session.
#[tokio::test]
async fn an_unanswered_status_stays_a_failure_over_an_own_session() {
    let g = selling_offline().await;
    let pool = g.app.db();
    set_begin(pool, "ACK").await;
    let outcome = probe(pool, &status(None)).await;
    assert_eq!(
        outcome,
        TickOutcome::Failed {
            fiscal_number: FN.into(),
            reason: FailureReason::DpsError
        }
    );
    assert_eq!(node_mode(pool).await, "OFFLINE");
    let rows = audit_rows(pool, FAILED).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].1["reason"], "dps_error");
    assert!(audit_rows(pool, SUCCESS).await.is_empty());
}

/// The register's mode moved while the tax service was being asked: the existing compare-and-swap
/// miss answers on the new arm too, and the concurrent writer's mode stays.
#[tokio::test]
async fn a_mode_moved_meanwhile_is_the_existing_cas_miss() {
    let g = selling_offline().await;
    let pool = g.app.db();
    set_begin(pool, "ACK").await;
    let tax = Status {
        online: Some(false),
        moves: Some((pool.clone(), "STOP_MODE")),
    };
    let outcome = probe(pool, &tax).await;
    assert_eq!(
        outcome,
        TickOutcome::Failed {
            fiscal_number: FN.into(),
            reason: FailureReason::CasMiss
        }
    );
    assert_eq!(node_mode(pool).await, "STOP_MODE");
    let rows = audit_rows(pool, FAILED).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].1["reason"], "cas_miss_concurrent_mode_change");
}
