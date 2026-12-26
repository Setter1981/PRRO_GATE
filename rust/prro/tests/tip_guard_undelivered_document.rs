//! The start's tip guard told that the tax service's latest check is a document of ours: one we
//! know it took is an answer that is behind, one we hold undelivered blocks the register (a ledger
//! restored from a backup made in the middle of an outage).
//!
//! The rest of the guard's tests, and the fixture this file copies the part it needs of, are in
//! `backup_restore.rs`, a frozen file.

mod common;

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use sha2::{Digest, Sha256};
use sqlx::SqlitePool;

use common::det_signing_ctx;
use common::scripted_dps::ScriptedDps;
use prro::db::backup::snapshot;
use prro::db::models::enums::{DocState, FiscalMode, NodeMode, Protocol, ShiftState};
use prro::db::models::ids::{RequestId, ShiftId};
use prro::db::repositories::ingress_inbox::{self as inbox, InboxRow, NewInboxEntry};
use prro::db::repositories::{fiscal_number_config as fn_repo, fiscal_number_config::NewFnConfig};
use prro::db::types::DbShiftId;
use prro::db::{open_pool, open_secure_pool};
use prro::services::reconciliation::{boot_phase, ReconcileGuard, RuntimeView};
use prro::services::write_path::inline;
use prro::transports::dps::dto::{CheckAck, CheckSignBlob};
use prro::transports::dps::error::DpsError;

const FN: &str = "4000000001";
const CASHIER: &str = "test-cashier";
const DRIVER: &str = "drv-test";
const SELL_PAYLOAD: &str = r#"{"items":[{"code":"item-1","name":"Test item","price_kop":15000,"quantity_thousandths":1000,"sum_kop":15000}],"payments":[{"name":"Cash","sum_kop":15000,"type_code":"0"}]}"#;
const TOTAL_KOP: i64 = 15000;

// ─── The fixture of `backup_restore.rs`, as far as it is needed here ───

fn ack(id: &str, data_sign: Vec<u8>) -> CheckAck {
    CheckAck {
        id: id.to_string(),
        id_sign: vec![],
        data_sign,
    }
}

fn recon_guard() -> ReconcileGuard<'static> {
    ReconcileGuard::for_integration_test_only()
}

/// One online FN with an open shift, ready to issue receipts.  Keeps the
/// `TempDir` guards alive (drop = cleanup) for the test's lifetime.
struct GuardEnv {
    _dir: tempfile::TempDir,
    _sec_dir: tempfile::TempDir,
    db_path: PathBuf,
    pool: SqlitePool,
    pool_secure: SqlitePool,
}

async fn setup_online_fn(name: &str) -> GuardEnv {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join(name);
    let pool = open_pool(&db_path).await.unwrap();
    let sec_dir = tempfile::tempdir().unwrap();
    let pool_secure = open_secure_pool(&sec_dir.path().join("secure.db"))
        .await
        .unwrap();
    fn_repo::insert(
        &pool,
        &NewFnConfig {
            fiscal_number: FN.into(),
            tax_number: "12345678".into(),
            vat_payer_inn: None,
            fiscal_mode: FiscalMode::Test,
            org_name: None,
            point_name: None,
            org_address: None,
            tsp_enabled: false,
            offline_enabled: true,
            national_check_enabled: false,
            min_offline_codes: 0,
            max_offline_codes: 0,
        },
    )
    .await
    .unwrap();
    let shift_id = ShiftId::new();
    sqlx::query(
        "INSERT INTO shifts (shift_id, fiscal_number, serial, state, open_mode, \
            cash_balance_kop, opened_by_cashier_id) VALUES (?, ?, 1, 'OPENED', 'ONLINE', 0, ?)",
    )
    .bind(DbShiftId(shift_id))
    .bind(FN)
    .bind(CASHIER)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO node_state (fiscal_number, mode, shift_state, current_shift_id, next_lnd, \
          backend_profile_id, transport_profile_id) VALUES (?, ?, ?, ?, 1, 'b', 't')",
    )
    .bind(FN)
    .bind(NodeMode::Online.as_str())
    .bind(ShiftState::Opened.as_str())
    .bind(DbShiftId(shift_id))
    .execute(&pool)
    .await
    .unwrap();
    GuardEnv {
        _dir: dir,
        _sec_dir: sec_dir,
        db_path,
        pool,
        pool_secure,
    }
}

