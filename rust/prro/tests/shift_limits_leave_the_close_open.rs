//! The time limits leave the close open: past them the Z — what lets the cashier FINISH the
//! shift — is still accepted (RULING 3.2 "the legal close is never blocked").
//!
//! - An ONLINE sale on a shift 24 h old is refused `SHIFT_DURATION_LIMIT_EXCEEDED` (row-less);
//!   until now only the offline case was tested end to end.
//! - After 24 h (online) a service cash-out is refused and the Z is accepted.
//! - After 168 h offline this month (offline) a service cash-out is refused, like a sale,
//!   `OFFLINE_MONTH_LIMIT_EXCEEDED`, and the Z is accepted.
//!
//! Changed 2026-12-20 (operator's decision: after a time limit only the close passes —
//! `inline::refused_past_a_time_limit`). Until then the limits refused a sale and a return only,
//! and this file pinned a service cash-in / cash-out as still accepted past them. Those two tests
//! (`after_24_hours_a_service_cash_out_is_still_accepted_online`,
//! `after_168_hours_offline_a_service_cash_out_is_still_accepted`) named a claim no longer true;
//! they are replaced, through the supersession registry, by the two `..._is_refused` tests below
//! (the same setup, the opposite answer). The whole matrix — every document past each limit,
//! online and offline, the lifted limits — is `after_a_time_limit_only_the_close_passes.rs`.
//!
//! Harness as `t3_time_budgets.rs` (frozen): a real `App`, the live production binding over a
//! stub DPS that acknowledges the online documents in order, a fixed clock.

mod common;

use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use sha2::{Digest, Sha256};

use prro::app::App;
use prro::config::AppConfig;
use prro::crypto::session::SigningSession;
use prro::db::models::enums::{DocState, FiscalMode, NodeMode, Protocol, ShiftState};
use prro::db::models::ids::RequestId;
use prro::db::repositories::ingress_inbox::{
    self as inbox, InboxInsertOutcome, InboxRow, NewInboxEntry,
};
use prro::db::repositories::{fiscal_number_config as fn_cfg, operators as ops_repo};
use prro::runtime::bindings::{BindingsRegistry, KeyLoadFailure, OperatorKeyLoader};
use prro::runtime::coding::Coding;
use prro::runtime::ingress::inline_binding::production_write_path_with_clock;
use prro::runtime::ingress::seam::{FiscalError, FiscalOutcome, WritePathEntry};
use prro::services::time_budget::FixedClock;
use prro::services::write_path::stage_sign::SigningContext;
use prro::transports::dps::channel::DpsChannel;
use prro::transports::dps::dto::CheckAck;
use sqlx::SqlitePool;

use common::{ack, det_signing_ctx_for, StubDpsChannel};

const FN: &str = "4000000061";
const CASHIER: &str = "test-cashier";
const DRIVER: &str = "drv-test";
const SHIFT_OPEN_PAYLOAD: &str = r#"{"opening_sum_kop":0}"#;
const SELL_PAYLOAD: &str = r#"{"items":[{"code":"item-1","name":"Test item","price_kop":15000,"quantity_thousandths":1000,"sum_kop":15000}],"payments":[{"name":"Cash","sum_kop":15000,"type_code":"0"}]}"#;
const SERVICE_IN_PAYLOAD: &str =
    r#"{"schema_version":"1.0","amount_kop":15000,"name":"SERVICE_IN"}"#;
const SERVICE_OUT_PAYLOAD: &str =
    r#"{"schema_version":"1.0","amount_kop":15000,"name":"SERVICE_OUT"}"#;
const TOTAL_KOP: i64 = 15000;
const FIXTURE_CERT_DER: &[u8] = include_bytes!("fixtures/SELF_SIGNED_ENC_6929.cer");

/// Every document's business time: the SHIFT_OPEN's is the 24 h anchor.
const OPEN_TS: &str = "2026-07-07T12:00:00Z";
/// 24 h 30 min after `OPEN_TS`.
const CLOCK_PAST_24H: &str = "2026-07-08T12:30:00Z";
/// The 168 h case: a clock late in July (the shift re-anchored fresh before it).
const CLOCK_MONTH: &str = "2026-07-20T12:30:00Z";

