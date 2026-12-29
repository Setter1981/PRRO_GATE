//! bd PRRO_GATE-wcq — an operator ruling must not leave the shift without its anchor document.
//!
//! `NotAcceptedOffline` on a held offline document cancels every LATER offline document of the
//! session (bd PRRO_GATE-2nk). That cohort can contain the shift's own Z report (or SHIFT_OPEN):
//! the shift then rests in `ClosingLocalPendingDrain` / `OpenedLocalPendingDrain` with nothing
//! left to drain it out — the state the ledger oracle reports as `OrphanedPendingDrainShift`.
//! Until this fix only the next boot (sweep SW-2) escalated it; `admin::resolve_operator_pending`
//! now does it at once.
//!
//! Found by the invariant fuzzer (seed in `invariant_fuzzer.regressions`:
//! `[OfflineZReport, GoOnline([UnknownStatus(-4)]), OperatorComplete(NotAcceptedOffline)]`).

use prro::admin::resolve_operator_pending;
use prro::db::invariant_scan::{scan, Violation};
use prro::db::models::ids::DocumentId;
use prro::db::repositories::delivery_reservation::{self, NewReservation, OperatorResolution};
use prro::db::tx::with_immediate;
use sqlx::SqlitePool;

const FN: &str = "8000000021";
const TS: &str = "2026-07-20T00:00:00Z";
const SHIFT_ID: [u8; 16] = [0x5A; 16];
const SESSION: [u8; 16] = [0x5E; 16];
const TIP: [u8; 32] = [0xEE; 32];
const PREV: [u8; 32] = [0xBB; 32];
const RESERVATION: [u8; 16] = [0x21; 16];
/// The held document: an offline SELL at lnd 10, in flight.
const HELD: u8 = 0x10;

const ESCALATED: &str = "OPERATOR_COMPLETION_ORPHANED_PENDING_DRAIN_SHIFT_ESCALATE_MANUAL";

/// A register with a shift in `shift_state`, a draining offline session and the held SELL.
async fn register(shift_state: &str) -> (tempfile::TempDir, SqlitePool) {
    let dir = tempfile::tempdir().expect("tempdir");
    let pool = prro::db::open_pool(&dir.path().join("m.db"))
        .await
        .expect("open_pool");
    sqlx::query(
        "INSERT INTO fiscal_number_config(fiscal_number, tax_number, fiscal_mode) \
         VALUES (?, '12345678', 'test')",
    )
    .bind(FN)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO node_state (fiscal_number, mode, shift_state, next_lnd, \
            current_shift_id, last_known_unsigned_xml_sha256) VALUES (?, 'ONLINE', ?, 1, ?, ?)",
    )
    .bind(FN)
    .bind(shift_state)
    .bind(&SHIFT_ID[..])
    .bind(&TIP[..])
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO shifts (shift_id, fiscal_number, state, open_mode, cash_balance_kop, \
            opened_by_cashier_id) VALUES (?, ?, ?, 'ONLINE', 0, 'cashier-1')",
    )
    .bind(&SHIFT_ID[..])
    .bind(FN)
    .bind(shift_state)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO offline_sessions(offline_session_id, fiscal_number, state, opened_at) \
         VALUES (?, ?, 'DRAINING', '2026-07-20T00:00:00Z')",
    )
    .bind(&SESSION[..])
    .bind(FN)
    .execute(&pool)
    .await
    .unwrap();
    offline_doc(&pool, HELD, "SELL", 10, "SENDING", Some(PREV)).await;
    (dir, pool)
}

/// An offline document of the shift.
async fn offline_doc(
    pool: &SqlitePool,
    b: u8,
    doc_type: &str,
    lnd: i64,
    state: &str,
    prev: Option<[u8; 32]>,
) {
    sqlx::query(
        "INSERT INTO fiscal_documents(document_id, request_id, fiscal_number, shift_id, lnd, \
            doc_type, state, backend_profile_id, transport_profile_id, fs_mode, business_ts, \
            payload_json, payload_sha256_canonical, unsigned_xml_sha256, offline_fiscal_no, \
            offline_session_id, previous_hash) \
         VALUES (?, ?, ?, ?, ?, ?, ?, 'b1', 't1', 'OFFLINE', '2026-07-17T12:34:56Z', '{}', \
            ?, ?, ?, ?, ?)",
    )
    .bind(vec![b; 16])
    .bind(vec![b ^ 0xFF; 16])
    .bind(FN)
    .bind(&SHIFT_ID[..])
    .bind(lnd)
    .bind(doc_type)
    .bind(state)
    .bind(vec![0u8; 32])
    .bind(&[0x77u8; 32][..])
    .bind(lnd)
    .bind(&SESSION[..])
    .bind(prev.map(|h| h.to_vec()))
    .execute(pool)
    .await
    .expect("seed offline doc");
}