/// One online SELL to terminal ACK through the real inline write path, under the tax service's
/// number `server_fiscal_no`.
async fn issue_receipt_to_ack_sfn(
    pool: &SqlitePool,
    pool_secure: &SqlitePool,
    n: i64,
    server_fiscal_no: &str,
) {
    let request_id: [u8; 16] = *RequestId::new().as_bytes();
    let payload_sha256_canonical: [u8; 32] = Sha256::digest(SELL_PAYLOAD.as_bytes()).into();
    let idempotency_key = format!("idem-undelivered-{n}");
    inbox::insert(
        pool,
        &NewInboxEntry {
            request_id,
            fiscal_number: FN.into(),
            protocol: Protocol::Rest,
            operation_type: "SELL".into(),
            idempotency_key: idempotency_key.clone(),
            payload_json: SELL_PAYLOAD.into(),
            payload_sha256_canonical,
            correlation_id: None,
            signed_by_cashier_id: Some(CASHIER.into()),
            driver_id: Some(DRIVER.into()),
            business_ts: Some("2026-06-09T12:00:00Z".into()),
            total_sum_kop: Some(TOTAL_KOP),
        },
    )
    .await
    .unwrap();
    let row = InboxRow {
        request_id,
        fiscal_number: FN.into(),
        protocol: Protocol::Rest,
        operation_type: "SELL".into(),
        idempotency_key,
        status: "NEW".into(),
        payload_json: SELL_PAYLOAD.into(),
        payload_sha256_canonical,
        correlation_id: None,
        received_at: "2026-06-09T12:00:00Z".into(),
        signed_by_cashier_id: Some(CASHIER.into()),
        driver_id: Some(DRIVER.into()),
        business_ts: Some("2026-06-09T12:00:00Z".into()),
        total_sum_kop: Some(TOTAL_KOP),
    };
    let stub = ScriptedDps::new(Arc::default(), Arc::default());
    stub.push_send(Ok(ack(server_fiscal_no, vec![])));
    stub.push_last(Ok(ack(server_fiscal_no, vec![0xDE; 64])));
    let sign_ctx = det_signing_ctx();
    let fn_sign = CheckSignBlob(vec![0xAB, 0xCD]);
    let gate = Arc::new(tokio::sync::Mutex::new(()));
    let guard = gate.lock_owned().await;
    let outcome = inline::run(
        pool,
        pool_secure,
        &stub,
        &sign_ctx,
        &fn_sign,
        &guard,
        &row,
        prro::services::time_budget::system_gate(),
    )
    .await
    .unwrap_or_else(|e| panic!("receipt {n} (sfn {server_fiscal_no}) must reach ACK: {e:?}"));
    assert_eq!(outcome.document_state, DocState::Ack, "receipt {n} → ACK");
}