fn cfg_toml(db_path: &str) -> String {
    format!(
        r#"
app_name = "prro"
version  = "0.1.0"

[database]
db_path = "{db_path}"
secure_db_path = "{db_path}_secure"

[admin_ui]
enabled = false
listen  = "127.0.0.1:8445"
"#
    )
}

async fn boot_app() -> App {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("limits_close_open.db");
    std::mem::forget(dir);
    let toml_text = cfg_toml(&db_path.display().to_string().replace('\\', "/"));
    App::boot(AppConfig::from_toml(&toml_text).unwrap())
        .await
        .unwrap()
}

struct FixtureLoader;
#[async_trait]
impl OperatorKeyLoader for FixtureLoader {
    async fn load(
        &self,
        operator_id: &str,
        _key_path: &Path,
        _password: &[u8],
    ) -> Result<SigningContext, KeyLoadFailure> {
        let mut ctx = det_signing_ctx_for(operator_id);
        ctx.session = SigningSession::new_for_test(
            operator_id.to_string(),
            [7u8; 32],
            FIXTURE_CERT_DER.to_vec(),
        );
        Ok(ctx)
    }
}

fn kvt1(sfn: &str) -> CheckAck {
    CheckAck {
        id: sfn.into(),
        id_sign: vec![],
        data_sign: vec![0xDE; 64],
    }
}

/// A stub DPS acknowledging the online documents in `sfns` order (one send + one last_chk each).
fn acking(sfns: &[&str]) -> Arc<dyn DpsChannel> {
    let sends = sfns.iter().map(|s| Ok(ack(s))).collect::<Vec<_>>();
    let lasts = sfns.iter().map(|s| Ok(kvt1(s))).collect::<Vec<_>>();
    Arc::new(StubDpsChannel::with_queue(sends).with_last_chk_queue(lasts))
}

fn entry(op: &str, payload: &str, idem: &str, total: Option<i64>) -> NewInboxEntry {
    let request_id: [u8; 16] = *RequestId::new().as_bytes();
    let payload_sha256_canonical: [u8; 32] = Sha256::digest(payload.as_bytes()).into();
    NewInboxEntry {
        request_id,
        fiscal_number: FN.into(),
        protocol: Protocol::Rest,
        operation_type: op.into(),
        idempotency_key: idem.into(),
        payload_json: payload.into(),
        payload_sha256_canonical,
        correlation_id: None,
        signed_by_cashier_id: Some(CASHIER.into()),
        driver_id: Some(DRIVER.into()),
        business_ts: Some(OPEN_TS.into()),
        total_sum_kop: total,
    }
}

async fn drive(
    wp: &dyn WritePathEntry,
    pool: &SqlitePool,
    e: NewInboxEntry,
) -> Result<FiscalOutcome, FiscalError> {
    let row: InboxRow = match inbox::insert(pool, &e).await.unwrap() {
        InboxInsertOutcome::Created(row) => row,
        other => panic!("expected a fresh Created inbox row, got {other:?}"),
    };
    wp.fiscalize(&row).await
}

fn state_of(res: &Result<FiscalOutcome, FiscalError>) -> Option<DocState> {
    res.as_ref().ok().map(|o| o.document_state)
}

fn refusal_code(res: &Result<FiscalOutcome, FiscalError>) -> Option<&'static str> {
    match res {
        Err(FiscalError::OfflineRefused { code, .. }) => Some(*code),
        _ => None,
    }
}

async fn doc_count_by_type(pool: &SqlitePool, doc_type: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM fiscal_documents WHERE fiscal_number = ? AND doc_type = ?",
    )
    .bind(FN)
    .bind(doc_type)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// Boot → register + cashier → online SHIFT_OPEN at `OPEN_TS`, through the live binding with