/// Hold the SELL for the operator: authorize → boot-resume the crash → PENDING_APPLY + STOP_MODE.
async fn hold(pool: &SqlitePool) {
    let row = NewReservation {
        reservation_id: RESERVATION,
        document_id: DocumentId::from_bytes([HELD; 16]),
        fiscal_number: FN.to_string(),
        dps_protocol_id: "FSCO_ZZD".to_string(),
        protocol_contract_version: 1,
        capability_profile_version: None,
        endpoint_config_revision: None,
        envelope_hash: [0xAB; 32],
    };
    with_immediate(pool, move |tx| {
        Box::pin(async move {
            delivery_reservation::authorize_submission(tx, row, TS)
                .await
                .map_err(anyhow::Error::from)
        })
    })
    .await
    .expect("authorize");
    with_immediate(pool, move |tx| {
        Box::pin(async move {
            delivery_reservation::resume_crashed_reservation(tx, RESERVATION, FN)
                .await
                .map_err(anyhow::Error::from)
        })
    })
    .await
    .expect("resume");
}

async fn text(pool: &SqlitePool, sql: &str) -> String {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

async fn shift_states(pool: &SqlitePool) -> (String, String) {
    (
        text(pool, "SELECT state FROM shifts").await,
        text(pool, "SELECT shift_state FROM node_state").await,
    )
}

async fn doc_state(pool: &SqlitePool, b: u8) -> String {
    sqlx::query_scalar("SELECT state FROM fiscal_documents WHERE document_id = ?")
        .bind(vec![b; 16])
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn escalation_audits(pool: &SqlitePool) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM audit_log WHERE event_type = ?")
        .bind(ESCALATED)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn orphaned_shifts(pool: &SqlitePool) -> usize {
    scan(pool)
        .await
        .expect("scan")
        .into_iter()
        .filter(|v| matches!(v, Violation::OrphanedPendingDrainShift { .. }))
        .count()
}

#[tokio::test]
async fn a_ruling_that_cancels_the_shifts_z_report_escalates_the_shift_at_once() {
    let (_dir, pool) = register("CLOSING_LOCAL_PENDING_DRAIN").await;
    offline_doc(&pool, 0x11, "Z_REPORT", 11, "OFFLINE_LOCAL_ACK", None).await;
    hold(&pool).await;

    let outcome = resolve_operator_pending(
        &pool,
        FN,
        RESERVATION,
        OperatorResolution::NotAcceptedOffline,
    )
    .await
    .expect("the ruling completes");

    assert_eq!(outcome.cancelled_cohort_count, 1);
    assert!(outcome.orphaned_shift_escalated);
    assert_eq!(doc_state(&pool, 0x11).await, "CANCELLED");
    assert_eq!(
        doc_state(&pool, HELD).await,
        "REQUIRES_MANUAL_RECONCILIATION"
    );
    let rmr = "REQUIRES_MANUAL_RECONCILIATION".to_string();
    assert_eq!(shift_states(&pool).await, (rmr.clone(), rmr));
    assert_eq!(escalation_audits(&pool).await, 1);
    // The state the fuzzer caught at rest is gone without waiting for a boot.
    assert_eq!(orphaned_shifts(&pool).await, 0);
}

#[tokio::test]
async fn a_shift_opened_offline_whose_shift_open_is_cancelled_is_escalated_too() {
    let (_dir, pool) = register("OPENED_LOCAL_PENDING_DRAIN").await;
    offline_doc(&pool, 0x11, "SHIFT_OPEN", 11, "OFFLINE_LOCAL_ACK", None).await;
    hold(&pool).await;

    let outcome = resolve_operator_pending(
        &pool,
        FN,
        RESERVATION,
        OperatorResolution::NotAcceptedOffline,
    )
    .await
    .expect("the ruling completes");

    assert!(outcome.orphaned_shift_escalated);
    assert_eq!(escalation_audits(&pool).await, 1);
    // …and closed by the same ruling: the tax service never opened it and nothing of it is alive.
    let closed = "CLOSED".to_string();
    assert_eq!(shift_states(&pool).await, (closed.clone(), closed));
    assert_eq!(orphaned_shifts(&pool).await, 0);
}

#[tokio::test]
async fn a_shift_whose_anchor_survives_the_ruling_is_left_alone() {
    // The Z report precedes the held document: it is not in the cancelled cohort.
    let (_dir, pool) = register("CLOSING_LOCAL_PENDING_DRAIN").await;
    offline_doc(&pool, 0x09, "Z_REPORT", 9, "OFFLINE_LOCAL_ACK", None).await;
    offline_doc(&pool, 0x11, "SELL", 11, "OFFLINE_LOCAL_ACK", None).await;
    hold(&pool).await;

    let outcome = resolve_operator_pending(
        &pool,
        FN,
        RESERVATION,
        OperatorResolution::NotAcceptedOffline,
    )
    .await
    .expect("the ruling completes");

    assert_eq!(outcome.cancelled_cohort_count, 1);
    assert!(!outcome.orphaned_shift_escalated);
    assert_eq!(doc_state(&pool, 0x09).await, "OFFLINE_LOCAL_ACK");
    let clpd = "CLOSING_LOCAL_PENDING_DRAIN".to_string();
    assert_eq!(shift_states(&pool).await, (clpd.clone(), clpd));
    assert_eq!(escalation_audits(&pool).await, 0);
}

#[tokio::test]
async fn a_closing_shift_is_not_saved_by_a_live_shift_open_nor_an_opened_one_by_a_live_z() {
    // The anchor is the document of the RIGHT kind: SHIFT_OPEN for an opened shift, the closing
    // document for a closing one.
    let (_dir, pool) = register("CLOSING_LOCAL_PENDING_DRAIN").await;
    offline_doc(&pool, 0x09, "SHIFT_OPEN", 9, "OFFLINE_LOCAL_ACK", None).await;
    offline_doc(&pool, 0x11, "Z_REPORT", 11, "OFFLINE_LOCAL_ACK", None).await;
    hold(&pool).await;
    let outcome = resolve_operator_pending(
        &pool,
        FN,
        RESERVATION,
        OperatorResolution::NotAcceptedOffline,
    )
    .await
    .expect("the ruling completes");
    assert!(
        outcome.orphaned_shift_escalated,
        "a live SHIFT_OPEN does not anchor a closing shift"
    );

    let (_dir, pool) = register("OPENED_LOCAL_PENDING_DRAIN").await;
    offline_doc(&pool, 0x09, "Z_REPORT", 9, "OFFLINE_LOCAL_ACK", None).await;
    offline_doc(&pool, 0x11, "SHIFT_OPEN", 11, "OFFLINE_LOCAL_ACK", None).await;
    hold(&pool).await;
    let outcome = resolve_operator_pending(
        &pool,
        FN,
        RESERVATION,
        OperatorResolution::NotAcceptedOffline,
    )
    .await
    .expect("the ruling completes");
    assert!(
        outcome.orphaned_shift_escalated,
        "a live Z does not anchor an opened shift"
    );
}

#[tokio::test]
async fn a_shift_that_is_not_pending_drain_is_never_touched() {
    let (_dir, pool) = register("OPENED").await;
    offline_doc(&pool, 0x11, "Z_REPORT", 11, "OFFLINE_LOCAL_ACK", None).await;
    hold(&pool).await;

    let outcome = resolve_operator_pending(
        &pool,
        FN,
        RESERVATION,
        OperatorResolution::NotAcceptedOffline,
    )
    .await
    .expect("the ruling completes");

    assert_eq!(outcome.cancelled_cohort_count, 1);
    assert!(!outcome.orphaned_shift_escalated);
    let opened = "OPENED".to_string();
    assert_eq!(shift_states(&pool).await, (opened.clone(), opened));
    assert_eq!(escalation_audits(&pool).await, 0);
}