async fn node_mode(pool: &SqlitePool) -> String {
    sqlx::query_scalar("SELECT mode FROM node_state WHERE fiscal_number = ?")
        .bind(FN)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn read_doc_state(pool: &SqlitePool, lnd: i64) -> String {
    sqlx::query_scalar("SELECT state FROM fiscal_documents WHERE fiscal_number = ? AND lnd = ?")
        .bind(FN)
        .bind(lnd)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn count_audit_like(pool: &SqlitePool, event_like: &str) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM audit_log WHERE event_type LIKE ?")
        .bind(event_like)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Seed an active OPEN offline session for `FN`.
async fn seed_open_offline_session(pool: &SqlitePool, session: &[u8]) {
    sqlx::query(
        "INSERT INTO offline_sessions(offline_session_id, fiscal_number, state, opened_at) \
         VALUES (?, ?, 'OPEN', '2026-01-01T00:00:00Z')",
    )
    .bind(session)
    .bind(FN)
    .execute(pool)
    .await
    .unwrap();
}

// ─── The documents and the guard ───

/// The signed content of the document `lnd` of [`seed_document`].
fn content_of(lnd: i64) -> Vec<u8> {
    format!("<RQ V=\"1\">DOCUMENT {lnd}</RQ>").into_bytes()
}

/// The document `lnd` in `state`, its content [`content_of`]; `number` — the tax service's, of a
/// document it took. Of `session` when there is one, else online.
async fn seed_document(
    pool: &SqlitePool,
    lnd: i64,
    state: &str,
    number: Option<&str>,
    session: Option<&[u8]>,
) {
    let content: [u8; 32] = Sha256::digest(content_of(lnd)).into();
    sqlx::query(
        "INSERT INTO fiscal_documents(document_id, request_id, fiscal_number, lnd, doc_type, \
            state, backend_profile_id, transport_profile_id, fs_mode, business_ts, payload_json, \
            payload_sha256_canonical, unsigned_xml_sha256, server_fiscal_no, offline_fiscal_no, \
            offline_session_id) \
         VALUES (?1, ?1, ?2, ?3, 'SELL', ?4, 'b', 't', ?5, '2026-01-01T00:00:00Z', '{}', \
            ?6, ?7, ?8, ?9, ?10)",
    )
    .bind(vec![(lnd as u8) ^ 0x60; 16])
    .bind(FN)
    .bind(lnd)
    .bind(state)
    .bind(if session.is_some() {
        "OFFLINE"
    } else {
        "ONLINE"
    })
    .bind(vec![0u8; 32])
    .bind(&content[..])
    .bind(number)
    .bind(session.map(|_| lnd))
    .bind(session)
    .execute(pool)
    .await
    .unwrap();
}

/// The start's tip guard over `pool`, `lastChk` answering `answer`; nothing is sent.
async fn guard_told(
    pool: &SqlitePool,
    answer: Result<CheckAck, DpsError>,
) -> boot_phase::TipGuardOutcome {
    let sends = Arc::new(AtomicUsize::new(0));
    let stub = ScriptedDps::new(sends.clone(), Arc::default());
    stub.push_last(answer);
    let sign_ctx = det_signing_ctx();
    let fn_sign = CheckSignBlob(vec![0xAB, 0xCD]);
    let view = RuntimeView {
        dps: &stub,
        signing_ctx: &sign_ctx,
        fn_sign: &fn_sign,
    };
    let outcome = boot_phase::run_boot_tip_guard(&recon_guard(), pool, FN, &view, true)
        .await
        .expect("tip-guard runs");
    assert_eq!(sends.load(Ordering::SeqCst), 0);
    outcome
}

/// A ledger restored from a backup made in the middle of an outage, after which the live gateway
/// delivered the offline documents: the tax service's latest check is a document this ledger holds
/// undelivered. The register is blocked — a drain would send that document a second time — also
/// where a lost code request, confirmed late, stands in the ledger above the undelivered documents.
/// (Until 2026-12-26 the guard took any document below that record for an answer that is behind.)
#[tokio::test]
async fn tip_guard_blocks_a_restore_from_a_backup_made_before_the_delivery() {
    let env = setup_online_fn("live.db").await;
    issue_receipt_to_ack_sfn(&env.pool, &env.pool_secure, 1, "SFN-1").await;
    let session = vec![0x5eu8; 16];
    seed_open_offline_session(&env.pool, &session).await;
    for lnd in 2..=4 {
        seed_document(&env.pool, lnd, "OFFLINE_LOCAL_ACK", None, Some(&session)).await;
    }
    let request: [u8; 32] = Sha256::digest(b"<RQ V=\"1\">T112</RQ>").into();
    sqlx::query(
        "INSERT INTO chain_seed_transitions (fiscal_number, lnd_at_write, new_seed, source) \
         VALUES (?, 5, ?, 'T112_CONFIRMED_LATE')",
    )
    .bind(FN)
    .bind(&request[..])
    .execute(&env.pool)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE node_state SET mode = 'OFFLINE', next_lnd = 5, \
            last_known_unsigned_xml_sha256 = ? WHERE fiscal_number = ?",
    )
    .bind(&request[..])
    .bind(FN)
    .execute(&env.pool)
    .await
    .unwrap();

    let backup_dir = tempfile::tempdir().unwrap();
    let report = snapshot(&env.pool, &env.db_path, backup_dir.path(), "main")
        .await
        .expect("snapshot in the middle of the outage");

    // The live gateway delivers the tail; its disk dies; the backup is put in its place.
    sqlx::query(
        "UPDATE fiscal_documents SET state = 'ACK', server_fiscal_no = 'SFN-' || lnd \
         WHERE fiscal_number = ? AND state = 'OFFLINE_LOCAL_ACK'",
    )
    .bind(FN)
    .execute(&env.pool)
    .await
    .unwrap();
    let restore_dir = tempfile::tempdir().unwrap();
    let restored_db = restore_dir.path().join("restored.db");
    std::fs::copy(&report.path, &restored_db).expect("copy snapshot into place");
    let restored = open_pool(&restored_db).await.expect("open restored DB");
    assert_eq!(read_doc_state(&restored, 4).await, "OFFLINE_LOCAL_ACK");

    let latest = common::attached_check::attached_check(&content_of(4));
    let outcome = guard_told(&restored, Ok(ack("SFN-4", latest.clone()))).await;
    assert!(
        matches!(outcome, boot_phase::TipGuardOutcome::Blocked { .. }),
        "got {outcome:?}"
    );
    assert_eq!(node_mode(&restored).await, "BLOCKED");
    let payload: String = sqlx::query_scalar(
        "SELECT event_payload_json FROM audit_log WHERE event_type = 'TIP_GUARD_STALE_LEDGER'",
    )
    .fetch_one(&restored)
    .await
    .unwrap();
    let payload: serde_json::Value = serde_json::from_str(&payload).unwrap();
    assert_eq!(payload["divergence"], "MISMATCH");
    assert_eq!(payload["dps_last_chk_id"], "SFN-4");

    // The live ledger, told the same: that document is its tip.
    let outcome = guard_told(&env.pool, Ok(ack("SFN-4", latest))).await;
    assert!(
        matches!(outcome, boot_phase::TipGuardOutcome::TipConsistent),
        "got {outcome:?}"
    );
}

/// `lastChk` names our document 2, older than our newest submitted one. Where we know the tax
/// service took it, the answer is behind; where we do not — never sent, or its send's answer lost —
/// the tax service holds more than our ledger knows, and the register is blocked.
#[tokio::test]
async fn tip_guard_tells_a_taken_document_of_ours_from_an_undelivered_one() {
    for (state, number) in [
        ("SENT", Some("SFN-2")),
        ("KVT1", Some("SFN-2")),
        ("KVT2", Some("SFN-2")),
        ("ACK", Some("SFN-2")),
        ("OFFLINE_LOCAL_ACK", None),
        ("SENDING", None),
        ("ERROR_RETRYABLE", None),
    ] {
        let env = setup_online_fn("live.db").await;
        issue_receipt_to_ack_sfn(&env.pool, &env.pool_secure, 1, "SFN-1").await;
        let session = vec![0x5eu8; 16];
        seed_open_offline_session(&env.pool, &session).await;
        seed_document(&env.pool, 2, state, number, Some(&session)).await;
        seed_document(&env.pool, 3, "SENT", Some("SFN-3"), None).await;

        let latest = common::attached_check::attached_check(&content_of(2));
        let outcome = guard_told(&env.pool, Ok(ack("SFN-2", latest))).await;
        let taken = number.is_some();
        if taken {
            assert!(
                matches!(
                    outcome,
                    boot_phase::TipGuardOutcome::DeferredAnswerBehind { .. }
                ),
                "{state}: got {outcome:?}"
            );
        } else {
            assert!(
                matches!(outcome, boot_phase::TipGuardOutcome::Blocked { .. }),
                "{state}: got {outcome:?}"
            );
        }
        let mode = if taken { "ONLINE" } else { "BLOCKED" };
        assert_eq!(node_mode(&env.pool).await, mode, "{state}");
        assert_eq!(
            count_audit_like(&env.pool, "TIP_GUARD_STALE_LEDGER").await,
            i64::from(!taken),
            "{state}"
        );
        assert_eq!(
            count_audit_like(&env.pool, "TIP_GUARD_DEFERRED_ANSWER_BEHIND").await,
            i64::from(taken),
            "{state}"
        );
    }
}