/// the clock at `clock` and the stub acknowledging `sfns` (the first is the SHIFT_OPEN's).
async fn opened_shift(clock: &str, sfns: &[&str]) -> (App, Arc<dyn WritePathEntry>) {
    let app = boot_app().await;
    fn_cfg::insert(
        app.db(),
        &fn_cfg::NewFnConfig {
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
    .expect("seed FN config");
    ops_repo::insert(
        app.db_secure(),
        &ops_repo::NewOperator {
            operator_id: CASHIER.into(),
            fiscal_number: FN.into(),
            name: "Cashier".into(),
            key_path: "/tmp/k1.dat".into(),
            key_pass_enc: Coding::encode(b"secret1").expect("encode test password"),
        },
    )
    .await
    .expect("seed operator");
    let registry =
        BindingsRegistry::build_from_db(app.db_secure(), app.db(), acking(sfns), &FixtureLoader)
            .await
            .expect("build_from_db");
    sqlx::query(
        "INSERT INTO node_state \
         (fiscal_number, mode, shift_state, current_shift_id, next_lnd, \
          backend_profile_id, transport_profile_id) \
         VALUES (?, ?, ?, NULL, 1, 'b', 't')",
    )
    .bind(FN)
    .bind(NodeMode::Online.as_str())
    .bind(ShiftState::Closed.as_str())
    .execute(app.db())
    .await
    .unwrap();
    let wp = production_write_path_with_clock(
        app.clone(),
        Arc::new(registry),
        Arc::new(FixedClock::from_rfc3339(clock)),
    );
    let open = drive(
        &*wp,
        app.db(),
        entry("SHIFT_OPEN", SHIFT_OPEN_PAYLOAD, "idem-lim-OPEN", None),
    )
    .await;
    assert_eq!(state_of(&open), Some(DocState::Ack), "{open:?}");
    (app, wp)
}

// ─── 24 h, online ───────────────────────────────────────────────────────────

#[tokio::test]
async fn an_online_sale_on_a_shift_24_hours_old_is_refused() {
    let (app, wp) = opened_shift(CLOCK_PAST_24H, &["DPS-OPEN"]).await;
    let sell = drive(
        &*wp,
        app.db(),
        entry("SELL", SELL_PAYLOAD, "idem-lim-24-SELL", Some(TOTAL_KOP)),
    )
    .await;
    assert_eq!(
        refusal_code(&sell),
        Some("SHIFT_DURATION_LIMIT_EXCEEDED"),
        "{sell:?}"
    );
    assert_eq!(
        doc_count_by_type(app.db(), "SELL").await,
        0,
        "row-less: nothing minted"
    );
}

/// Replaces `after_24_hours_a_service_cash_out_is_still_accepted_online` (2026-12-20, the
/// operator's decision: after a time limit only the close passes). The same shift, the same
/// documents; now both are refused with the 24 h code and nothing is minted.
#[tokio::test]
async fn after_24_hours_a_service_cash_out_is_refused_online() {
    let (app, wp) = opened_shift(CLOCK_PAST_24H, &["DPS-OPEN"]).await;
    let cash_in = drive(
        &*wp,
        app.db(),
        entry("SERVICE_IN", SERVICE_IN_PAYLOAD, "idem-lim-24-IN", None),
    )
    .await;
    assert_eq!(
        refusal_code(&cash_in),
        Some("SHIFT_DURATION_LIMIT_EXCEEDED"),
        "{cash_in:?}"
    );
    let cash_out = drive(
        &*wp,
        app.db(),
        entry("SERVICE_OUT", SERVICE_OUT_PAYLOAD, "idem-lim-24-OUT", None),
    )
    .await;
    assert_eq!(
        refusal_code(&cash_out),
        Some("SHIFT_DURATION_LIMIT_EXCEEDED"),
        "{cash_out:?}"
    );
    assert_eq!(doc_count_by_type(app.db(), "SERVICE_IN").await, 0);
    assert_eq!(doc_count_by_type(app.db(), "SERVICE_OUT").await, 0);
}

#[tokio::test]
async fn after_24_hours_the_z_is_still_accepted_online() {
    let (app, wp) = opened_shift(CLOCK_PAST_24H, &["DPS-OPEN", "DPS-Z"]).await;
    let z = drive(
        &*wp,
        app.db(),
        entry("Z_REPORT", "{}", "idem-lim-24-Z", None),
    )
    .await;
    assert_eq!(state_of(&z), Some(DocState::Ack), "{z:?}");
}

// ─── 168 h this month, offline ──────────────────────────────────────────────

/// An opened shift, then OFFLINE with the month's offline time past 168 h: a CLOSED session of
/// exactly 168 h this month ending where the live session starts (no gap), the live session and
/// the shift fresh (so neither the 36 h nor the 24 h limit is what is judged), and offline codes.
async fn offline_past_the_month_limit() -> (App, Arc<dyn WritePathEntry>) {
    let (app, wp) = opened_shift(CLOCK_MONTH, &["DPS-OPEN"]).await;
    prro::admin::go_offline(app.db(), FN, "net drop")
        .await
        .expect("GO_OFFLINE");
    sqlx::query(
        "INSERT INTO offline_sessions (offline_session_id, fiscal_number, state, opened_at, closed_at) \
         VALUES (randomblob(16), ?, 'CLOSED', '2026-07-13T12:00:00Z', '2026-07-20T12:00:00Z')",
    )
    .bind(FN)
    .execute(app.db())
    .await
    .unwrap();
    let n = sqlx::query(
        "UPDATE offline_sessions SET opened_at = '2026-07-20T12:00:00Z' \
         WHERE fiscal_number = ? AND state = 'OPEN'",
    )
    .bind(FN)
    .execute(app.db())
    .await
    .unwrap()
    .rows_affected();
    assert_eq!(n, 1, "one OPEN session");
    let n = sqlx::query(
        "UPDATE fiscal_documents SET business_ts = '2026-07-20T12:00:00Z' \
         WHERE fiscal_number = ? AND doc_type = 'SHIFT_OPEN'",
    )
    .bind(FN)
    .execute(app.db())
    .await
    .unwrap()
    .rows_affected();
    assert_eq!(n, 1, "one SHIFT_OPEN");
    let codes: Vec<String> = (0..5).map(|i| format!("LIM-CODE-{i}")).collect();
    prro::admin::seed_dps_offline_codes(app.db(), FN, &codes)
        .await
        .expect("seed codes");
    // The precondition: a sale is refused for the month.
    let sell = drive(
        &*wp,
        app.db(),
        entry("SELL", SELL_PAYLOAD, "idem-lim-168-SELL", Some(TOTAL_KOP)),
    )
    .await;
    assert_eq!(
        refusal_code(&sell),
        Some("OFFLINE_MONTH_LIMIT_EXCEEDED"),
        "{sell:?}"
    );
    (app, wp)
}

/// Replaces `after_168_hours_offline_a_service_cash_out_is_still_accepted` (2026-12-20, the
/// operator's decision: after a time limit only the close passes). The same register past the
/// month; the cash-out is now refused like the sale, and draws no offline code.
#[tokio::test]
async fn after_168_hours_offline_a_service_cash_out_is_refused() {
    let (app, wp) = offline_past_the_month_limit().await;
    let cash_out = drive(
        &*wp,
        app.db(),
        entry("SERVICE_OUT", SERVICE_OUT_PAYLOAD, "idem-lim-168-OUT", None),
    )
    .await;
    assert_eq!(
        refusal_code(&cash_out),
        Some("OFFLINE_MONTH_LIMIT_EXCEEDED"),
        "{cash_out:?}"
    );
    assert_eq!(doc_count_by_type(app.db(), "SERVICE_OUT").await, 0);
    let free: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM offline_codes \
         WHERE fiscal_number = ? AND consumed_at IS NULL AND dps_code IS NOT NULL",
    )
    .bind(FN)
    .fetch_one(app.db())
    .await
    .unwrap();
    assert_eq!(free, 5, "no offline code drawn");
}

#[tokio::test]
async fn after_168_hours_offline_the_z_is_still_accepted() {
    let (app, wp) = offline_past_the_month_limit().await;
    let z = drive(
        &*wp,
        app.db(),
        entry("Z_REPORT", "{}", "idem-lim-168-Z", None),
    )
    .await;
    assert_eq!(state_of(&z), Some(DocState::OfflineLocalAck), "{z:?}");
    assert_eq!(doc_count_by_type(app.db(), "Z_REPORT").await, 1);
}
