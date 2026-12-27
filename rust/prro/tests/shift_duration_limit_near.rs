//! A warning before the 24-hour limit of a shift: `SHIFT_DURATION_LIMIT_NEAR` among the
//! register's attention reasons (`services::register_health::attention`, shown by
//! `GET /v1/status/:fn` and the admin pages) once the open shift is 23 h old or more
//! (`time_budget::SHIFT_DURATION_NEAR_SECONDS`, beside `SHIFT_MAX_SECONDS`).
//!
//! At 24 h a sale is refused (`SHIFT_DURATION_LIMIT_EXCEEDED`) and the automatic Z closes the
//! shift; the attention list has no reason of its own for 24 h, so from 23 h on — 24 h included,
//! for as long as the shift stays open — the warning is the one shown. It refuses nothing.

use std::sync::Arc;

use prro::db::models::enums::{DocType, FiscalMode, NodeMode, Protocol, ShiftState};
use prro::db::models::ids::{DocumentId, DriverId, RequestId, ShiftId};
use prro::db::open_pool;
use prro::db::repositories::fiscal_documents as fd;
use prro::db::repositories::fiscal_number_config::{self as fn_repo, NewFnConfig};
use prro::db::repositories::node_state;
use prro::db::repositories::shifts;
use prro::db::types::{DbDocumentId, DbShiftId};
use prro::runtime::ingress::seam::UnimplementedWritePath;
use prro::runtime::ingress::server::{router, IngressState};
use prro::services::register_health::{attention, counters, Counters};
use prro::services::time_budget::{FixedClock, SHIFT_DURATION_NEAR_SECONDS, SHIFT_MAX_SECONDS};
use serde_json::Value;
use sqlx::SqlitePool;
use tower::ServiceExt;

const FN: &str = "4000000051";
const NEAR: &str = "SHIFT_DURATION_LIMIT_NEAR";
const H: i64 = 3600;

fn healthy(shift_seconds: Option<i64>) -> Counters {
    Counters {
        offline_backlog: 0,
        manual_reconciliation: 0,
        ruled_out: 0,
        offline_codes_free: 10,
        offline_month_seconds_used: 0,
        offline_enabled: true,
        auto_replenish_stopped: false,
        shift_seconds,
    }
}

fn reasons(shift: ShiftState, shift_seconds: Option<i64>) -> Vec<&'static str> {
    attention(
        NodeMode::Online,
        shift,
        true,
        false,
        &healthy(shift_seconds),
    )
}

#[test]
fn the_warning_appears_at_23_hours_and_not_before() {
    assert_eq!(SHIFT_DURATION_NEAR_SECONDS, 23 * H);
    for shift in [ShiftState::Opened, ShiftState::OpenedLocalPendingDrain] {
        assert!(reasons(shift, None).is_empty(), "{shift:?}: no shift age");
        assert!(
            reasons(shift, Some(23 * H - 1)).is_empty(),
            "{shift:?}: a second under 23 h"
        );
        assert_eq!(reasons(shift, Some(23 * H)), vec![NEAR], "{shift:?}: 23 h");
        // 24 h: the sale is refused and the automatic Z closes the shift — the list has no
        // other reason for it, the warning stays while the shift is open.
        assert_eq!(
            reasons(shift, Some(SHIFT_MAX_SECONDS)),
            vec![NEAR],
            "{shift:?}: 24 h"
        );
        assert_eq!(
            reasons(shift, Some(SHIFT_MAX_SECONDS + 5 * H)),
            vec![NEAR],
            "{shift:?}: past 24 h"
        );
    }
}

#[test]
fn the_warning_is_only_for_a_shift_a_sale_can_still_be_issued_in() {
    for shift in [
        ShiftState::Created,
        ShiftState::Opening,
        ShiftState::ClosingLocalPendingDrain,
        ShiftState::Closing,
        ShiftState::Closed,
        ShiftState::RequiresManualReconciliation,
        ShiftState::Error,
    ] {
        assert!(
            !reasons(shift, Some(30 * H)).contains(&NEAR),
            "{shift:?}: {:?}",
            reasons(shift, Some(30 * H))
        );
    }
}

#[test]
fn the_warning_comes_after_the_mode_and_before_the_documents() {
    let counters = Counters {
        manual_reconciliation: 1,
        offline_codes_free: 0,
        ..healthy(Some(23 * H + 1))
    };
    assert_eq!(
        attention(
            NodeMode::StopMode,
            ShiftState::Opened,
            true,
            false,
            &counters
        ),
        vec![
            "NODE_STOP_MODE",
            NEAR,
            "DOCUMENTS_REQUIRE_MANUAL_RECONCILIATION",
            "NO_OFFLINE_CODES",
        ]
    );
}

// ── from the register's rows ───────────────────────────────────────────────

