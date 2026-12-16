//! The problem journal on a clean day: an ordinary online sale the tax service ACCEPTS is not
//! a problem. Driven through the live binding (`production_write_path_with_clock`) exactly as
//! the ingress handler drives it — SHIFT_OPEN, then one SELL — against a stub tax service that
//! accepts both; then the journal's collection tick reads the audit log the send stage wrote.
//!
//! The send stage writes an INFO `STAGE_SEND_INTENT_MARKED` row before every wire send. Read
//! as a problem it would become a "possible gateway defect" row tied to the receipt, wake the
//! telemetry report loop, and at consent level 2 export the receipt itself as a "case".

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
use prro::problems::journal::{Journal, Thresholds};
use prro::problems::{store, ProblemClass};
use prro::runtime::bindings::{BindingsRegistry, KeyLoadFailure, OperatorKeyLoader};
use prro::runtime::coding::Coding;
use prro::runtime::ingress::inline_binding::production_write_path_with_clock;
use prro::runtime::ingress::seam::{FiscalError, FiscalOutcome, WritePathEntry};
use prro::services::write_path::stage_sign::SigningContext;
use prro::transports::dps::channel::DpsChannel;
use prro::transports::dps::dto::CheckAck;
use sqlx::SqlitePool;

use common::{ack, det_signing_ctx_for, StubDpsChannel};

const FN: &str = "4000000001";
const CASHIER: &str = "test-cashier";
const DRIVER: &str = "drv-test";
const SHIFT_OPEN_PAYLOAD: &str = r#"{"opening_sum_kop":0}"#;
const SELL_PAYLOAD: &str = r#"{"items":[{"code":"item-1","name":"Test item","price_kop":15000,"quantity_thousandths":1000,"sum_kop":15000}],"payments":[{"name":"Cash","sum_kop":15000,"type_code":"0"}]}"#;
const TOTAL_KOP: i64 = 15000;
const SFN_OPEN: &str = "DPS-SFN-OPEN";
const SFN_SELL: &str = "DPS-SFN-SELL-1";
/// Real DER DSTU-4145 cert so the binding's per-FN `build_fn_sign` succeeds.
const FIXTURE_CERT_DER: &[u8] = include_bytes!("fixtures/SELF_SIGNED_ENC_6929.cer");

// ── the stand: boot, one register, one cashier, a stub tax service that accepts ──────────────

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
listen  = "127.0.0.1:8444"
"#
    )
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

/// `send_chk` accepts each document in order; `last_chk` answers its KVT1 evidence.
fn accepting_dps(sfns: &[&str]) -> Arc<dyn DpsChannel> {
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
        business_ts: Some("2026-06-09T12:00:00Z".into()),
        total_sum_kop: total,
    }
}

async fn drive(
    wp: &dyn WritePathEntry,
    pool: &SqlitePool,
    entry: NewInboxEntry,
) -> Result<FiscalOutcome, FiscalError> {
    let row: InboxRow = match inbox::insert(pool, &entry).await.unwrap() {
        InboxInsertOutcome::Created(row) => row,
        other => panic!("expected a fresh Created inbox row, got {other:?}"),
    };
    wp.fiscalize(&row).await
}

struct Stand {
    _dir: tempfile::TempDir,
    /// The same configuration the gateway booted with (the telemetry handle reads it).
    cfg: AppConfig,
    app: App,
    sale_doc: Vec<u8>,
    sale_lnd: i64,
}

/// Boot, open a shift online and make one ordinary online sale the tax service accepts.
async fn accepted_online_sale() -> Stand {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("clean.db");
    let toml_text = cfg_toml(&db_path.display().to_string().replace('\\', "/"));
    let app = App::boot(AppConfig::from_toml(&toml_text).unwrap())
        .await
        .unwrap();
    let cfg = AppConfig::from_toml(&toml_text).unwrap();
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
    let registry = BindingsRegistry::build_from_db(
        app.db_secure(),
        app.db(),
        accepting_dps(&[SFN_OPEN, SFN_SELL]),
        &FixtureLoader,
    )
    .await
    .expect("build_from_db");
    // The post-reconcile boot baseline: Online, no open shift.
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
    let write_path = production_write_path_with_clock(
        app.clone(),
        Arc::new(registry),
        Arc::new(prro::services::time_budget::FixedClock::from_rfc3339(
            "2026-06-09T12:30:00Z",
        )),
    );

    let open = drive(
        &*write_path,
        app.db(),
        entry("SHIFT_OPEN", SHIFT_OPEN_PAYLOAD, "idem-clean-OPEN", None),
    )
    .await
    .expect("SHIFT_OPEN accepted");
    assert_eq!(open.document_state, DocState::Ack, "SHIFT_OPEN issued");
    let sale = drive(
        &*write_path,
        app.db(),
        entry("SELL", SELL_PAYLOAD, "idem-clean-SELL", Some(TOTAL_KOP)),
    )
    .await
    .expect("SELL accepted");
    assert_eq!(sale.document_state, DocState::Ack, "the sale is issued");
    let sale_doc = sale.document_id.as_bytes().to_vec();
    let sale_lnd: i64 = sqlx::query_scalar("SELECT lnd FROM fiscal_documents WHERE document_id = ?")
        .bind(&sale_doc[..])
        .fetch_one(app.db())
        .await
        .unwrap();
    prro::db::invariant_scan::assert_clean(app.db()).await;
    Stand {
        _dir: dir,
        cfg,
        app,
        sale_doc,
        sale_lnd,
    }
}

fn thresholds() -> Thresholds {
    Thresholds::from_cfg(&prro::config::ProblemsCfg::default())
}

async fn count_audit(pool: &SqlitePool, event_type: &str) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM audit_log WHERE event_type = ?")
        .bind(event_type)
        .fetch_one(pool)
        .await
        .unwrap()
}

// ── an accepted online sale is not a problem ─────────────────────────────────────────────────

#[tokio::test]
async fn an_accepted_online_sale_leaves_no_send_stage_row_and_no_our_defect_in_the_journal() {
    let s = accepted_online_sale().await;
    let pool = s.app.db();
    // The scenario really did go through the send stage: one intent marker and one accepted
    // answer per document (SHIFT_OPEN + SELL).
    assert_eq!(count_audit(pool, "STAGE_SEND_INTENT_MARKED").await, 2);
    assert_eq!(count_audit(pool, "STAGE_SEND_RESULT").await, 2);

    let mut j = Journal::new(
        pool.clone(),
        thresholds(),
        Arc::new(prro::services::time_budget::SystemClock),
    );
    let summary = j.tick().await.unwrap();
    let rows = store::list(pool, None).await.unwrap();

    let send_rows: Vec<_> = rows
        .iter()
        .filter(|r| r.fiscal_number == FN && r.kind.starts_with("STAGE_SEND_"))
        .collect();
    assert!(
        send_rows.is_empty(),
        "an accepted send is not a problem; the journal recorded: {rows:#?}"
    );
    let ours: Vec<_> = rows
        .iter()
        .filter(|r| r.class() == ProblemClass::OurDefect)
        .collect();
    assert!(
        ours.is_empty(),
        "an accepted sale is no 'possible gateway defect'; the journal recorded: {rows:#?}"
    );
    assert_eq!(
        summary.new_our_defects, 0,
        "the telemetry report loop is not woken by an accepted sale"
    );
    assert!(
        rows.iter()
            .all(|r| r.last_document_id.as_deref() != Some(&s.sale_doc[..])),
        "no journal row is tied to the accepted receipt (lnd {}): {rows:#?}",
        s.sale_lnd
    );
}