/// A register with an OPENED shift whose SHIFT_OPEN was issued at `opened_at`.
async fn register_with_shift_opened_at(opened_at: &str) -> (tempfile::TempDir, SqlitePool) {
    let dir = tempfile::tempdir().expect("tempdir");
    let main = open_pool(&dir.path().join("main.db"))
        .await
        .expect("open main");
    fn_repo::insert(
        &main,
        &NewFnConfig {
            fiscal_number: FN.to_string(),
            tax_number: "12345678".into(),
            vat_payer_inn: None,
            fiscal_mode: FiscalMode::Test,
            org_name: Some("ТОВ «Вигадана»".into()),
            point_name: Some("Кіоск".into()),
            org_address: Some("м. Умовне, вул. Вигадана, 1".into()),
            tsp_enabled: false,
            offline_enabled: true,
            national_check_enabled: false,
            min_offline_codes: 0,
            max_offline_codes: 0,
        },
    )
    .await
    .expect("seed fn_config");
    let shift = ShiftId::new();
    use prro::db::tx::with_immediate;
    with_immediate(&main, move |tx| {
        Box::pin(async move {
            shifts::insert_created_tx(tx, shift, FN, "ONLINE", "cashier-1", 0)
                .await
                .map_err(Into::into)
        })
    })
    .await
    .expect("insert shift");
    for (from, to) in [
        (ShiftState::Created, ShiftState::Opening),
        (ShiftState::Opening, ShiftState::Opened),
    ] {
        with_immediate(&main, move |tx| {
            Box::pin(async move {
                shifts::transition(tx, shift, from, to)
                    .await
                    .map(|_| ())
                    .map_err(Into::into)
            })
        })
        .await
        .expect("shift transition");
    }
    node_state::upsert_initial(&main, FN, NodeMode::Online, ShiftState::Opened, 2)
        .await
        .unwrap();
    sqlx::query("UPDATE node_state SET current_shift_id = ? WHERE fiscal_number = ?")
        .bind(DbShiftId(shift))
        .bind(FN)
        .execute(&main)
        .await
        .unwrap();
    let open = fd::NewDocument {
        document_id: DocumentId::new(),
        request_id: RequestId::new(),
        fiscal_number: FN.to_string(),
        shift_id: Some(shift),
        offline_session_id: None,
        lnd: 1,
        doc_type: DocType::ShiftOpen,
        backend_profile_id: "b".into(),
        transport_profile_id: "t".into(),
        fs_mode: "ONLINE",
        business_ts: opened_at.into(),
        total_sum_kop: None,
        payload_json: "{}".into(),
        payload_sha256_canonical: [0u8; 32],
        source_sha256: [0u8; 32],
        unsigned_xml_sha256: None,
        previous_hash: None,
        signed_by_cashier_id: None,
        signing_config_snapshot_id: None,
    };
    let id = open.document_id;
    fd::insert_prepared(&main, &open).await.expect("insert");
    sqlx::query(
        "UPDATE fiscal_documents SET state = 'ACK', server_fiscal_no = 'srv' WHERE document_id = ?",
    )
    .bind(DbDocumentId(id))
    .execute(&main)
    .await
    .expect("issue the SHIFT_OPEN");
    sqlx::query(
        "INSERT INTO offline_codes(fiscal_number, code_lnd, dps_code) VALUES (?, 1, 'CODE-1')",
    )
    .bind(FN)
    .execute(&main)
    .await
    .unwrap();
    (dir, main)
}

#[tokio::test]
async fn the_counters_carry_the_shift_age_and_the_warning_follows_it() {
    let (_dir, pool) = register_with_shift_opened_at("2026-12-15T12:00:00Z").await;
    for (now, age, near) in [
        ("2026-12-16T10:59:59Z", 23 * H - 1, false),
        ("2026-12-16T11:00:00Z", 23 * H, true),
        ("2026-12-16T12:00:00Z", 24 * H, true),
    ] {
        let c = counters(&pool, &FixedClock::from_rfc3339(now), FN)
            .await
            .unwrap();
        assert_eq!(c.shift_seconds, Some(age), "at {now}");
        let list = attention(NodeMode::Online, ShiftState::Opened, true, false, &c);
        assert_eq!(list.contains(&NEAR), near, "at {now}: {list:?}");
    }
}

#[tokio::test]
async fn the_status_route_lists_the_warning() {
    let opened = chrono::Utc::now() - chrono::Duration::minutes(23 * 60 + 30);
    let (dir, pool) = register_with_shift_opened_at(&opened.to_rfc3339()).await;
    let secure = prro::db::open_secure_pool(&dir.path().join("secure.db"))
        .await
        .unwrap();
    let state = IngressState {
        main_pool: pool.clone(),
        secure_pool: secure,
        listener_fn: FN.to_string(),
        driver_id: DriverId::new("drv-1").unwrap(),
        protocol: Protocol::Rest,
        write_path: Arc::new(UnimplementedWritePath),
        key_valid_to: Some(chrono::Utc::now() + chrono::Duration::days(400)),
        registry: None,
    };
    let res = router(state)
        .oneshot(
            axum::http::Request::builder()
                .method("GET")
                .uri(format!("/v1/status/{FN}"))
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), axum::http::StatusCode::OK);
    let body: Value = serde_json::from_slice(
        &axum::body::to_bytes(res.into_body(), 64 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(body["attention"], serde_json::json!([NEAR]), "{body}");
}
